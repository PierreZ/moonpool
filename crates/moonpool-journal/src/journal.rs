//! [`Journal`]: create, open, commit, read.
//!
//! Bitcask's `bitcask.erl` in one owner: `open/2` and `init_keydir/4` (each
//! open starts a fresh write file), `do_put/5` and `wrap_write_file/1` (a
//! roll at the size limit), `get/3`. Here a put is a batch, and the keydir
//! is sorted by key.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Bound, Range, RangeBounds};

use moonpool_buggify::record::Location;
use moonpool_core::{AlignedBuf, BlockFile, DirectIo, LocalStorageFile, LocalStorageProvider};

use crate::batch::{Batch, Write, holds_nothing};
use crate::format::{
    BLOCK, BLOCK_U64, ByteRange, ENTRY_HEADER, ENTRY_HEADER_U64, EntryHeader, FileHeader, Hint, Id,
    Ident, Kind, MAX_BATCH_RECORDS, MAX_OFFSET, META_MAX, Meta, RECORD_SIZE, RECORD_U64, align_up,
    crc, encode_range, entry_footprint, journal_tag, key_area_len, slot_blocks, u64_of, usize_of,
};
use crate::io::{
    block_buf, blocks_held, is_full, read_decoded, read_from_device, write_blocks_durable,
};
use crate::key::{Key, MAX_KEY};
use crate::meta::{META_NAME, MetaFile, remove_leftover};
use crate::pair::{
    self, DATA_COPY, HINT_COPY, HINT_PROB, Pair, data_name, hint_name, open_file, parse_name,
};
use crate::records;
use crate::recover::{Context, Fence, FileScan, Resolved, scan};
use crate::reserve;
use crate::runs::{Want, plan, read_run};
use crate::stretch::Stretches;
use crate::{CommitError, Durable, OpenError, ReadError};

mod merge;
mod scrub;

pub use merge::{COPY_FLIP, Merge};
pub use scrub::{Scrub, ScrubError};

/// A journal's identity, stamped in its meta file, its file headers and
/// (as a 32-bit tag) every entry and hint record, so files of another
/// journal are refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JournalId(pub u128);

/// The share of dead bytes, in percent, from which a journal needs a merge
/// ([`Journal::needs_merge`]): the default of bitcask's `frag_merge_trigger`.
pub const MERGE_DEAD_PERCENT: u64 = 60;

/// The least budget with which merges end the need for them
/// ([`Journal::needs_merge`]). The copies of a smaller one can be mostly
/// padding, which is as dead as what the merge frees.
pub const MERGE_BATCH: u64 = 64 << 10;

/// The pairs that a journal may have whatever their size, before it needs a
/// merge ([`Journal::needs_merge`]).
pub const SMALL_PAIRS: u64 = 4;

/// How a journal writes its files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalConfig {
    /// The size at which the active data file rolls to a new pair:
    /// bitcask's `max_file_size`. A batch never splits across pairs, so a
    /// data file may pass it by one batch. Default: 64 MiB.
    pub max_file_size: u64,
    /// The bytes that the batches of a journal take on the disk from which
    /// a merge for its dead bytes is due ([`Journal::needs_merge`]). Below
    /// it, a merge frees too little space to be worth its writes. At least
    /// [`MERGE_BATCH`]: the padding of a few batches is most of a smaller
    /// journal, and no merge takes it away. Default: 8 MiB.
    pub merge_from: u64,
    /// Direct-I/O policy for the data and hint files. The meta file is always
    /// open for direct I/O where the file system has it: each write of it is
    /// read back from the device.
    pub direct_io: DirectIo,
    /// The step, in bytes, by which the active data and hint files grow
    /// ahead of the batches: zeros, written durable, before a batch lands
    /// in them. A batch then writes into space the file already holds, so
    /// its durable write moves no file size and no block allocation, and
    /// syncs its data blocks alone instead of the inode and the allocation
    /// metadata as well. A write of more than a quarter of a step appends
    /// instead: zeros under it would cost as much as they save. A multiple
    /// of [`BLOCK`], at least four blocks (below that every write appends).
    /// Default: 256 KiB.
    pub grow_step: u64,
    /// The bytes of a hint file that an open reads at once
    /// ([`Journal::open`]). A larger batch is read whole, and so is the hint
    /// file of the last pair, because an open looks past a batch to say
    /// whether it is the last one. A multiple of [`BLOCK`]. Default: 1 MiB.
    pub hint_window: u64,
    /// The bytes of a data file in one stretch: the journal keeps in memory
    /// where each stretch starts, and reads the hint records of a stretch
    /// together when it needs the writes in it ([`Journal::merge`]). A
    /// stretch ends at the first batch or hint block after this many bytes.
    /// Default: 32 KiB, what Redpanda puts under one entry of its index.
    pub stretch: u64,
    /// The shard the journal is one copy of, as the program names it with
    /// `moonpool_buggify::shard!`: each put is then declared as a record of
    /// that shard, its key's [`Key::record_id`] the record's identifier
    /// (see `moonpool_buggify::record!`), so the simulator may damage one
    /// key on one machine and the same key nowhere else. `None` (the
    /// default) declares no record of a shard: damage anywhere in the
    /// journal costs the whole copy, or, for a journal that claims copies
    /// ([`claims`](Self::claims), [`families`](Self::families)), each put's
    /// entry is declared as a record with no shard, which counts for each
    /// shard claimed, as are the meta file's two copies and the two
    /// copies of each file pair's header (one record each). Inert outside
    /// a simulation.
    pub shard: Option<String>,
    /// More shards the journal is one whole copy of, with no record
    /// declared: a store that two shards count, such as a member of a set
    /// and of the pool the set is drawn from. The journal claims its meta
    /// file for each (`moonpool_buggify::record::claim`), as it does for
    /// [`shard`](Self::shard), so a wipe empties these copies until the
    /// journal is created again, and damage with no key in its directory
    /// costs each of them. Empty by default. Inert outside a simulation.
    pub claims: Vec<String>,
    /// Name prefixes of families of shards that this journal is a copy of
    /// too, on the machines that each shard names: the journal claims its
    /// meta file for each family (`moonpool_buggify::record::claim_family`),
    /// as for [`claims`](Self::claims), so a shard declared later under the
    /// prefix (one per caller, one per call) counts this journal as well.
    /// Default: none.
    pub families: Vec<String>,
    /// The longest key a commit takes, in bytes, at most [`MAX_KEY`]: a
    /// longer key, or a clear bound, is refused
    /// ([`CommitError::KeyTooLarge`]). Default: [`MAX_KEY`].
    pub max_key_len: usize,
}

impl JournalConfig {
    /// The largest [`max_file_size`](Self::max_file_size): an entry's offset
    /// is stored in units of 8 bytes in 32 bits.
    pub const MAX_FILE_SIZE: u64 = 16 << 30;

    /// A configuration that rolls every 64 KiB: tests and simulations see
    /// many pairs.
    #[must_use]
    pub fn small() -> Self {
        Self {
            max_file_size: 64 << 10,
            merge_from: 128 << 10,
            grow_step: 16 << 10,
            hint_window: 2 * BLOCK_U64,
            stretch: BLOCK_U64,
            ..Self::default()
        }
    }

    /// Whether the journal declares its records with no shard: it names
    /// none and claims copies ([`claims`](Self::claims),
    /// [`families`](Self::families)). It then declares each put's entry,
    /// its meta file's two copies and each file pair's two header copies,
    /// so the simulator knows which damage it reads around and which damage
    /// it refuses on.
    pub(crate) fn declares_unnamed(&self) -> bool {
        self.shard.is_none() && (!self.claims.is_empty() || !self.families.is_empty())
    }
}

impl Default for JournalConfig {
    fn default() -> Self {
        Self {
            max_file_size: 64 << 20,
            merge_from: 8 << 20,
            direct_io: DirectIo::Disabled,
            grow_step: 256 << 10,
            hint_window: 1 << 20,
            stretch: 32 << 10,
            shard: None,
            claims: Vec::new(),
            families: Vec::new(),
            max_key_len: MAX_KEY,
        }
    }
}

/// The identity of the write at `index` of batch `number` of `count`
/// writes, its key bytes, its payload, and the CRC a merge carries over.
fn identify<K: Key>(
    write: &Write<K>,
    index: usize,
    count: u16,
    number: u64,
) -> (Ident, Vec<u8>, &[u8], Option<u32>) {
    let index = u16::try_from(index).expect("bounded");
    let key_len = |bytes: &[u8]| u16::try_from(bytes.len()).expect("checked against MAX_KEY");
    match write {
        Write::Put {
            key,
            stamp,
            id,
            payload,
            carried_crc,
            ..
        } => {
            let bytes = key.to_bytes();
            (
                Ident {
                    kind: Kind::Put,
                    bounds: 0,
                    index,
                    count,
                    key_len: key_len(&bytes),
                    split: key_len(&bytes),
                    len: u32::try_from(payload.len()).expect("checked"),
                    batch: number,
                    stamp: *stamp,
                    id: *id,
                    key_crc: crc(&bytes),
                },
                bytes,
                payload.as_slice(),
                *carried_crc,
            )
        }
        Write::Clear { start, end, stamp } => {
            let (bounds, bytes, split) = encode_range(&(
                start.as_ref().map(Key::to_bytes),
                end.as_ref().map(Key::to_bytes),
            ));
            (
                Ident {
                    kind: Kind::Clear,
                    bounds,
                    index,
                    count,
                    key_len: key_len(&bytes),
                    split,
                    len: 0,
                    batch: number,
                    stamp: *stamp,
                    id: [0; crate::ID_SIZE],
                    key_crc: crc(&bytes),
                },
                bytes,
                &[][..],
                None,
            )
        }
    }
}

fn check_config(config: &JournalConfig) -> Result<(), OpenError> {
    if config.max_file_size < BLOCK_U64 || config.max_file_size > JournalConfig::MAX_FILE_SIZE {
        return Err(OpenError::InvalidConfig(
            "max_file_size is out of BLOCK..=MAX_FILE_SIZE",
        ));
    }
    if config.grow_step < 4 * BLOCK_U64
        || !config.grow_step.is_multiple_of(BLOCK_U64)
        || config.grow_step > JournalConfig::MAX_FILE_SIZE
    {
        return Err(OpenError::InvalidConfig(
            "grow_step is not a multiple of BLOCK in 4 * BLOCK..=MAX_FILE_SIZE",
        ));
    }
    if config.hint_window == 0 || !config.hint_window.is_multiple_of(BLOCK_U64) {
        return Err(OpenError::InvalidConfig(
            "hint_window is not a multiple of BLOCK above zero",
        ));
    }
    if config.stretch == 0 {
        return Err(OpenError::InvalidConfig("stretch is zero"));
    }
    if config.merge_from < MERGE_BATCH {
        return Err(OpenError::InvalidConfig("merge_from is below MERGE_BATCH"));
    }
    if config.max_key_len > MAX_KEY {
        return Err(OpenError::InvalidConfig("max_key_len is above MAX_KEY"));
    }
    Ok(())
}

/// What a key holds, as the journal knows it without reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Nothing: never written, cleared, or below the floor.
    Empty,
    /// An entry, believed intact: [read](Journal::read) it to check it, and
    /// for its identity, its stamp and its payload.
    Live,
    /// The entry's bytes are damaged and its hint record or its entry
    /// header proves it was written: corruption. Fetch it again from a peer.
    Corrupt {
        /// Its identity.
        id: Id,
        /// The caller's stamp.
        stamp: u64,
    },
}

/// An entry read back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry<K = u64> {
    /// Its key.
    pub key: K,
    /// Its identity.
    pub id: Id,
    /// The caller's stamp, as the put gave it.
    pub stamp: u64,
    /// The caller's bytes.
    pub payload: Vec<u8>,
}

/// What a [`Journal::read`] answers: the entry, or why there is none.
pub type Answer<K = u64> = Result<Entry<K>, ReadError<K>>;

/// What a [`Journal::replay`] read.
#[derive(Debug)]
pub struct Replay<K: std::fmt::Debug = u64> {
    /// Each key it reached, in order, with what a [`Journal::read`] of it
    /// answers.
    pub entries: Vec<(K, Answer<K>)>,
    /// The first live key of the range that the limit left out: start the
    /// next replay there. `None` when the replay reached the end.
    pub next: Option<K>,
}

/// What opening found and did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovery<K = u64> {
    /// Live keys whose entry is damaged while its identity survived:
    /// in the last batch (whose entries opening reads), or found when a
    /// damaged hint record sent opening to the entry. The rest of the log
    /// is checked when read.
    pub corrupt: Vec<(K, Id)>,
    /// The last batch was torn by a crash in the middle of its commit, and
    /// dropped whole.
    pub torn: bool,
    /// Hint records rebuilt from the headers of their entries.
    pub rebuilt: u32,
    /// Rebuilt hint records of the tail batches were written back.
    pub hints_rewritten: bool,
    /// A metainfo copy was rewritten from its twin.
    pub meta_repaired: bool,
    /// File pairs deleted: below the metainfo's first pair, or left
    /// empty by a crashed creation.
    pub files_removed: u32,
    /// File header copies found damaged (the twin served). The open writes
    /// each one again, unless the disk is full.
    pub headers_damaged: u32,
    /// The last batch in the log.
    pub last_batch: u64,
}

impl<K> Default for Recovery<K> {
    fn default() -> Self {
        Self {
            corrupt: Vec::new(),
            torn: false,
            rebuilt: 0,
            hints_rewritten: false,
            meta_repaired: false,
            files_removed: 0,
            headers_damaged: 0,
            last_batch: 0,
        }
    }
}

/// Where a key's hint record and entry live on disk: for diagnostics,
/// and to aim a storage fault at one structure in a test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The identity the hint record gives the entry.
    pub id: Id,
    /// The hint record. When it and the entry header are both damaged, the
    /// open refuses the journal.
    pub record: Region,
    /// The key's copy in the batch's key area, for a key longer than a
    /// hint record holds ([`INLINE_KEY`](crate::INLINE_KEY)).
    pub key: Option<Region>,
    /// The entry: header, key and payload.
    pub entry: Region,
}

/// A byte range in one file of the journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    /// The path of the file, as the journal gives it to the provider.
    pub path: String,
    /// The bytes of the structure in that file.
    pub bytes: Range<u64>,
}

/// Where one write lives. Its key is the keydir's: not kept twice.
#[derive(Clone, Copy, Debug)]
struct Located {
    file: u64,
    ident: Ident,
    offset: u64,
    entry_crc: u32,
    hint_at: u64,
    /// Where its key is in the key area, for a long key.
    key_at: Option<u64>,
    damaged: bool,
}

impl Located {
    /// Whether this is where `write`, read from pair `file`, lives.
    fn holds(&self, file: u64, write: &Resolved) -> bool {
        self.file == file && self.hint_at == write.hint_at && self.offset == write.offset
    }

    /// The bytes that belong to this write alone: its entry, its hint
    /// record, and its key when that one is in the key area. The padding of
    /// its batch is not in it.
    fn bytes(&self) -> u64 {
        let key = self.key_at.map_or(0, |_| u64::from(self.ident.key_len));
        self.ident.footprint() + RECORD_U64 + key
    }

    /// The entry this write expects in its data file.
    fn want(&self) -> Want {
        Want {
            offset: self.offset,
            ident: self.ident,
            entry_crc: self.entry_crc,
        }
    }
}

impl From<(u64, &Resolved)> for Located {
    fn from((file, write): (u64, &Resolved)) -> Self {
        Self {
            file,
            ident: write.ident,
            offset: write.offset,
            entry_crc: write.entry_crc,
            hint_at: write.hint_at,
            key_at: write.key_at,
            damaged: write.damaged,
        }
    }
}

/// The bytes of the batches in a pair whose files end at these offsets: all
/// but the header block of each file.
fn batch_bytes(data_end: u64, hint_end: u64) -> u64 {
    (data_end + hint_end).saturating_sub(2 * BLOCK_U64)
}

/// The keys of a tombstone's bounds, in the key type.
type KeyRange<K> = (Bound<K>, Bound<K>);

/// The bounds `range` holds as keys, if the key type reads both.
fn decode_range<K: Key>(range: ByteRange<'_>) -> Option<KeyRange<K>> {
    let decode = |bound: Bound<&[u8]>| match bound {
        Bound::Included(bytes) => K::from_bytes(bytes).map(Bound::Included),
        Bound::Excluded(bytes) => K::from_bytes(bytes).map(Bound::Excluded),
        Bound::Unbounded => Some(Bound::Unbounded),
    };
    Some((decode(range.0)?, decode(range.1)?))
}

/// The keydir: what each key holds, how many keys point into each pair, and
/// the bytes of all live writes. Bitcask's in-memory hash map (`bitcask_nifs` keydir), sorted.
struct Keydir<K> {
    slots: BTreeMap<K, Located>,
    refs: BTreeMap<u64, usize>,
    /// The keys of `slots` whose entry is known damaged.
    damaged: BTreeSet<K>,
    /// The sum of [`Located::bytes`] over `slots`.
    live_bytes: u64,
}

impl<K> Default for Keydir<K> {
    fn default() -> Self {
        Self {
            slots: BTreeMap::new(),
            refs: BTreeMap::new(),
            damaged: BTreeSet::new(),
            live_bytes: 0,
        }
    }
}

impl<K: Key> Keydir<K> {
    /// The keys whose entry is known damaged.
    fn damaged(&self) -> Vec<(K, Id)> {
        self.damaged
            .iter()
            .map(|key| (key.clone(), self.slots[key].ident.id))
            .collect()
    }

    /// Mark the entry under `key` damaged, when the keydir still points at
    /// the one at `offset` in pair `file`: its bytes were found damaged.
    /// `None` when the keydir points elsewhere, else whether the damage is
    /// new.
    fn mark_damaged(&mut self, key: &K, file: u64, offset: u64) -> Option<bool> {
        let slot = self.slots.get_mut(key)?;
        if slot.file != file || slot.offset != offset {
            return None;
        }
        slot.damaged = true;
        Some(self.damaged.insert(key.clone()))
    }

    fn insert(&mut self, key: K, at: Located) {
        *self.refs.entry(at.file).or_default() += 1;
        self.live_bytes += at.bytes();
        if at.damaged {
            self.damaged.insert(key.clone());
        } else {
            self.damaged.remove(&key);
        }
        if let Some(old) = self.slots.insert(key, at) {
            self.release(&old);
        }
    }

    /// Count `old`, which no key points at any more, as dead.
    fn release(&mut self, old: &Located) {
        self.live_bytes -= old.bytes();
        if let Some(count) = self.refs.get_mut(&old.file) {
            *count -= 1;
            if *count == 0 {
                self.refs.remove(&old.file);
            }
        }
    }

    fn remove_range(&mut self, range: (Bound<&K>, Bound<&K>)) {
        if holds_nothing(&range) {
            return;
        }
        let gone: Vec<K> = self
            .slots
            .range(range)
            .map(|(key, _)| key.clone())
            .collect();
        for key in gone {
            self.damaged.remove(&key);
            if let Some(old) = self.slots.remove(&key) {
                self.release(&old);
            }
        }
    }

    /// Drop every key below `floor`.
    fn remove_below(&mut self, floor: &K) {
        self.remove_range((Bound::Unbounded, Bound::Excluded(floor)));
    }

    /// Apply one write of the log whose key bytes are `key`. A put below
    /// `floor` holds nothing any more.
    ///
    /// # Errors
    /// [`OpenError::WrongKeyType`] when the key type has no value for the
    /// bytes.
    fn apply(&mut self, at: Located, key: &[u8], floor: &K) -> Result<(), OpenError> {
        let wrong = || OpenError::WrongKeyType {
            batch: at.ident.batch,
            len: key.len(),
        };
        match at.ident.kind {
            Kind::Put => {
                let key = K::from_bytes(key).ok_or_else(wrong)?;
                if key >= *floor {
                    self.insert(key, at);
                }
            }
            Kind::Clear => {
                let (start, end) = decode_range::<K>(at.ident.range(key)).ok_or_else(wrong)?;
                self.remove_range((start.as_ref(), end.as_ref()));
            }
        }
        Ok(())
    }
}

/// A CLSTORE journal over any [`LocalStorageProvider`]: see the crate docs.
///
/// One codebase for every backend. Over a `Send` provider (Tokio, the
/// simulator) the journal and the futures of its methods are `Send`, so it
/// runs inside `tokio::spawn`; over a thread-per-core provider (compio) they
/// are not, and it runs on that runtime's thread.
pub struct Journal<P: LocalStorageProvider, K: Key = u64> {
    provider: P,
    dir: String,
    id: JournalId,
    tag: u32,
    config: JournalConfig,
    meta_file: MetaFile<P::File>,
    meta: Meta,
    /// The metainfo's floor, as a key.
    floor: K,
    /// Every pair, by number; the last is the active one.
    pairs: BTreeMap<u64, Pair<P::File>>,
    /// Where the next batch goes in the active pair.
    data_end: u64,
    hint_end: u64,
    /// How far the active pair's files hold zeros written durable
    /// ([`JournalConfig::grow_step`]): a batch below these ends moves no
    /// file size.
    data_grown: u64,
    hint_grown: u64,
    /// The active pair holds no batch yet, and a full disk refused one of
    /// its header copies at open: the first batch writes it.
    header_owed: bool,
    last_batch: u64,
    keydir: Keydir<K>,
    /// A commit failed, or was dropped while it wrote: memory may not match
    /// the disk.
    poisoned: bool,
    /// The [`reserve`] is on the disk, as far as this process knows: false
    /// from the open until the first growth writes it again.
    reserved: bool,
    /// Where the next [`Journal::scrub`] goes on; `None` starts a pass.
    scrub_at: Option<scrub::Cursor>,
    /// Where the next [`Journal::merge`] goes on in the oldest pair's hint
    /// file; `None` starts at the oldest pair's first record.
    merge_at: Option<merge::Cursor>,
    /// The newest pair that a scrub found damage in that nothing repairs:
    /// an entry no key points at any more. Its bytes have no twin, and the
    /// open still reads them, so one more fault on that batch makes the
    /// next open refuse. A merge removes the pair ([`Journal::merge`],
    /// [`Journal::holds_stale_damage`]).
    stale: Option<u64>,
}

impl<P: LocalStorageProvider, K: Key> std::fmt::Debug for Journal<P, K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Journal")
            .field("dir", &self.dir)
            .field("pairs", &self.pairs.keys().collect::<Vec<_>>())
            .field("last_batch", &self.last_batch)
            .field("floor", &self.floor)
            .field("keys", &self.keydir.slots.len())
            .field("poisoned", &self.poisoned)
            .finish_non_exhaustive()
    }
}

/// Scan every pair in order, each fenced by the header of the next, into a
/// keydir of the keys from `floor` on; the scan of the last pair comes back
/// with its number. Each pair learns its stretches.
async fn scan_pairs<F: LocalStorageFile, K: Key>(
    pairs: &mut BTreeMap<u64, Pair<F>>,
    headers: &[FileHeader],
    (floor, config): (&K, &JournalConfig),
    context: &Context,
    recovery: &mut Recovery<K>,
) -> Result<(Keydir<K>, Option<(u64, FileScan)>), OpenError> {
    let mut keydir = Keydir::default();
    let mut last = None;
    for (at, (number, pair)) in pairs.iter_mut().enumerate() {
        let fence = headers.get(at + 1).map(|next| Fence {
            last_batch: next.prev_last_batch,
            data_end: next.prev_data_end,
            hint_end: next.prev_hint_end,
        });
        let found = scan(
            (&pair.data, &pair.hint),
            headers[at].prev_last_batch + 1,
            fence,
            config.hint_window,
            context,
            |writes| {
                let places = writes.iter().map(|w| (w.ident, w.hint_at, w.offset));
                pair.stretches.note(places, config.stretch);
                writes.iter().try_for_each(|write| {
                    keydir.apply(Located::from((*number, write)), &write.key, floor)
                })
            },
        )
        .await?;
        recovery.rebuilt += found.rebuilt;
        recovery.torn |= found.torn;
        last = Some((*number, found));
    }
    Ok((keydir, last))
}

/// Hint blocks to write back: the pair, and per batch the offset in its
/// hint file, the bytes and the writes they name.
type Rewrite = (u64, Vec<(u64, Vec<u8>, Vec<Resolved>, bool)>);

/// Which records of a batch a rewrite of its hint region declares again.
enum Rewritten {
    /// Those whose entry is damaged.
    DamagedEntries,
    /// Those whose entry is intact.
    IntactEntries,
    /// Those with a hint record or a key in these bytes of the hint file.
    Block(Range<u64>),
}

/// After the scan: the last batch, the header of the new pair that fences
/// the last one, and the rebuilt hints of its tail batches to write back.
fn next_pair(
    id: JournalId,
    first_file: u64,
    last: Option<(u64, FileScan)>,
) -> (u64, FileHeader, Option<Rewrite>) {
    match last {
        Some((number, found)) => (
            found.last_batch,
            FileHeader {
                journal: id,
                number: number + 1,
                prev: number,
                prev_last_batch: found.last_batch,
                prev_data_end: found.data_end,
                prev_hint_end: found.hint_end,
            },
            Some((number, found.rewrite)),
        ),
        None => (
            0,
            FileHeader {
                journal: id,
                number: first_file.max(1),
                prev: 0,
                prev_last_batch: 0,
                prev_data_end: 0,
                prev_hint_end: 0,
            },
            None,
        ),
    }
}

/// Every directory whose entries name a component of `dir`, from the root
/// down: `.`, `a`, `a/b` for `a/b/c`; `/`, `/a` for `/a/b`. A name created
/// by `create_dir_all` is lost in a crash unless its parent is synced.
fn ancestors_of(dir: &str) -> Vec<String> {
    let mut current = if dir.starts_with('/') { "/" } else { "." }.to_string();
    let mut parents = Vec::new();
    for component in dir.split('/').filter(|c| !c.is_empty() && *c != ".") {
        parents.push(current.clone());
        current = match current.as_str() {
            "." => component.to_string(),
            "/" => format!("/{component}"),
            _ => format!("{current}/{component}"),
        };
    }
    parents
}

/// Make every name on the way to `dir`, and the names inside it, durable.
async fn sync_names<P: LocalStorageProvider>(provider: &P, dir: &str) -> std::io::Result<()> {
    for parent in ancestors_of(dir) {
        provider.sync_dir(&parent).await?;
    }
    provider.sync_dir(dir).await
}

/// The pair numbers in `dir`, each with which of its files exist.
async fn list_pairs<P: LocalStorageProvider>(
    provider: &P,
    dir: &str,
) -> std::io::Result<BTreeMap<u64, (bool, bool)>> {
    let names = match provider.list_dir(dir).await {
        Ok(names) => names,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    let mut pairs: BTreeMap<u64, (bool, bool)> = BTreeMap::new();
    for name in names {
        if let Some((number, is_hint)) = parse_name(&name) {
            let entry = pairs.entry(number).or_default();
            if is_hint {
                entry.1 = true;
            } else {
                entry.0 = true;
            }
        }
    }
    Ok(pairs)
}

/// Delete the files of each pair of `numbers`, whichever exist, durably:
/// a crash after this brings none back, nor the damage that a merge removed
/// with them.
async fn delete_pairs<P: LocalStorageProvider>(
    provider: &P,
    dir: &str,
    numbers: &[u64],
) -> std::io::Result<()> {
    for number in numbers {
        for name in [data_name(*number), hint_name(*number)] {
            let path = format!("{dir}/{name}");
            if provider.exists(&path).await? {
                provider.delete(&path).await?;
            }
        }
    }
    if numbers.is_empty() {
        return Ok(());
    }
    provider.sync_dir(dir).await
}

/// Delete the journal in `dir`, durably, with every other file there: the
/// caller gives this copy up, because an open refused it
/// ([`OpenError::is_evidence`]) or because it starts from nothing.
///
/// A crash can cut the deletion at any point, and what is left never opens
/// as a journal: the meta file goes first, and the other files only once
/// that is durable. Until then [`Journal::open`] answers as before the
/// call; after it, [`OpenError::MetaLost`] while a file pair is left, then
/// `Ok(None)`. On [`OpenError::MetaLost`], call this again. A file pair that
/// went first could take acknowledged batches with it, and the next open
/// would not always know.
///
/// It says [`give_up`](moonpool_buggify::record::give_up) for the directory
/// first, so a simulator counts the copy as lost from the first delete on.
/// No journal may be open in `dir`, and `dir` holds no other directory. A
/// `dir` that does not exist is no error.
///
/// # Errors
/// The provider failed: call it again. It fails each time while a directory
/// is in `dir`.
pub async fn destroy<P: LocalStorageProvider>(provider: &P, dir: &str) -> std::io::Result<()> {
    // Also for a directory that is not there: a crash can have taken it, with
    // files in it that did not say yet whose they were.
    moonpool_buggify::record::give_up(dir);
    if !provider.exists(dir).await? {
        return Ok(());
    }
    let meta = format!("{dir}/{META_NAME}");
    if provider.exists(&meta).await? {
        provider.delete(&meta).await?;
    }
    // Also when no meta file is there: an earlier call can have deleted it
    // with no sync, and a power loss would bring it back.
    provider.sync_dir(dir).await?;
    for name in provider.list_dir(dir).await? {
        provider.delete(&format!("{dir}/{name}")).await?;
    }
    provider.sync_dir(dir).await
}

/// Delete the pairs of `listed` below `first`, the metainfo's first held
/// pair: they held nothing live when it was written, and a deletion left
/// them. Returns the pairs kept and how many were deleted.
async fn drop_below<P: LocalStorageProvider>(
    provider: &P,
    dir: &str,
    mut listed: BTreeMap<u64, (bool, bool)>,
    first: u64,
) -> std::io::Result<(BTreeMap<u64, (bool, bool)>, u32)> {
    let alive = listed.split_off(&first);
    let dead: Vec<u64> = listed.into_keys().collect();
    delete_pairs(provider, dir, &dead).await?;
    let removed = u32::try_from(dead.len()).unwrap_or(u32::MAX);
    Ok((alive, removed))
}

/// The header of an open pair: the copy of either file that checks out.
/// Returns it and how many copies were damaged.
async fn read_header<F: LocalStorageFile>(
    data: &BlockFile<F>,
    hint: &BlockFile<F>,
) -> Result<(Option<FileHeader>, u32), OpenError> {
    let mut found = None;
    let mut damaged = 0;
    let mut other = None;
    for (file, copy) in [(data, DATA_COPY), (hint, HINT_COPY)] {
        if file.size_in_blocks().await? == 0 {
            damaged += 1;
            continue;
        }
        let decode = |block: &[u8]| FileHeader::decode(block, copy);
        let (block, header) = read_decoded(file, 0, BLOCK, decode).await?;
        if let Some(header) = header {
            found = found.or(Some(header));
        } else {
            damaged += 1;
            other = other.or(FileHeader::other_version(&block));
        }
    }
    if found.is_none()
        && let Some(version) = other
    {
        return Err(OpenError::UnsupportedVersion {
            found: version,
            supported: crate::format::VERSION,
        });
    }
    Ok((found, damaged))
}

impl<P: LocalStorageProvider> Journal<P, u64> {
    /// The metainfo of a closed journal, of any key type, read only: no
    /// sync, no repair, nothing created. `Ok(None)` where there is no meta file.
    ///
    /// Do not act on the value as on a promise that holds: a crash inside a
    /// commit can leave the new metainfo in one copy, where one fault still
    /// takes it. Only an open makes it safe.
    ///
    /// # Errors
    /// [`OpenError::MetaLost`] when both copies are damaged; any I/O error.
    pub async fn peek_meta(
        provider: &P,
        dir: &str,
        id: JournalId,
    ) -> Result<Option<Vec<u8>>, OpenError> {
        match MetaFile::<P::File>::peek(provider, dir, id).await? {
            Some(meta) => Ok(Some(meta.bytes)),
            None => Ok(None),
        }
    }

    /// Every position that holds something, in order: [`keys`](Self::keys)
    /// of a journal of positions.
    pub fn positions(&self) -> impl Iterator<Item = (u64, State)> + '_ {
        self.keys()
    }
}

impl<P: LocalStorageProvider, K: Key> Journal<P, K> {
    /// Create a journal in `dir`, holding the metainfo `meta` and nothing
    /// else, durable on return.
    ///
    /// # Errors
    /// [`OpenError::AlreadyExists`] if `dir` holds a meta file or a file
    /// pair; any I/O error. After an I/O error [`open`](Self::open) finds
    /// either no journal or an empty one, also while the disk is full.
    pub async fn create(
        provider: P,
        dir: &str,
        id: JournalId,
        config: JournalConfig,
        meta: &[u8],
    ) -> Result<Self, OpenError> {
        Self::create_in(provider, dir, id, config, meta).await
    }

    async fn create_in(
        provider: P,
        dir: &str,
        id: JournalId,
        config: JournalConfig,
        meta: &[u8],
    ) -> Result<Self, OpenError> {
        check_config(&config)?;
        if meta.len() > META_MAX {
            return Err(OpenError::InvalidConfig(
                "the first metainfo exceeds META_MAX",
            ));
        }
        provider.create_dir_all(dir).await?;
        sync_names(&provider, dir).await?;
        if provider.exists(&format!("{dir}/{META_NAME}")).await?
            || !list_pairs(&provider, dir).await?.is_empty()
        {
            return Err(OpenError::AlreadyExists);
        }
        remove_leftover(&provider, dir).await?;
        let first = Meta {
            seq: 1,
            journal: id,
            floor: K::min_key().to_bytes(),
            high_water: 0,
            first_file: 1,
            bytes: meta.to_vec(),
        };
        // The reserve goes first: once the metainfo is there, an open starts
        // the first pair when this call does not get that far, and it must
        // find the space for it.
        reserve::fill(&provider, dir).await?;
        let meta_file = MetaFile::create(&provider, dir, &first, config.declares_unnamed()).await?;
        let header = FileHeader {
            journal: id,
            number: 1,
            prev: 0,
            prev_last_batch: 0,
            prev_data_end: 0,
            prev_hint_end: 0,
        };
        let mut journal = Self {
            tag: journal_tag(id),
            provider,
            dir: dir.to_string(),
            id,
            config,
            meta_file,
            meta: first,
            floor: K::min_key(),
            pairs: BTreeMap::new(),
            data_end: BLOCK_U64,
            hint_end: BLOCK_U64,
            data_grown: BLOCK_U64,
            hint_grown: BLOCK_U64,
            header_owed: false,
            last_batch: 0,
            keydir: Keydir::default(),
            poisoned: false,
            reserved: true,
            scrub_at: None,
            merge_at: None,
            stale: None,
        };
        journal.start_pair(&header).await?;
        journal.claim_copy();
        Ok(journal)
    }

    /// Claim the meta file for the journal's shard, when it names one, and
    /// for each of its [`claims`](JournalConfig::claims): the machine holds
    /// a copy while the file is there, also an empty journal that holds no
    /// record ([`moonpool_buggify::record::claim`]).
    fn claim_copy(&self) {
        let meta = format!("{}/{META_NAME}", self.dir);
        for shard in self.config.shard.iter().chain(&self.config.claims) {
            moonpool_buggify::record::claim(shard, &meta);
        }
        for prefix in &self.config.families {
            moonpool_buggify::record::claim_family(prefix, &meta);
        }
    }

    /// Open the journal in `dir` and recover it. `Ok(None)`: there is no
    /// journal here (no meta file, no file pair).
    ///
    /// Opening reads the hint files of every pair, and the entries of the
    /// last batch, judges what it reads ([`Recovery`]), then starts a new
    /// pair, as bitcask starts a fresh write file at each open: the new
    /// pair's header fences the tail of the one before, so no later open
    /// judges that tail again. A last pair that no batch went into has no
    /// tail, and stays the active one; its header copies are written again.
    ///
    /// A full disk does not stop an open: the new pair takes the space of
    /// the journal's reserve, a file of 32 KiB kept for this.
    ///
    /// Everything opening reports is what the device holds. A process that
    /// restarted without a power loss finds its predecessor's writes in the
    /// page cache: the unsynced ones, and those of a commit whose writeback
    /// failed (fsyncgate), which the kernel marked clean although the device
    /// never got them. So opening syncs each file, then drops its cached
    /// pages, before it reads it.
    ///
    /// # Errors
    /// The evidence variants of [`OpenError`] ([`OpenError::is_evidence`])
    /// when the journal cannot be trusted; [`OpenError::Io`] when the
    /// provider fails (open again).
    pub async fn open(
        provider: P,
        dir: &str,
        id: JournalId,
        config: JournalConfig,
    ) -> Result<Option<(Self, Recovery<K>)>, OpenError> {
        Self::open_in(provider, dir, id, config).await
    }

    async fn open_in(
        provider: P,
        dir: &str,
        id: JournalId,
        config: JournalConfig,
    ) -> Result<Option<(Self, Recovery<K>)>, OpenError> {
        check_config(&config)?;
        if provider.exists(dir).await? {
            sync_names(&provider, dir).await?;
        }
        let listed = list_pairs(&provider, dir).await?;
        let Some((meta_file, meta, meta_repaired)) =
            MetaFile::open(&provider, dir, id, config.declares_unnamed()).await?
        else {
            if listed.is_empty() {
                return Ok(None);
            }
            return Err(OpenError::MetaLost);
        };
        remove_leftover(&provider, dir).await?;
        let tag = journal_tag(id);
        let mut recovery = Recovery::<K> {
            meta_repaired,
            ..Recovery::default()
        };

        let listed = drop_below(&provider, dir, listed, meta.first_file).await?;
        recovery.files_removed += listed.1;
        let listed = listed.0;

        let (mut pairs, headers) = Self::open_pairs(
            &provider,
            dir,
            id,
            &listed,
            (&config, meta.first_file),
            &mut recovery,
        )
        .await?;

        let floor = K::from_bytes(&meta.floor).ok_or(OpenError::WrongKeyType {
            batch: 0,
            len: meta.floor.len(),
        })?;
        let context = Context {
            tag,
            high_water: meta.high_water,
            seq_stamp: meta.seq_stamp(),
        };
        let (keydir, last) = scan_pairs(
            &mut pairs,
            &headers,
            (&floor, &config),
            &context,
            &mut recovery,
        )
        .await?;

        // Until the new pair fences it, the last pair's hint file past its
        // last record (grown zeros, the hints of a torn batch) is read by
        // the next open: it stays the active pair's tail.
        let (hint_end, hint_grown) = match &last {
            Some((number, found)) => (
                found.hint_end,
                // The header block of a half-made pair is written below.
                (blocks_held(&pairs[number].hint).await? * BLOCK_U64).max(BLOCK_U64),
            ),
            None => (BLOCK_U64, BLOCK_U64),
        };
        let (last_batch, fence_header, rewrite) = next_pair(id, meta.first_file, last);
        let unused = match pairs.last_key_value() {
            Some((&number, pair)) if pair.is_unused().await? => Some(number),
            _ => None,
        };
        if last_batch < meta.high_water {
            return Err(OpenError::LostBatch {
                batch: last_batch + 1,
            });
        }
        recovery.corrupt = keydir.damaged();
        recovery.last_batch = last_batch;

        pair::trim_sealed(&pairs, &headers).await?;

        let mut journal = Self {
            provider,
            dir: dir.to_string(),
            id,
            tag,
            config,
            meta_file,
            meta,
            floor,
            pairs,
            data_end: BLOCK_U64,
            hint_end,
            data_grown: BLOCK_U64,
            hint_grown,
            header_owed: false,
            last_batch,
            keydir,
            poisoned: false,
            reserved: false,
            scrub_at: None,
            merge_at: None,
            stale: None,
        };

        let tail = (unused, rewrite, &fence_header);
        journal.start_active_pair(tail, &mut recovery).await?;
        journal.claim_copy();
        Ok(Some((journal, recovery)))
    }

    /// The end of an open: the pair that takes the next batch, `unused` or a
    /// new one that seals the last one, and good header copies everywhere.
    async fn start_active_pair(
        &mut self,
        (unused, rewrite, fence_header): (Option<u64>, Option<Rewrite>, &FileHeader),
        recovery: &mut Recovery<K>,
    ) -> Result<(), OpenError> {
        if let Some(number) = unused {
            // A pair with no batch in it has no tail to fence: it stays the
            // active one. It goes on with both header copies written again,
            // as a new pair does: a crash may have taken the zeros of one,
            // which no read shows (see `tail_rewrite`).
            self.header_owed = !self.write_headers_at_open(number, true).await?;
        } else {
            recovery.hints_rewritten = self.seal_tail(rewrite, fence_header).await?;
        }
        if recovery.headers_damaged > 0 {
            // The twins served. A second fault on one of them would refuse
            // the journal, so no pair waits for a scrub.
            let numbers: Vec<u64> = self.pairs.keys().copied().collect();
            for number in numbers {
                self.write_headers_at_open(number, false).await?;
            }
        }
        Ok(())
    }

    /// Write the damaged header copies of pair `number` at open, or with
    /// `renew` both when none is damaged: a crash of the write of a good copy
    /// must not leave the pair with none. A full disk may refuse the write (a
    /// crash can leave a copy with no room of its own): the twin serves then,
    /// and the answer is false.
    async fn write_headers_at_open(&mut self, number: u64, renew: bool) -> std::io::Result<bool> {
        let written = match self.write_headers(number, |intact| !intact).await {
            Ok(0) if renew => self.write_headers(number, |_| true).await,
            written => written,
        };
        match written {
            Err(error) if is_full(&error) => Ok(false),
            written => written.map(|_| true),
        }
    }

    /// Write the hints of the last pair's tail batches back, start the pair
    /// whose header `fence` seals the last one, and trim that one. Returns
    /// whether a hint written back was a rebuilt one.
    ///
    /// The hints go before the fence when every entry is intact: a crash
    /// between the two then leaves a tail that the next open rebuilds again,
    /// not a sealed pair with hints missing. Next to a damaged entry the
    /// fence goes first: a crash that tears this write would otherwise leave
    /// nothing that proves the batch durable, and the next open would drop
    /// it. From the fence on, every open holds a record with a damaged entry,
    /// so it is declared before the fence.
    async fn seal_tail(
        &mut self,
        rewrite: Option<Rewrite>,
        fence: &FileHeader,
    ) -> std::io::Result<bool> {
        let (number, batches) = rewrite.unwrap_or_default();
        let damaged = batches
            .iter()
            .any(|(_, _, writes, _)| writes.iter().any(|write| write.damaged));
        if damaged {
            for (at, _, writes, _) in &batches {
                self.declare_rewrite(number, writes, *at, &Rewritten::DamagedEntries);
            }
            self.start_pair(fence).await?;
        }
        let mut rewritten = false;
        for (at, bytes, writes, rebuilt) in batches {
            self.declare_rewrite(number, &writes, at, &Rewritten::IntactEntries);
            self.declare_hints_again(number, &writes, at..at + u64_of(bytes.len()));
            let mut buf = block_buf(bytes.len());
            buf.as_mut_slice().copy_from_slice(&bytes);
            write_blocks_durable(&self.pairs[&number].hint, at / BLOCK_U64, buf).await?;
            rewritten |= rebuilt;
        }
        if !damaged {
            self.start_pair(fence).await?;
        }
        if let Some(sealed) = self.pairs.get(&fence.prev) {
            pair::trim(sealed, fence.prev_data_end, fence.prev_hint_end).await?;
        }
        Ok(rewritten)
    }

    /// Create the pair `header` names and make it the active one. When the
    /// disk is full, the space comes from the [`reserve`].
    ///
    /// On an [`is_full`] error nothing is left of the pair, durably, so the
    /// journal may go on without it. On any other error the next open
    /// deletes the half-made pair (a crashed creation), or goes on with it
    /// when one of its header copies reads.
    async fn start_pair(&mut self, header: &FileHeader) -> std::io::Result<()> {
        let options = (self.config.direct_io, self.config.declares_unnamed());
        let mut created = pair::create(&self.provider, &self.dir, header, options).await;
        if created.as_ref().is_err_and(is_full) {
            self.drop_half_made(header.number).await?;
            self.reserved = false;
            if reserve::release(&self.provider, &self.dir).await? {
                created = pair::create(&self.provider, &self.dir, header, options).await;
                if created.as_ref().is_err_and(is_full) {
                    self.drop_half_made(header.number).await?;
                }
            }
        }
        self.pairs.insert(header.number, created?);
        self.data_end = BLOCK_U64;
        self.hint_end = BLOCK_U64;
        self.data_grown = BLOCK_U64;
        self.hint_grown = BLOCK_U64;
        self.header_owed = false;
        Ok(())
    }

    /// Delete what a failed creation left of pair `number`, durably: were it
    /// to come back after a crash, its header would fence the active pair
    /// before the batches committed since.
    async fn drop_half_made(&self, number: u64) -> std::io::Result<()> {
        delete_pairs(&self.provider, &self.dir, &[number]).await
    }

    /// Open every listed pair, read through to the device, and its header.
    /// The newest pair may be what a crashed creation left: a file missing
    /// or a header torn, and nothing past the header. It is deleted.
    async fn open_pairs(
        provider: &P,
        dir: &str,
        id: JournalId,
        listed: &BTreeMap<u64, (bool, bool)>,
        (config, first_file): (&JournalConfig, u64),
        recovery: &mut Recovery<K>,
    ) -> Result<(BTreeMap<u64, Pair<P::File>>, Vec<FileHeader>), OpenError> {
        let newest = listed.keys().next_back().copied();
        let mut pairs = BTreeMap::new();
        let mut headers = Vec::new();
        for (&number, &(has_data, has_hint)) in listed {
            let is_newest = Some(number) == newest;
            if !(has_data && has_hint) {
                if is_newest && Self::only_headers(provider, dir, number).await? {
                    delete_pairs(provider, dir, &[number]).await?;
                    recovery.files_removed += 1;
                    continue;
                }
                let name = if has_data {
                    hint_name(number)
                } else {
                    data_name(number)
                };
                return Err(OpenError::BadFile {
                    name,
                    reason: "one file of the pair is missing",
                });
            }
            let data = open_file(
                provider,
                &format!("{dir}/{}", data_name(number)),
                config.direct_io,
            )
            .await?;
            let hint = open_file(
                provider,
                &format!("{dir}/{}", hint_name(number)),
                config.direct_io,
            )
            .await?;
            read_from_device(&data).await?;
            read_from_device(&hint).await?;
            let (header, damaged) = read_header(&data, &hint).await?;
            // A crashed creation: no header copy decodes and nothing is past
            // them. One damaged copy is a fault its twin serves, even on an
            // empty pair.
            let torn_creation = is_newest
                && header.is_none()
                && blocks_held(&data).await? <= 1
                && blocks_held(&hint).await? <= 1;
            if torn_creation {
                drop((data, hint));
                delete_pairs(provider, dir, &[number]).await?;
                recovery.files_removed += 1;
                continue;
            }
            recovery.headers_damaged += damaged;
            let Some(header) = header else {
                return Err(OpenError::BadFile {
                    name: data_name(number),
                    reason: "both header copies are damaged",
                });
            };
            if header.journal != id {
                return Err(OpenError::WrongJournal {
                    found: header.journal.0,
                });
            }
            if header.number != number {
                return Err(OpenError::BadFile {
                    name: data_name(number),
                    reason: "the header names another pair",
                });
            }
            if let Some(prev) = headers.last().map(|h: &FileHeader| h.number) {
                if header.prev != prev {
                    return Err(OpenError::BadFile {
                        name: data_name(number),
                        reason: "the pair before it is missing",
                    });
                }
            } else if header.prev != 0 && header.prev >= first_file {
                // The oldest pair kept names a pair the metainfo did not
                // let go: it is lost.
                return Err(OpenError::BadFile {
                    name: data_name(header.prev),
                    reason: "a pair the metainfo keeps is missing",
                });
            }
            headers.push(header);
            let pair = Pair {
                data,
                hint,
                header,
                stretches: Stretches::default(),
            };
            pairs.insert(number, pair);
        }
        Ok((pairs, headers))
    }

    /// Whether the pair's files that exist hold nothing past a header.
    async fn only_headers(provider: &P, dir: &str, number: u64) -> std::io::Result<bool> {
        for name in [data_name(number), hint_name(number)] {
            let path = format!("{dir}/{name}");
            if provider.exists(&path).await? {
                let file = provider
                    .open(&path, moonpool_core::OpenOptions::read_only())
                    .await?;
                if file.size().await? > BLOCK_U64 {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// The caller's metainfo.
    #[must_use]
    pub fn meta(&self) -> &[u8] {
        &self.meta.bytes
    }

    /// Keys below this are gone.
    #[must_use]
    pub fn floor(&self) -> &K {
        &self.floor
    }

    /// The number of the last batch in the log (0 before the first).
    #[must_use]
    pub fn last_batch(&self) -> u64 {
        self.last_batch
    }

    /// The journal's identity.
    #[must_use]
    pub fn id(&self) -> JournalId {
        self.id
    }

    /// The numbers of the file pairs, oldest first; the last is the active
    /// one.
    #[must_use]
    pub fn pairs(&self) -> Vec<u64> {
        self.pairs.keys().copied().collect()
    }

    /// What `key` holds, without reading it.
    #[must_use]
    pub fn state(&self, key: impl Borrow<K>) -> State {
        self.keydir
            .slots
            .get(key.borrow())
            .map_or(State::Empty, state_of)
    }

    /// Every key that holds something, in order.
    pub fn keys(&self) -> impl Iterator<Item = (K, State)> + '_ {
        self.keydir
            .slots
            .iter()
            .map(|(key, at)| (key.clone(), state_of(at)))
    }

    /// The keys whose entry is known damaged, in order, with the identity
    /// that survived: what [`state`](Self::state) answers
    /// [`State::Corrupt`] for. An open, a read, a merge or a scrub found the
    /// damage, and no batch wrote or dropped the key since. This costs the
    /// damaged keys, not a walk of all of them.
    #[must_use]
    pub fn damaged(&self) -> Vec<(K, Id)> {
        self.keydir.damaged()
    }

    /// Declare the live records of `writes`, all the writes of the batch
    /// whose hint region starts at `hint_off` in pair `file`'s hint file,
    /// as it is written again: those of `rewritten` (see
    /// [`records::declare_rewrite`]). A journal that names no shard but claims
    /// copies declares only entries, so it declares the damaged ones again and
    /// no other: a rewrite of hints does not change the rest.
    fn declare_rewrite(
        &self,
        file: u64,
        writes: &[Resolved],
        hint_off: u64,
        rewritten: &Rewritten,
    ) {
        if !self.declares_units() {
            return;
        }
        let (data, hint) = self.paths(file);
        if let Some(shard) = &self.config.shard {
            let count = u16::try_from(writes.len()).expect("bounded by MAX_BATCH_RECORDS");
            let slots_end = hint_off + slot_blocks(count) * BLOCK_U64;
            let end = slots_end + key_area_len(writes.iter().map(|w| &w.ident));
            let touches = |write: &Resolved| match rewritten {
                Rewritten::DamagedEntries => write.damaged,
                Rewritten::IntactEntries => !write.damaged,
                Rewritten::Block(block) => {
                    let slot = write.hint_at..write.hint_at + RECORD_U64;
                    let meets = |r: &Range<u64>| r.start < block.end && block.start < r.end;
                    meets(&slot) || write.key_area().is_some_and(|area| meets(&area))
                }
            };
            records::declare_rewrite::<K>(shard, (&hint, &data), writes, (slots_end, end), |w| {
                touches(w) && self.is_live(file, w)
            });
        } else if matches!(rewritten, Rewritten::DamagedEntries) {
            let damaged = |w: &Resolved| w.damaged && self.is_live(file, w);
            records::declare_entries(&data, &records::puts_of::<K>(writes, damaged), true);
        }
    }

    /// Whether `write`, read from pair `file`, is the copy of its key the
    /// journal reads.
    fn is_live(&self, file: u64, write: &Resolved) -> bool {
        K::from_bytes(&write.key).is_some_and(|key| {
            self.keydir
                .slots
                .get(&key)
                .is_some_and(|at| at.holds(file, write))
        })
    }

    /// Where `key`'s hint record and entry live: for diagnostics, and
    /// to aim a storage fault in a test. `None` when nothing is live there.
    ///
    /// # Errors
    /// As for [`read`](Self::read), but the entry itself is not checked: the
    /// layout of a damaged entry is where the damage is.
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "the memory of the journal holds each place today; #954 moves the old ones to the disk"
    )]
    pub async fn layout(&mut self, key: impl Borrow<K>) -> Result<Option<Layout>, ReadError<K>> {
        let Some(at) = self.keydir.slots.get(key.borrow()) else {
            return Ok(None);
        };
        let hint = format!("{}/{}", self.dir, hint_name(at.file));
        Ok(Some(Layout {
            id: at.ident.id,
            record: Region {
                path: hint.clone(),
                bytes: at.hint_at..at.hint_at + RECORD_U64,
            },
            key: at.key_at.map(|key_at| Region {
                path: hint,
                bytes: key_at..key_at + u64::from(at.ident.key_len),
            }),
            entry: Region {
                path: format!("{}/{}", self.dir, data_name(at.file)),
                bytes: at.offset
                    ..at.offset
                        + ENTRY_HEADER_U64
                        + u64::from(at.ident.key_len)
                        + u64::from(at.ident.len),
            },
        }))
    }

    /// Read the entry under `key` and check it against its identity.
    ///
    /// A read that finds the entry damaged marks it corrupt, as a
    /// [`scrub`](Self::scrub) does: [`state`](Self::state) then answers
    /// [`State::Corrupt`], and no scrub reports the key again. The caller
    /// knows the damage from this answer; a write of the key ends it. The
    /// mark is sticky (a later read answers from it, with no new check)
    /// and lives in memory: a reopen forgets it.
    ///
    /// # Errors
    /// [`ReadError::Empty`] when nothing is live there;
    /// [`ReadError::Damaged`] when the bytes are damaged (a medium error
    /// counts); [`ReadError::Io`] when the provider fails otherwise.
    pub async fn read(&mut self, key: impl Borrow<K>) -> Answer<K> {
        let key = key.borrow();
        let empty = || ReadError::Empty { key: key.clone() };
        let at = *self.keydir.slots.get(key).ok_or_else(empty)?;
        let damaged = || ReadError::Damaged {
            key: key.clone(),
            id: at.ident.id,
            stamp: at.ident.stamp,
        };
        if at.damaged {
            return Err(damaged());
        }
        let pair = self.pairs.get(&at.file).ok_or_else(empty)?;
        let want = at.want();
        // The keydir names only entries that the file holds.
        let run = read_run(&pair.data, u64::MAX, &[want], self.tag).await?;
        let Some(entry) = run.checked(&want, self.tag) else {
            self.keydir.mark_damaged(key, at.file, at.offset);
            return Err(damaged());
        };
        Ok(Entry {
            key: key.clone(),
            id: at.ident.id,
            stamp: at.ident.stamp,
            payload: entry.payload.to_vec(),
        })
    }

    /// Read the keys in `range`, in order, until their entries take `limit`
    /// bytes: what each [`read`](Self::read) answers, and where to go on.
    ///
    /// An entry counts the bytes it takes on the disk (its header, its key
    /// and its payload, padded to 8 bytes), damaged or not. The replay stops
    /// before the entry that would pass `limit`, but it always reads the
    /// first one, so a caller that goes on from [`Replay::next`] reaches the
    /// end with any limit. `u64::MAX` reads the whole range at once.
    ///
    /// The entries are read pair by pair in file order, in runs
    /// (`runs`): entries that sit close together cost one
    /// read, not one each.
    ///
    /// An empty or reversed range (its start above its end) reads
    /// nothing. Each entry found damaged is marked corrupt, as for `read`.
    ///
    /// # Errors
    /// An I/O error that is not the medium's.
    pub async fn replay(
        &mut self,
        range: impl RangeBounds<K>,
        limit: u64,
    ) -> Result<Replay<K>, std::io::Error> {
        let bounds = (range.start_bound(), range.end_bound());
        let mut located: Vec<(&K, Located)> = Vec::new();
        let mut next = None;
        let mut bytes = 0_u64;
        if !holds_nothing(&bounds) {
            for (key, at) in self.keydir.slots.range(bounds) {
                bytes = bytes.saturating_add(at.ident.footprint());
                if bytes > limit && !located.is_empty() {
                    next = Some(key.clone());
                    break;
                }
                located.push((key, *at));
            }
        }
        // A key whose pair is gone reads as empty, as for `read`.
        let mut answers: Vec<Answer<K>> = located
            .iter()
            .map(|(key, _)| {
                Err(ReadError::Empty {
                    key: (*key).clone(),
                })
            })
            .collect();
        // The live entries of each pair, as indexes into `located`.
        let mut by_pair: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
        for (index, (key, at)) in located.iter().enumerate() {
            if at.damaged {
                answers[index] = Err(ReadError::Damaged {
                    key: (*key).clone(),
                    id: at.ident.id,
                    stamp: at.ident.stamp,
                });
            } else if self.pairs.contains_key(&at.file) {
                by_pair.entry(at.file).or_default().push(index);
            }
        }
        let mut found_damaged = Vec::new();
        for (number, mut indexes) in by_pair {
            let data = &self.pairs[&number].data;
            indexes.sort_unstable_by_key(|index| located[*index].1.offset);
            let wants: Vec<Want> = indexes.iter().map(|i| located[*i].1.want()).collect();
            let data_len = blocks_held(data).await? * BLOCK_U64;
            for run_range in plan(&wants) {
                let run = read_run(data, data_len, &wants[run_range.clone()], self.tag).await?;
                for (index, want) in indexes[run_range.clone()].iter().zip(&wants[run_range]) {
                    let (key, at) = &located[*index];
                    answers[*index] = if let Some(entry) = run.checked(want, self.tag) {
                        Ok(Entry {
                            key: (*key).clone(),
                            id: at.ident.id,
                            stamp: at.ident.stamp,
                            payload: entry.payload.to_vec(),
                        })
                    } else {
                        found_damaged.push(((*key).clone(), *at));
                        Err(ReadError::Damaged {
                            key: (*key).clone(),
                            id: at.ident.id,
                            stamp: at.ident.stamp,
                        })
                    };
                }
            }
        }
        let entries = located
            .into_iter()
            .zip(answers)
            .map(|((key, _), answer)| (key.clone(), answer))
            .collect();
        for (key, at) in found_damaged {
            self.keydir.mark_damaged(&key, at.file, at.offset);
        }
        Ok(Replay { entries, next })
    }

    /// Make `batch` durable: whole, or absent after a crash.
    ///
    /// The entries go to the active data file on a fresh block, durable;
    /// then their hint records (and the batch's key area) to the hint file
    /// on a fresh block, durable; then, when the batch changes the metainfo
    /// or the floor, the two metainfo copies one after the other, and both
    /// read back from the device. A hint
    /// record is written only once every entry of its batch is durable, so
    /// an intact hint proves its entry was written.
    ///
    /// # Errors
    /// [`CommitError::BelowFloor`], [`CommitError::KeyTooLarge`],
    /// [`CommitError::MetaTooLarge`] and [`CommitError::BatchTooLarge`]
    /// before anything is written; [`CommitError::NoSpace`], with nothing of
    /// the batch left on the disk; [`CommitError::Io`] (the journal is then poisoned: reopen);
    /// [`CommitError::Poisoned`] after an earlier failure.
    pub async fn commit(&mut self, batch: Batch<K>) -> Result<(), CommitError<K>> {
        if self.poisoned {
            return Err(CommitError::Poisoned);
        }
        let floor = match &batch.floor {
            Some(floor) if *floor > self.floor => floor.clone(),
            _ => self.floor.clone(),
        };
        if floor.byte_len() > self.config.max_key_len {
            return Err(CommitError::KeyTooLarge {
                len: floor.byte_len(),
            });
        }
        if let Some(meta) = &batch.meta
            && meta.len() > META_MAX
        {
            return Err(CommitError::MetaTooLarge { len: meta.len() });
        }
        for write in &batch.writes {
            let longest = match write {
                Write::Put { key, .. } => key.byte_len(),
                Write::Clear { start, end, .. } => {
                    let len = |bound: &Bound<K>| match bound {
                        Bound::Included(key) | Bound::Excluded(key) => key.byte_len(),
                        Bound::Unbounded => 0,
                    };
                    len(start).max(len(end))
                }
            };
            if longest > self.config.max_key_len {
                return Err(CommitError::KeyTooLarge { len: longest });
            }
            if let Write::Put { key, .. } = write
                && *key < floor
            {
                return Err(CommitError::BelowFloor {
                    key: key.clone(),
                    floor,
                });
            }
        }
        if batch.writes.len() > MAX_BATCH_RECORDS {
            return Err(CommitError::BatchTooLarge);
        }
        let entry_bytes = batch
            .writes
            .iter()
            .map(write_footprint)
            .fold(0_u64, u64::saturating_add);
        if entry_bytes > MAX_OFFSET / 2 {
            return Err(CommitError::BatchTooLarge);
        }
        self.commit_unchecked(batch, floor, entry_bytes, false)
            .await
    }

    /// Write a checked batch. `release`: write the metainfo when the
    /// oldest pair no longer holds a live key, even if the batch changes
    /// neither the floor nor the metainfo, so that pair is deleted (a
    /// merge).
    async fn commit_unchecked(
        &mut self,
        batch: Batch<K>,
        floor: K,
        entry_bytes: u64,
        release: bool,
    ) -> Result<(), CommitError<K>> {
        // Poisoned from the first await until memory follows the disk: a
        // commit dropped in the middle leaves it poisoned.
        self.poisoned = true;
        let mut issued = false;
        let result = self
            .commit_inner(batch, (floor, entry_bytes, release), &mut issued)
            .await;
        match result {
            Ok(()) => {
                self.poisoned = false;
                Ok(())
            }
            Err(error) => match CopyChanged::<K>::key_in(&error) {
                Some(key) => {
                    // Refused while the batch was encoded, before its first
                    // write (a roll before it may have started a new, empty
                    // pair, which memory records): memory still matches the
                    // disk, and the originals stay live.
                    self.poisoned = false;
                    Err(CommitError::CopyChanged { key })
                }
                None if !issued && is_full(&error) => {
                    // The files may hold more zeros, and a roll may have
                    // started a new, empty pair, which memory records.
                    self.poisoned = false;
                    Err(CommitError::NoSpace { error })
                }
                None => Err(CommitError::Io {
                    error,
                    durable: if issued {
                        Durable::Unknown
                    } else {
                        Durable::No
                    },
                }),
            },
        }
    }

    async fn commit_inner(
        &mut self,
        batch: Batch<K>,
        (floor, entry_bytes, release): (K, u64, bool),
        issued: &mut bool,
    ) -> std::io::Result<()> {
        let raises_floor = floor > self.floor;
        if !batch.writes.is_empty() {
            if self.data_end > self.config.max_file_size || self.data_end + entry_bytes > MAX_OFFSET
            {
                self.roll().await?;
            }
            self.write_batch(&batch.writes, issued).await?;
        }
        let releases = release && self.first_live_pair() > self.first_pair();
        if raises_floor || batch.meta.is_some() || releases {
            if !batch.writes.is_empty() {
                // The batch is durable and the metainfo still names the old
                // one.
                moonpool_buggify::hint!("journal: batch durable, metainfo stale", HINT_PROB).await;
            }
            self.keydir.remove_below(&floor);
            let first_file = self.first_live_pair();
            let next = Meta {
                seq: self.meta.seq + 1,
                journal: self.id,
                floor: floor.to_bytes(),
                high_water: self.last_batch,
                first_file,
                bytes: batch.meta.unwrap_or_else(|| self.meta.bytes.clone()),
            };
            *issued = true;
            self.meta_file.update(&next).await?;
            self.meta = next;
            self.floor = floor;
            self.delete_below(first_file).await?;
        }
        Ok(())
    }

    /// Whether a scrub found damage that only a merge removes: an entry
    /// that no key points at any more, in a pair that is still here. Call
    /// [`merge`](Self::merge) until this is false, whatever the count of
    /// pairs: the merge closes the active pair first when it is the one. A
    /// merge stops at a live damaged entry ([`Merge::damaged`]): write that
    /// key again or clear it first, or this stays true.
    #[must_use]
    pub fn holds_stale_damage(&self) -> bool {
        self.stale
            .is_some_and(|pair| self.pairs.contains_key(&pair))
    }

    /// The bytes that the batches take in the files of the journal, live and
    /// dead ones and their padding: not the headers, the metainfo, nor the
    /// zeros that the active files grow ahead.
    #[must_use]
    pub fn written_bytes(&self) -> u64 {
        self.closed_bytes() + self.active_bytes()
    }

    /// The part of [`written_bytes`](Self::written_bytes) that a live key
    /// still needs.
    #[must_use]
    pub fn live_bytes(&self) -> u64 {
        self.keydir.live_bytes
    }

    /// Whether a [`merge`](Self::merge) is worth its writes, bitcask's
    /// `needs_merge/2`. It is when one of these holds:
    ///
    /// - The batches take at least [`JournalConfig::merge_from`] bytes, and
    ///   [`MERGE_DEAD_PERCENT`] percent of them or more are dead (bitcask's
    ///   `frag_merge_trigger`). The padding of a batch counts as dead,
    ///   because a merge packs many small batches into one.
    /// - It has many more pairs than its bytes fill, and less than
    ///   [`JournalConfig::merge_from`] live bytes. Each open starts a pair,
    ///   so a journal that is opened often and written little collects small
    ///   ones, and each holds two open files. The small pairs are the newest
    ///   and a merge takes the oldest first, so in a journal with more live
    ///   bytes this rule would copy large live pairs to be rid of a small
    ///   one: there, only dead bytes count.
    /// - It [holds stale damage](Self::holds_stale_damage), which goes only
    ///   with its pair.
    ///
    /// Call [`merge`](Self::merge) once after a commit when this is true,
    /// with a budget of [`MERGE_BATCH`] or more, and above the size of a
    /// commit, so that the merge gains on the commits. A loop that merges
    /// with such a budget until this is false ends, except in two cases,
    /// where it must stop: a merge
    /// that reports a damaged entry ([`Merge::damaged`]) goes no further
    /// before the caller writes that entry again, and a merge on a full disk
    /// ([`CommitError::NoSpace`]) frees nothing.
    #[must_use]
    pub fn needs_merge(&self) -> bool {
        self.holds_stale_damage() || self.needs_merge_for_dead_bytes() || self.has_small_pairs()
    }

    fn needs_merge_for_dead_bytes(&self) -> bool {
        let written = self.written_bytes();
        let dead = written.saturating_sub(self.live_bytes());
        written >= self.config.merge_from
            && u128::from(dead) * 100 >= u128::from(written) * u128::from(MERGE_DEAD_PERCENT)
    }

    /// Whether a journal of few live bytes has more pairs than two for each
    /// file size of bytes, and [`SMALL_PAIRS`] more.
    fn has_small_pairs(&self) -> bool {
        if self.live_bytes() >= self.config.merge_from {
            return false;
        }
        let filled = self.written_bytes() / self.config.max_file_size.max(1);
        u64_of(self.pairs.len()) > SMALL_PAIRS + 2 * filled
    }

    /// Whether a merge closes the active pair first, so that it is an input
    /// like the others: it holds stale damage, or at least half of the
    /// bytes of a journal that needs a merge for its dead ones.
    fn closes_active_pair(&self) -> bool {
        self.stale.is_some_and(|pair| pair == self.active_pair())
            || (self.needs_merge_for_dead_bytes() && self.active_bytes() >= self.closed_bytes())
    }

    /// The bytes of the batches in the active pair.
    fn active_bytes(&self) -> u64 {
        batch_bytes(self.data_end, self.hint_end)
    }

    /// The bytes of the batches in the pairs before the active one: the
    /// header of each pair says where the one before it ends.
    fn closed_bytes(&self) -> u64 {
        self.pairs
            .values()
            .skip(1)
            .map(|pair| batch_bytes(pair.header.prev_data_end, pair.header.prev_hint_end))
            .sum()
    }

    /// The oldest pair that must stay: the oldest any key points into,
    /// or the active one. Every pair before it holds nothing live, and its
    /// tombstones can only clear what is older still, which is gone too:
    /// bitcask drops a tombstone only when no older file is left.
    fn first_pair(&self) -> u64 {
        *self.pairs.keys().next().expect("an active pair")
    }

    fn first_live_pair(&self) -> u64 {
        let active = *self.pairs.keys().next_back().expect("an active pair");
        self.keydir
            .refs
            .keys()
            .next()
            .map_or(active, |oldest| (*oldest).min(active))
    }

    /// Delete every pair below `first`: the durable metainfo says they hold
    /// nothing live, so an open deletes what a crash in here leaves of them.
    async fn delete_below(&mut self, first: u64) -> std::io::Result<()> {
        let dead: Vec<u64> = self.pairs.range(..first).map(|(n, _)| *n).collect();
        for number in &dead {
            self.pairs.remove(number);
        }
        delete_pairs(&self.provider, &self.dir, &dead).await
    }

    /// Start a new pair: bitcask's `wrap_write_file/1`. Its header fences
    /// the active pair where the next batch would have gone.
    async fn roll(&mut self) -> std::io::Result<()> {
        let active = *self.pairs.keys().next_back().expect("an active pair");
        let header = FileHeader {
            journal: self.id,
            number: active + 1,
            prev: active,
            prev_last_batch: self.last_batch,
            prev_data_end: self.data_end,
            prev_hint_end: self.hint_end,
        };
        self.start_pair(&header).await?;
        pair::trim(
            &self.pairs[&active],
            header.prev_data_end,
            header.prev_hint_end,
        )
        .await
    }

    /// Write the entries of a batch, durable, then its hint records and key
    /// area, durable: bitcask's `bitcask_fileops:write/4`, which appends the
    /// entry to the data file and its hint to the hint file, with the hints
    /// written only once the entries are synced.
    ///
    /// `issued` is set once a byte may be on the disk. When the disk is full
    /// in the middle of the batch, what was written of it is cut off again,
    /// and `issued` is false.
    async fn write_batch(&mut self, writes: &[Write<K>], issued: &mut bool) -> std::io::Result<()> {
        let number = self.last_batch + 1;
        let count = u16::try_from(writes.len()).expect("bounded by MAX_BATCH_RECORDS");
        let seq_stamp = self.meta.seq_stamp();
        let active = *self.pairs.keys().next_back().expect("an active pair");
        let entries_len: u64 = writes.iter().map(write_footprint).sum();
        let mut entries = block_buf(usize_of(align_up(entries_len, BLOCK_U64)));
        let mut idents = Vec::with_capacity(writes.len());
        let mut keys = Vec::with_capacity(writes.len());
        let mut at = 0_usize;
        for (index, write) in writes.iter().enumerate() {
            let (ident, key, payload, carried) = identify(write, index, count, number);
            let entry_crc = self.encode_entry(
                &ident,
                (&key, payload),
                carried,
                seq_stamp,
                &mut entries.as_mut_slice()[at..],
            )?;
            idents.push((ident, self.data_end + u64_of(at), entry_crc));
            keys.push(key);
            at += usize_of(ident.footprint());
        }
        let slots_end = self.hint_end + slot_blocks(count) * BLOCK_U64;
        let hint_len = slots_end - self.hint_end + key_area_len(idents.iter().map(|(i, ..)| i));
        let mut hints = block_buf(usize_of(hint_len));
        let mut located = Vec::with_capacity(writes.len());
        let mut key_at = slots_end;
        for (index, ((ident, offset, entry_crc), key)) in idents.iter().zip(&keys).enumerate() {
            Hint::new(*ident, *offset, *entry_crc, key).encode(
                self.tag,
                &mut hints.as_mut_slice()[index * RECORD_SIZE..][..RECORD_SIZE],
            );
            let long_at = ident.long_key().then_some(key_at);
            if let Some(start) = long_at {
                let from = usize_of(start - self.hint_end);
                hints.as_mut_slice()[from..from + key.len()].copy_from_slice(key);
                key_at += u64_of(key.len());
            }
            located.push(Located {
                file: active,
                ident: *ident,
                offset: *offset,
                entry_crc: *entry_crc,
                hint_at: self.hint_end + u64_of(index) * RECORD_U64,
                key_at: long_at,
                damaged: false,
            });
        }
        let data_end = self.data_end + align_up(entries_len, BLOCK_U64);
        let hint_end = self.hint_end + hint_len;
        *issued = true;
        let written = self
            .write_files(
                active,
                (writes, &located),
                (entries, hints),
                (slots_end, hint_end, data_end),
            )
            .await;
        if let Err(error) = written {
            if is_full(&error) {
                self.cut_back(active).await?;
                *issued = false;
            }
            return Err(error);
        }
        self.data_end = data_end;
        self.hint_end = hint_end;
        self.last_batch = number;
        let places = located.iter().map(|at| (at.ident, at.hint_at, at.offset));
        let pair = self.pairs.get_mut(&active).expect("the active pair");
        pair.stretches.note(places, self.config.stretch);
        for (at, key) in located.into_iter().zip(&keys) {
            self.keydir
                .apply(at, key, &self.floor)
                .map_err(|_| std::io::Error::other("the journal wrote a key it cannot read"))?;
        }
        Ok(())
    }

    /// The two durable writes of a batch at the ends of pair `active`, once
    /// its files are grown for them: the entries, then the hints, up to
    /// `(slots_end, hint_end, data_end)`.
    async fn write_files(
        &mut self,
        active: u64,
        (writes, located): (&[Write<K>], &[Located]),
        (entries, hints): (AlignedBuf, AlignedBuf),
        (slots_end, hint_end, data_end): (u64, u64, u64),
    ) -> std::io::Result<()> {
        if self.header_owed {
            self.write_headers(active, |intact| !intact).await?;
            self.header_owed = false;
        }
        self.grow(active, (self.data_end, data_end), (self.hint_end, hint_end))
            .await?;
        // After the grow: its zeros cover the same bytes and would land the
        // declarations on themselves.
        self.declare_batch(active, (writes, located), (slots_end, hint_end, data_end));
        let pair = &self.pairs[&active];
        write_blocks_durable(&pair.data, self.data_end / BLOCK_U64, entries).await?;
        // The entries are durable and no hint names them yet: a power loss
        // here keeps the batch only if every entry reads back whole.
        moonpool_buggify::hint!("journal: entries durable, hints not written", HINT_PROB).await;
        write_blocks_durable(&pair.hint, self.hint_end / BLOCK_U64, hints).await?;
        Ok(())
    }

    /// Cut the files of pair `active` at the end of its last batch, durably:
    /// the batch the disk had no room for is then absent, whatever part of
    /// it was written, and no later open finds any of it. A cut needs no
    /// space, so an error here is never an [`is_full`] one.
    async fn cut_back(&mut self, active: u64) -> std::io::Result<()> {
        let pair = &self.pairs[&active];
        pair::trim(pair, self.data_end, self.hint_end).await?;
        self.data_grown = self.data_end;
        self.hint_grown = self.hint_end;
        Ok(())
    }

    /// Whether the journal says its units of writes ([`crate::records`]).
    fn declares_units(&self) -> bool {
        (self.config.shard.is_some() || self.config.declares_unnamed())
            && moonpool_buggify::record::is_active()
    }

    /// The paths of the data file and the hint file of pair `file`.
    fn paths(&self, file: u64) -> (String, String) {
        (
            format!("{}/{}", self.dir, data_name(file)),
            format!("{}/{}", self.dir, hint_name(file)),
        )
    }

    /// Declare the unit of a batch again as its hint region `hints` is
    /// written back, beside entries that read whole: not when one of them is
    /// damaged. A crash may have torn
    /// the padding of these entries, which no read checks: without this, a
    /// simulator takes the entries for torn, and a tear of the hints for a
    /// second fault.
    fn declare_hints_again(&self, file: u64, writes: &[Resolved], hints: Range<u64>) {
        let (Some(first), Some(last)) = (writes.first(), writes.last()) else {
            return;
        };
        if !self.declares_units() || writes.iter().any(|write| write.damaged) {
            return;
        }
        let end = align_up(last.offset + last.ident.footprint(), BLOCK_U64);
        let (data, hint) = self.paths(file);
        moonpool_buggify::record::unit(|| {
            [
                Location::kept(&data, first.offset..end),
                Location::new(&hint, hints),
            ]
        });
    }

    /// Declare a batch as one unit of writes in the two files of its pair,
    /// and the puts of it as records of the journal's shard, when it
    /// names one ([`crate::records`]): each put's hint record, its key in
    /// the key area (a long key) and its entry, with the paddings up to
    /// `(slots_end, hint_end, data_end)` it owns. A journal that names no
    /// shard but claims copies ([`JournalConfig::claims`],
    /// [`JournalConfig::families`]) declares each put's entry alone, as a
    /// record with no shard ([`records::declare_entries`]).
    fn declare_batch(
        &self,
        file: u64,
        (writes, located): (&[Write<K>], &[Located]),
        (slots_end, hint_end, data_end): (u64, u64, u64),
    ) {
        if !self.declares_units() {
            return;
        }
        let (data, hint) = self.paths(file);
        moonpool_buggify::record::unit(|| {
            [
                (&data, self.data_end..data_end),
                (&hint, self.hint_end..hint_end),
            ]
        });
        let puts: Vec<records::Put> = writes
            .iter()
            .zip(located)
            .filter_map(|(write, at)| match write {
                Write::Put { key, stands, .. } => Some(records::Put {
                    id: key.record_id(),
                    stands: stands.clone(),
                    hint_at: at.hint_at,
                    key_area: at
                        .key_at
                        .map(|start| start..start + u64::from(at.ident.key_len)),
                    entry: at.offset..at.offset + at.ident.footprint(),
                }),
                Write::Clear { .. } => None,
            })
            .collect();
        let Some(shard) = &self.config.shard else {
            records::declare_entries(&data, &puts, false);
            return;
        };
        let is_put = |at: &Located| at.ident.kind == Kind::Put;
        let last = located.last().is_some_and(is_put);
        let last_long = located
            .iter()
            .rfind(|at| at.key_at.is_some())
            .is_some_and(is_put);
        records::declare_puts(
            shard,
            (&hint, &data),
            &puts,
            (slots_end, hint_end, Some(data_end)),
            (last, last_long),
        );
    }

    /// Grow the active pair's files with zeros, written durable, so that
    /// each holds the `(from, to)` range the batch writes in it: by
    /// steps of the file's size so far, from an eighth of
    /// [`JournalConfig::grow_step`] up to all of it,
    /// from where each file ends, and no further than `max_file_size` unless the batch needs it.
    /// A file that holds them already is left alone, and a write of more
    /// than a quarter of `grow_step` appends instead, as does one whose step
    /// of zeros does not fit on the disk; hints then get zeros for their own
    /// blocks alone. The roll trims the zeros no batch reached
    /// ([`pair::trim`]).
    ///
    /// The files hold more than their headers from here on, so the
    /// [`reserve`] is written first.
    ///
    /// Bitcask appends: each write moves the file's size, and a sync of it
    /// writes the inode and the block allocation too (a file system journal
    /// commit on ext4 and xfs). Here a batch lands in zeros the file already
    /// holds, so its durable write syncs its own blocks alone. The zeros
    /// past the last batch are read as nothing at open: no hint record or
    /// entry header decodes from them.
    async fn grow(
        &mut self,
        active: u64,
        data: (u64, u64),
        hint: (u64, u64),
    ) -> std::io::Result<()> {
        let step = self.config.grow_step;
        // A pair rolls once its data passes `max_file_size`: a step past it
        // would hold zeros no batch ever reaches.
        let cap = align_up(self.config.max_file_size, BLOCK_U64);
        if !self.reserved && (data.1 > self.data_grown || hint.1 > self.hint_grown) {
            reserve::fill(&self.provider, &self.dir).await?;
            self.reserved = true;
        }
        let pair = &self.pairs[&active];
        let units = self.declares_units().then(|| self.paths(active));
        let (next, hint_len) = ((data.0, hint.0), self.hint_grown);
        let mut grown = false;
        for (file, end, (from, to), hints) in [
            (&pair.data, &mut self.data_grown, data, false),
            (&pair.hint, &mut self.hint_grown, hint, true),
        ] {
            if to <= *end {
                continue;
            }
            // The step doubles from an eighth of `grow_step` up to
            // `grow_step`: a file that stays small (the hints of large
            // batches, a pair that rolls early) is never grown by a whole
            // step it does not use.
            let step = step.min((*end).max(align_up(step / 8, BLOCK_U64)));
            let target = (*end + align_up(to - *end, step)).min(cap);
            // A large write appends: zeros under it would cost as much again
            // as the sync of the file's size they save. So does one at the
            // cap, where zeros would end where the batch ends.
            let large = to - from > self.config.grow_step / 4;
            if !large && target > to {
                let zeros = block_buf(usize_of(target - *end));
                if let Some(paths) = &units {
                    records::declare_growth(paths, next, hint_len, *end..target, hints);
                }
                match write_blocks_durable(file, *end / BLOCK_U64, zeros).await {
                    Ok(_) => {
                        *end = target;
                        grown = true;
                        continue;
                    }
                    Err(error) if is_full(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            if hints {
                // Hints never append. A crash after the entries leaves the
                // next open to write these hints, and the disk may be full
                // by then: they get their blocks before any entry lands.
                let zeros = block_buf(usize_of(to - *end));
                if let Some(paths) = &units {
                    records::declare_growth(paths, next, hint_len, *end..to, hints);
                }
                write_blocks_durable(file, *end / BLOCK_U64, zeros).await?;
                grown = true;
            }
            *end = to;
        }
        if grown {
            // The files hold zeros past the last batch and the batch is not
            // written yet.
            moonpool_buggify::hint!("journal: files grown, batch not written", HINT_PROB).await;
        }
        Ok(())
    }

    /// Encode one entry, header, key then payload, at the start of `buf`,
    /// and return its header CRC. The payload CRC is taken from the bytes
    /// in `buf`, the ones the disk gets. A merge copy carries the CRC its
    /// original entry had (`carried`): the copy is refused when the bytes
    /// differ from it, so a bit that flipped in memory between the merge's
    /// read and this write never gets a fresh, valid checksum. The carried
    /// value is the one written, so a flip after this check is found by the
    /// next read of the entry.
    fn encode_entry(
        &self,
        ident: &Ident,
        (key, payload): (&[u8], &[u8]),
        carried: Option<u32>,
        seq_stamp: u32,
        buf: &mut [u8],
    ) -> std::io::Result<u32> {
        buf[ENTRY_HEADER..ENTRY_HEADER + key.len()].copy_from_slice(key);
        let body = &mut buf[ENTRY_HEADER + key.len()..ENTRY_HEADER + key.len() + payload.len()];
        body.copy_from_slice(payload);
        let written = crc(body);
        let payload_crc = match carried {
            Some(carried) if carried != written => {
                let key = K::from_bytes(key).expect("the journal's own key");
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    CopyChanged { key },
                ));
            }
            Some(carried) => carried,
            None => written,
        };
        Ok(EntryHeader::encode(
            ident,
            payload_crc,
            seq_stamp,
            self.tag,
            &mut buf[..ENTRY_HEADER],
        ))
    }
}

/// A merge copy whose bytes no longer match the CRC of its original entry:
/// they changed in memory after the merge read and checked them. Carried
/// out of the commit inside an [`std::io::Error`], then turned into
/// [`CommitError::CopyChanged`].
#[derive(Debug)]
pub(super) struct CopyChanged<K> {
    pub(super) key: K,
}

impl<K: Key> CopyChanged<K> {
    /// The key of the copy, when `error` carries a `CopyChanged`.
    fn key_in(error: &std::io::Error) -> Option<K> {
        error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<Self>())
            .map(|changed| changed.key.clone())
    }
}

impl<K: std::fmt::Debug> std::fmt::Display for CopyChanged<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the merge copy of key {:?} changed in memory", self.key)
    }
}

impl<K: std::fmt::Debug> std::error::Error for CopyChanged<K> {}

/// The bytes a checked write's entry takes in the data file: its header,
/// key and payload, before the padding to a block.
fn write_footprint<K: Key>(write: &Write<K>) -> u64 {
    let key_len = |key: &K| u16::try_from(key.byte_len()).unwrap_or(u16::MAX);
    match write {
        Write::Put { key, payload, .. } => u32::try_from(payload.len())
            .map_or(u64::MAX / 4, |len| entry_footprint(key_len(key), len)),
        Write::Clear { start, end, .. } => {
            let len = |bound: &Bound<K>| match bound {
                Bound::Included(key) | Bound::Excluded(key) => key_len(key),
                Bound::Unbounded => 0,
            };
            entry_footprint(len(start).saturating_add(len(end)), 0)
        }
    }
}

fn state_of(at: &Located) -> State {
    if at.damaged {
        State::Corrupt {
            id: at.ident.id,
            stamp: at.ident.stamp,
        }
    } else {
        State::Live
    }
}

const _: () = assert!(BLOCK.is_multiple_of(RECORD_SIZE));

#[cfg(test)]
mod tests {
    use super::ancestors_of;

    #[test]
    fn ancestors_name_every_parent() {
        assert_eq!(ancestors_of("wal"), vec!["."]);
        assert_eq!(ancestors_of("a/b/c"), vec![".", "a", "a/b"]);
        assert_eq!(ancestors_of("/a/b"), vec!["/", "/a"]);
    }
}

//! [`Journal`]: create, open, commit, read.
//!
//! Bitcask's `bitcask.erl` in one owner: `open/2` and `init_keydir/4` (each
//! open starts a fresh write file), `do_put/5` and `wrap_write_file/1` (a
//! roll at the size limit), `get/3`. Here a put is a batch, and the keydir
//! is sorted by position.

use std::collections::BTreeMap;
use std::ops::RangeBounds;

use moonpool_core::{BlockFile, DirectIo, LayoutRegion, LocalStorageFile, LocalStorageProvider};

use crate::batch::{Batch, Write};
use crate::format::{
    BLOCK, BLOCK_U64, ENTRY_HEADER, ENTRY_HEADER_U64, EntryHeader, FileHeader, Hint, Id, Ident,
    Kind, MAX_BATCH_RECORDS, MAX_OFFSET, META_COPY_B_AT, META_MAX, Meta, RECORD_SIZE, RECORD_U64,
    RECORDS_PER_BLOCK, align_up, crc, entry_footprint, journal_tag, u64_of, usize_of,
};
use crate::io::{block_buf, read_bytes, read_from_device, write_blocks_durable};
use crate::meta::{META_NAME, META_TMP, MetaFile, remove_leftover};
use crate::pair::{
    self, DATA_COPY, HINT_COPY, HINT_PROB, Pair, data_name, hint_name, open_file, parse_name,
};
use crate::recover::{Context, Fence, FileScan, Resolved, scan};
use crate::runs::{Run, Want, plan, read_run};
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

/// How a journal writes its files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalConfig {
    /// The size at which the active data file rolls to a new pair:
    /// bitcask's `max_file_size`. A batch never splits across pairs, so a
    /// data file may pass it by one batch. Default: 64 MiB.
    pub max_file_size: u64,
    /// Direct-I/O policy for the data and hint files.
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
            grow_step: 16 << 10,
            ..Self::default()
        }
    }
}

impl Default for JournalConfig {
    fn default() -> Self {
        Self {
            max_file_size: 64 << 20,
            direct_io: DirectIo::Disabled,
            grow_step: 256 << 10,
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
    Ok(())
}

/// What a position holds, as the journal knows it without reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Nothing: never written, cleared, or below the floor.
    Empty,
    /// An entry, believed intact (read it to check).
    Live {
        /// Its identity.
        id: Id,
        /// Its payload length.
        len: u32,
    },
    /// The entry's bytes are damaged and its hint record or its entry
    /// header proves it was written: corruption. Fetch it again from a peer.
    Corrupt {
        /// Its identity.
        id: Id,
    },
}

/// An entry read back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Its position.
    pub position: u64,
    /// Its identity.
    pub id: Id,
    /// The caller's bytes.
    pub payload: Vec<u8>,
}

/// What opening found and did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recovery {
    /// Live positions whose entry is damaged while its identity survived:
    /// in the last batch (whose entries opening reads), or found when a
    /// damaged hint record sent opening to the entry. The rest of the log
    /// is checked when read.
    pub corrupt: Vec<(u64, Id)>,
    /// The last batch was torn by a crash in the middle of its commit, and
    /// dropped whole.
    pub torn: bool,
    /// Hint records rebuilt from their intact entries.
    pub rebuilt: u32,
    /// The last batch's hint records were rebuilt and written back.
    pub hints_rewritten: bool,
    /// A metainfo copy was rewritten from its twin.
    pub meta_repaired: bool,
    /// File pairs deleted: below the metainfo's first pair, or left
    /// empty by a crashed creation.
    pub files_removed: u32,
    /// File header copies found damaged (the twin served).
    pub headers_damaged: u32,
    /// The last batch in the log.
    pub last_batch: u64,
}

/// Where a position's hint record and entry live: for aiming storage faults
/// at one structure in a simulation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The hint record ([`Layout::RECORD`]), with no stripe: damaged
    /// together with the entry header, it refuses the open.
    pub record: LayoutRegion,
    /// The entry, header and payload ([`Layout::ENTRY`]).
    pub entry: LayoutRegion,
}

impl Layout {
    /// The kind of a hint record's region.
    pub const RECORD: &'static str = "hint record";
    /// The kind of an entry's region.
    pub const ENTRY: &'static str = "entry";
    /// The kind of a metainfo copy's region (node-unique: no stripe).
    pub const META: &'static str = "metainfo";
    /// The kind of a file header copy's region (no stripe).
    pub const HEADER: &'static str = "file header";
    /// The kind of what the open reads besides the live positions: the
    /// hint record and entry header of a record no position names any more
    /// (an overwritten put, a clear, a put below the floor), and the active
    /// hint file past its last record. No stripe: the open refuses a record
    /// damaged in both copies, and an unreadable hint past the tail.
    pub const DEAD: &'static str = "dead record";
}

/// Where one write lives.
#[derive(Clone, Copy, Debug)]
struct Located {
    file: u64,
    ident: Ident,
    offset: u64,
    entry_crc: u32,
    hint_at: u64,
    damaged: bool,
}

impl Located {
    /// The entry this write expects in its data file.
    fn want(&self) -> Want {
        Want {
            offset: self.offset,
            ident: self.ident,
            entry_crc: self.entry_crc,
        }
    }
}

impl From<(u64, Resolved)> for Located {
    fn from((file, write): (u64, Resolved)) -> Self {
        Self {
            file,
            ident: write.ident,
            offset: write.offset,
            entry_crc: write.entry_crc,
            hint_at: write.hint_at,
            damaged: write.damaged,
        }
    }
}

/// The keydir: what each position holds, and how many positions point into
/// each pair. Bitcask's in-memory hash map (`bitcask_nifs` keydir), sorted.
#[derive(Default)]
struct Keydir {
    slots: BTreeMap<u64, Located>,
    refs: BTreeMap<u64, usize>,
    /// Per pair, the records still on disk that no position names any more
    /// (an overwritten put, a clear, a put below the floor), as the offsets
    /// of their hint record and entry header: the open reads them, and
    /// refuses one whose hint and entry header are both damaged. Kept only
    /// for a journal that publishes its layout (`track_dead`): nothing else
    /// reads them, and they grow with every overwrite until a merge.
    dead: BTreeMap<u64, Vec<(u64, u64)>>,
    track_dead: bool,
}

impl Keydir {
    /// The positions whose entry is known damaged.
    fn damaged(&self) -> Vec<(u64, Id)> {
        self.slots
            .iter()
            .filter(|(_, at)| at.damaged)
            .map(|(p, at)| (*p, at.ident.id))
            .collect()
    }

    fn insert(&mut self, position: u64, at: Located) {
        *self.refs.entry(at.file).or_default() += 1;
        if let Some(old) = self.slots.insert(position, at) {
            self.unref(old.file);
            self.bury(old);
        }
    }

    /// `at` stays on disk, named by no position.
    fn bury(&mut self, at: Located) {
        if self.track_dead {
            self.dead
                .entry(at.file)
                .or_default()
                .push((at.hint_at, at.offset));
        }
    }

    /// Pair `file` is deleted: its dead records go with it.
    fn forget(&mut self, file: u64) {
        self.dead.remove(&file);
    }

    fn unref(&mut self, file: u64) {
        if let Some(count) = self.refs.get_mut(&file) {
            *count -= 1;
            if *count == 0 {
                self.refs.remove(&file);
            }
        }
    }

    fn remove_range(&mut self, range: impl RangeBounds<u64>) {
        let gone: Vec<u64> = self.slots.range(range).map(|(p, _)| *p).collect();
        for position in gone {
            if let Some(old) = self.slots.remove(&position) {
                self.unref(old.file);
                self.bury(old);
            }
        }
    }

    /// Apply one write.
    fn apply(&mut self, at: Located) {
        match at.ident.kind {
            Kind::Put => self.insert(at.ident.position, at),
            Kind::Clear => {
                self.remove_range(at.ident.position..=at.ident.clear_last());
                self.bury(at);
            }
        }
    }
}

/// A CLSTORE journal over any [`LocalStorageProvider`]: see the crate docs.
///
/// One codebase for every backend. Over a `Send` provider (Tokio, the
/// simulator) the journal and the futures of its methods are `Send`, so it
/// runs inside `tokio::spawn`; over a thread-per-core provider (compio) they
/// are not, and it runs on that runtime's thread.
pub struct Journal<P: LocalStorageProvider> {
    provider: P,
    dir: String,
    id: JournalId,
    tag: u32,
    config: JournalConfig,
    meta_file: MetaFile<P::File>,
    meta: Meta,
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
    last_batch: u64,
    keydir: Keydir,
    /// A commit failed, or was dropped while it wrote: memory may not match
    /// the disk.
    poisoned: bool,
    /// The shard this journal's regions are published in
    /// ([`Journal::publish_layout`]); `None` publishes nothing.
    layout: Option<LayoutShard>,
    /// The regions of the last batch written that memory has not taken in
    /// yet: published with the rest until a commit succeeds.
    unsettled: Vec<LayoutRegion>,
    /// Where the next [`Journal::scrub`] goes on; `None` starts a pass.
    scrub_at: Option<scrub::Cursor>,
    /// Where the next [`Journal::merge`] goes on in the oldest pair's hint
    /// file; `None` starts at the oldest pair's first record.
    merge_at: Option<merge::Cursor>,
}

impl<P: LocalStorageProvider> std::fmt::Debug for Journal<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Journal")
            .field("dir", &self.dir)
            .field("pairs", &self.pairs.keys().collect::<Vec<_>>())
            .field("last_batch", &self.last_batch)
            .field("floor", &self.meta.floor)
            .field("positions", &self.keydir.slots.len())
            .field("poisoned", &self.poisoned)
            .finish_non_exhaustive()
    }
}

/// Every directory whose entries name a component of `dir`, from the root
/// down: `.`, `a`, `a/b` for `a/b/c`; `/`, `/a` for `/a/b`. A name created
/// by `create_dir_all` is lost in a crash unless its parent is synced.
/// Scan every pair in order, each fenced by the header of the next, into a
/// keydir; the scan of the last pair comes back with its number.
async fn scan_pairs<F: LocalStorageFile>(
    pairs: &BTreeMap<u64, Pair<F>>,
    headers: &[FileHeader],
    context: &Context,
    track_dead: bool,
    recovery: &mut Recovery,
) -> Result<(Keydir, Option<(u64, FileScan)>), OpenError> {
    let mut keydir = Keydir {
        track_dead,
        ..Keydir::default()
    };
    let mut last = None;
    for (at, (number, pair)) in pairs.iter().enumerate() {
        let fence = headers.get(at + 1).map(|next| Fence {
            last_batch: next.prev_last_batch,
            data_end: next.prev_data_end,
            hint_end: next.prev_hint_end,
        });
        let found = scan(
            &pair.data,
            &pair.hint,
            headers[at].prev_last_batch + 1,
            fence,
            context,
        )
        .await?;
        recovery.rebuilt += found.rebuilt;
        recovery.torn |= found.torn;
        for batch in &found.batches {
            for write in batch {
                keydir.apply(Located::from((*number, *write)));
            }
        }
        last = Some((*number, found));
    }
    Ok((keydir, last))
}

/// Hint blocks to write back: the pair, the offset in its hint file, the
/// bytes.
type Rewrite = (u64, (u64, Vec<u8>));

/// The hint record and the entry header of a record no position names:
/// what the open reads of it. No stripe: a double fault there refuses the
/// open, which costs the whole copy.
fn dead_regions(hint: &str, data: &str, hint_at: u64, offset: u64) -> [LayoutRegion; 2] {
    [
        LayoutRegion {
            path: hint.to_string(),
            bytes: hint_at..hint_at + RECORD_U64,
            kind: Layout::DEAD,
            stripe: None,
            shard: None,
        },
        LayoutRegion {
            path: data.to_string(),
            bytes: offset..offset + ENTRY_HEADER_U64,
            kind: Layout::DEAD,
            stripe: None,
            shard: None,
        },
    ]
}

/// After the scan: the last batch, the header of the new pair that fences
/// the last one, and the tail batch's rebuilt hints to write back.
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
            found.rewrite.map(|rewrite| (number, rewrite)),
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

/// Delete pair `number`'s files, whichever exist.
async fn delete_pair<P: LocalStorageProvider>(
    provider: &P,
    dir: &str,
    number: u64,
) -> std::io::Result<()> {
    for name in [data_name(number), hint_name(number)] {
        let path = format!("{dir}/{name}");
        if provider.exists(&path).await? {
            provider.delete(&path).await?;
        }
    }
    Ok(())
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
        let block = read_bytes(file, 0, BLOCK).await?;
        if let Some(header) = FileHeader::decode(&block, copy) {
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

/// The shard a journal publishes its regions in
/// ([`Journal::publish_layout`], [`Journal::create_published`],
/// [`Journal::open_published`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutShard {
    /// Each position's entry is a stripe: the replicas of the shard hold
    /// the same record at the same position, and a simulator counts damage
    /// to an entry against its position. Hint records, headers and the
    /// metainfo have no stripe: the open refuses a record whose hint and
    /// entry header are both damaged, so they count against the whole copy.
    Striped(String),
    /// No region has a stripe: the copy stands or falls whole. For a store
    /// whose replicas write different records at the same position (a
    /// registry each replica fills in its own order), so a position names
    /// no record shared between replicas. A simulator then counts damage
    /// anywhere in the journal against the whole copy.
    Whole(String),
}

impl LayoutShard {
    /// Publish `regions` of the store in `dir` in this shard.
    fn publish<P: LocalStorageProvider>(
        &self,
        provider: &P,
        dir: &str,
        regions: impl FnOnce() -> Vec<LayoutRegion>,
    ) {
        let (shard, whole) = match self {
            Self::Striped(shard) => (shard, false),
            Self::Whole(shard) => (shard, true),
        };
        provider.publish_store_layout(dir, || {
            regions()
                .into_iter()
                .map(|region| {
                    let region = region.sharded(Some(shard.clone()));
                    if whole {
                        LayoutRegion {
                            stripe: None,
                            ..region
                        }
                    } else {
                        region
                    }
                })
                .collect()
        });
    }
}

/// The two metainfo copies of the meta file `name` in `dir`.
fn meta_regions(dir: &str, name: &str) -> [LayoutRegion; 2] {
    [0, META_COPY_B_AT].map(|at| LayoutRegion {
        path: format!("{dir}/{name}"),
        bytes: at..at + BLOCK_U64,
        kind: Layout::META,
        stripe: None,
        shard: None,
    })
}

impl<P: LocalStorageProvider> Journal<P> {
    /// Create a journal in `dir`, holding the metainfo `meta` and nothing
    /// else, durable on return.
    ///
    /// # Errors
    /// [`OpenError::AlreadyExists`] if `dir` holds a meta file or a file
    /// pair; any I/O error.
    pub async fn create(
        provider: P,
        dir: &str,
        id: JournalId,
        config: JournalConfig,
        meta: &[u8],
    ) -> Result<Self, OpenError> {
        Self::create_in(provider, dir, id, config, (meta, None)).await
    }

    /// [`Journal::create`], with the journal's regions published in
    /// `layout` before its first write: the meta file (under its temporary
    /// name and its own) and the first pair. A structure whose copies a
    /// simulator does not know yet may lose both to damage; a
    /// [`Journal::publish_layout`] after [`Journal::create`] comes too late
    /// for them.
    ///
    /// # Errors
    /// As [`Journal::create`].
    pub async fn create_published(
        provider: P,
        dir: &str,
        id: JournalId,
        config: JournalConfig,
        meta: &[u8],
        layout: LayoutShard,
    ) -> Result<Self, OpenError> {
        Self::create_in(provider, dir, id, config, (meta, Some(layout))).await
    }

    async fn create_in(
        provider: P,
        dir: &str,
        id: JournalId,
        config: JournalConfig,
        (meta, layout): (&[u8], Option<LayoutShard>),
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
            floor: 0,
            high_water: 0,
            first_file: 1,
            bytes: meta.to_vec(),
        };
        // The meta file is written under a temporary name and renamed:
        // both names are published before its first write.
        if let Some(layout) = &layout {
            layout.publish(&provider, dir, || {
                meta_regions(dir, META_TMP)
                    .into_iter()
                    .chain(meta_regions(dir, META_NAME))
                    .collect()
            });
        }
        let meta_file = MetaFile::create(&provider, dir, &first).await?;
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
            pairs: BTreeMap::new(),
            data_end: BLOCK_U64,
            hint_end: BLOCK_U64,
            data_grown: BLOCK_U64,
            hint_grown: BLOCK_U64,
            last_batch: 0,
            keydir: Keydir::default(),
            poisoned: false,
            layout,
            unsettled: Vec::new(),
            scrub_at: None,
            merge_at: None,
        };
        journal.start_pair(&header).await?;
        Ok(journal)
    }

    /// Open the journal in `dir` and recover it. `Ok(None)`: there is no
    /// journal here (no meta file, no file pair).
    ///
    /// Opening reads the hint files of every pair, and the entries of the
    /// last batch, judges what it reads ([`Recovery`]), then starts a new
    /// pair, as bitcask starts a fresh write file at each open: the new
    /// pair's header fences the tail of the one before, so no later open
    /// judges that tail again.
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
    ) -> Result<Option<(Self, Recovery)>, OpenError> {
        Self::open_in(provider, dir, id, config, None).await
    }

    /// [`Journal::open`], with the journal's regions published in `layout`
    /// before opening writes: the hints it rewrites and the new pair that
    /// fences the tail. A pair whose header copies a simulator does not
    /// know yet may lose both to damage; a [`Journal::publish_layout`] after
    /// [`Journal::open`] comes too late for the pair the open started.
    ///
    /// Before it has scanned the journal, an open cannot name its regions:
    /// what it reads first (and a metainfo copy it repairs) stays covered by
    /// the layout the previous instance published, which a simulator keeps
    /// across a crash. So open a store in a shard with this function every
    /// time, and create it with [`Journal::create_published`].
    ///
    /// # Errors
    /// As [`Journal::open`].
    pub async fn open_published(
        provider: P,
        dir: &str,
        id: JournalId,
        config: JournalConfig,
        layout: LayoutShard,
    ) -> Result<Option<(Self, Recovery)>, OpenError> {
        Self::open_in(provider, dir, id, config, Some(layout)).await
    }

    async fn open_in(
        provider: P,
        dir: &str,
        id: JournalId,
        config: JournalConfig,
        layout: Option<LayoutShard>,
    ) -> Result<Option<(Self, Recovery)>, OpenError> {
        check_config(&config)?;
        if provider.exists(dir).await? {
            sync_names(&provider, dir).await?;
        }
        let listed = list_pairs(&provider, dir).await?;
        let Some((meta_file, meta, meta_repaired)) = MetaFile::open(&provider, dir, id).await?
        else {
            if listed.is_empty() {
                return Ok(None);
            }
            return Err(OpenError::MetaLost);
        };
        remove_leftover(&provider, dir).await?;
        let tag = journal_tag(id);
        let mut recovery = Recovery {
            meta_repaired,
            ..Recovery::default()
        };

        // Pairs below the metainfo's first held nothing live when it was
        // written: what a deletion left.
        let mut listed = listed;
        let alive = listed.split_off(&meta.first_file);
        for &number in listed.keys() {
            delete_pair(&provider, dir, number).await?;
            recovery.files_removed += 1;
        }
        let listed = alive;

        let (pairs, headers) = Self::open_pairs(
            &provider,
            dir,
            id,
            &listed,
            (&config, meta.first_file),
            &mut recovery,
        )
        .await?;

        let context = Context {
            tag,
            high_water: meta.high_water,
            stamp: meta.stamp(),
        };
        let (mut keydir, last) =
            scan_pairs(&pairs, &headers, &context, layout.is_some(), &mut recovery).await?;

        // Until the new pair fences it, the last pair's hint file past its
        // last record (grown zeros, the hints of a torn batch) is read by
        // the next open: it stays the active pair's tail.
        let (hint_end, hint_grown) = match &last {
            Some((number, found)) => (
                found.hint_end,
                pairs[number].hint.size_in_blocks().await? * BLOCK_U64,
            ),
            None => (BLOCK_U64, BLOCK_U64),
        };
        let (last_batch, fence_header, rewrite) = next_pair(id, meta.first_file, last);
        if last_batch < meta.high_water {
            return Err(OpenError::LostBatch {
                batch: last_batch + 1,
            });
        }
        keydir.remove_range(..meta.floor);
        recovery.corrupt = keydir.damaged();
        recovery.last_batch = last_batch;

        let mut journal = Self {
            provider,
            dir: dir.to_string(),
            id,
            tag,
            config,
            meta_file,
            meta,
            pairs,
            data_end: BLOCK_U64,
            hint_end,
            data_grown: BLOCK_U64,
            hint_grown,
            last_batch,
            keydir,
            poisoned: false,
            layout,
            unsettled: Vec::new(),
            scrub_at: None,
            merge_at: None,
        };
        // Published before the writes of the open, the new pair included.
        journal.publish_regions(journal.header_regions(fence_header.number));

        // The last batch kept with rebuilt hints: write them back before
        // the fence makes the batch part of a sealed pair.
        if let Some((number, (at, bytes))) = rewrite {
            let mut buf = block_buf(bytes.len());
            buf.as_mut_slice().copy_from_slice(&bytes);
            write_blocks_durable(&journal.pairs[&number].hint, at / BLOCK_U64, buf).await?;
            recovery.hints_rewritten = true;
        }

        journal.start_pair(&fence_header).await?;
        if let Some(sealed) = journal.pairs.get(&fence_header.prev) {
            pair::trim(
                sealed,
                fence_header.prev_data_end,
                fence_header.prev_hint_end,
            )
            .await?;
        }
        Ok(Some((journal, recovery)))
    }

    /// Create the pair `header` names and make it the active one, its
    /// header regions published before its first write.
    async fn start_pair(&mut self, header: &FileHeader) -> std::io::Result<()> {
        self.publish_regions(self.header_regions(header.number));
        let created = pair::create(&self.provider, &self.dir, header, self.config.direct_io).await;
        // On failure the half-made pair leaves the layout again: the next
        // open deletes it (a crashed creation), and no pair of this journal
        // has that number.
        let result = created.map(|pair| {
            self.pairs.insert(header.number, pair);
            self.data_end = BLOCK_U64;
            self.hint_end = BLOCK_U64;
            self.data_grown = BLOCK_U64;
            self.hint_grown = BLOCK_U64;
        });
        self.publish_regions(Vec::new());
        result
    }

    /// The two header regions of pair `number`: block 0 of its data file
    /// and of its hint file.
    fn header_regions(&self, number: u64) -> Vec<LayoutRegion> {
        [data_name(number), hint_name(number)]
            .into_iter()
            .map(|name| LayoutRegion {
                path: format!("{}/{name}", self.dir),
                bytes: 0..BLOCK_U64,
                kind: Layout::HEADER,
                stripe: None,
                shard: None,
            })
            .collect()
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
        recovery: &mut Recovery,
    ) -> Result<(BTreeMap<u64, Pair<P::File>>, Vec<FileHeader>), OpenError> {
        let newest = listed.keys().next_back().copied();
        let mut pairs = BTreeMap::new();
        let mut headers = Vec::new();
        for (&number, &(has_data, has_hint)) in listed {
            let is_newest = Some(number) == newest;
            if !(has_data && has_hint) {
                if is_newest && Self::only_headers(provider, dir, number).await? {
                    delete_pair(provider, dir, number).await?;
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
                && data.size_in_blocks().await? <= 1
                && hint.size_in_blocks().await? <= 1;
            if torn_creation {
                drop((data, hint));
                delete_pair(provider, dir, number).await?;
                provider.sync_dir(dir).await?;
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
            pairs.insert(number, Pair { data, hint, header });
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

    /// The metainfo of a closed journal, read only: no sync, no repair,
    /// nothing created. `Ok(None)` where there is no meta file.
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

    /// The caller's metainfo.
    #[must_use]
    pub fn meta(&self) -> &[u8] {
        &self.meta.bytes
    }

    /// Positions below this are gone.
    #[must_use]
    pub fn floor(&self) -> u64 {
        self.meta.floor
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

    /// What `position` holds, without reading it.
    #[must_use]
    pub fn state(&self, position: u64) -> State {
        self.keydir
            .slots
            .get(&position)
            .map_or(State::Empty, state_of)
    }

    /// Every position that holds something, in order.
    pub fn positions(&self) -> impl Iterator<Item = (u64, State)> + '_ {
        self.keydir
            .slots
            .iter()
            .map(|(&position, at)| (position, state_of(at)))
    }

    /// Where `position`'s hint record and entry live, for aiming faults.
    #[must_use]
    pub fn layout(&self, position: u64) -> Option<Layout> {
        let at = self.keydir.slots.get(&position)?;
        Some(self.layout_of(position, at))
    }

    fn layout_of(&self, position: u64, at: &Located) -> Layout {
        Layout {
            record: LayoutRegion {
                path: format!("{}/{}", self.dir, hint_name(at.file)),
                bytes: at.hint_at..at.hint_at + RECORD_U64,
                kind: Layout::RECORD,
                // No stripe: the open refuses a record whose hint and entry
                // header are both damaged, which costs the whole copy, not
                // one position. With the hint counted against the whole
                // copy, a simulator never lets that pair of faults land
                // where the copy cannot be lost, in either order.
                stripe: None,
                shard: None,
            },
            entry: LayoutRegion {
                path: format!("{}/{}", self.dir, data_name(at.file)),
                bytes: at.offset..at.offset + ENTRY_HEADER_U64 + u64::from(at.ident.len),
                kind: Layout::ENTRY,
                stripe: Some(position),
                shard: None,
            },
        }
    }

    /// Every structure on disk as a [`LayoutRegion`]: the metainfo copies,
    /// the header copies of each pair, the hint record and entry of each
    /// position, and what the open reads of everything else
    /// ([`Layout::DEAD`]): the hint record and entry header of each record
    /// no position names any more, and the active hint file past its last
    /// record.
    #[must_use]
    pub fn regions(&self) -> Vec<LayoutRegion> {
        let mut regions = meta_regions(&self.dir, META_NAME).to_vec();
        for number in self.pairs.keys() {
            regions.extend(self.header_regions(*number));
        }
        for (position, at) in &self.keydir.slots {
            let layout = self.layout_of(*position, at);
            regions.push(layout.record);
            regions.push(layout.entry);
        }
        for (file, dead) in &self.keydir.dead {
            let hint = format!("{}/{}", self.dir, hint_name(*file));
            let data = format!("{}/{}", self.dir, data_name(*file));
            for &(hint_at, offset) in dead {
                regions.extend(dead_regions(&hint, &data, hint_at, offset));
            }
        }
        // Past the active pair's last hint record, up to the zeros grown
        // ahead: the open reads them while no next pair fences this one,
        // and refuses an unreadable sector there.
        if let Some(active) = self.pairs.keys().next_back()
            && self.hint_grown > self.hint_end
        {
            regions.push(LayoutRegion {
                path: format!("{}/{}", self.dir, hint_name(*active)),
                bytes: self.hint_end..self.hint_grown,
                kind: Layout::DEAD,
                stripe: None,
                shard: None,
            });
        }
        regions
    }

    /// Publish [`Journal::regions`] to the provider in `layout`
    /// ([`LocalStorageProvider::publish_store_layout`]), now and after every
    /// commit, the regions of each batch before its writes start, and the
    /// header regions of each new pair before it is created: a simulator
    /// then keeps damage and crashes from costing a copy the shard cannot
    /// afford to lose. `None` stops publishing. Every provider but a
    /// simulator ignores it.
    ///
    /// A journal opened with [`Journal::open`] has written the pair the open
    /// started before this call: use [`Journal::open_published`] (and
    /// [`Journal::create_published`]) for a store in a shard.
    pub fn publish_layout(&mut self, layout: Option<LayoutShard>) {
        self.layout = layout;
        self.publish_regions(Vec::new());
    }

    /// Publish the regions with those of a batch about to be written.
    ///
    /// They stay published until the commit lands in memory: a commit that
    /// fails may still leave the batch durable for the next open to judge.
    fn publish_in_flight(&mut self, located: &[Located]) {
        if self.layout.is_none() {
            return;
        }
        self.unsettled = located
            .iter()
            .flat_map(|at| match at.ident.kind {
                Kind::Put => {
                    let layout = self.layout_of(at.ident.position, at);
                    [layout.record, layout.entry]
                }
                Kind::Clear => dead_regions(
                    &format!("{}/{}", self.dir, hint_name(at.file)),
                    &format!("{}/{}", self.dir, data_name(at.file)),
                    at.hint_at,
                    at.offset,
                ),
            })
            .collect();
        self.publish_regions(Vec::new());
    }

    /// Publish [`Journal::regions`], the batch not settled in memory, and
    /// `in_flight`, in the layout shard.
    fn publish_regions(&self, in_flight: Vec<LayoutRegion>) {
        if let Some(layout) = &self.layout {
            layout.publish(&self.provider, &self.dir, || {
                self.regions()
                    .into_iter()
                    .chain(self.unsettled.iter().cloned())
                    .chain(in_flight)
                    .collect()
            });
        }
    }

    /// Read the entry at `position` and check it against its identity.
    ///
    /// # Errors
    /// [`ReadError::Empty`] when nothing is live there;
    /// [`ReadError::Damaged`] when the bytes are damaged (a medium error
    /// counts); [`ReadError::Io`] when the provider fails otherwise.
    pub async fn read(&self, position: u64) -> Result<Entry, ReadError> {
        let at = self
            .keydir
            .slots
            .get(&position)
            .ok_or(ReadError::Empty { position })?;
        let damaged = ReadError::Damaged {
            position,
            id: at.ident.id,
        };
        if at.damaged {
            return Err(damaged);
        }
        let pair = self
            .pairs
            .get(&at.file)
            .ok_or(ReadError::Empty { position })?;
        let want = at.want();
        let len = usize_of(u64::from(at.ident.len));
        let bytes = match read_bytes(&pair.data, at.offset, ENTRY_HEADER + len).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Err(damaged),
            Err(error) => return Err(error.into()),
        };
        let run = Run::new(at.offset, bytes);
        let (_, payload) = run.checked(&want, self.tag).ok_or(damaged)?;
        Ok(Entry {
            position,
            id: at.ident.id,
            payload: payload.to_vec(),
        })
    }

    /// Read every position in `range`, in order: what each
    /// [`read`](Self::read) answers.
    ///
    /// The entries are read pair by pair in file order, in runs
    /// (`runs`): entries that sit close together cost one
    /// read, not one each.
    ///
    /// An empty or reversed range (its start above its end) reads
    /// nothing.
    ///
    /// # Errors
    /// An I/O error that is not the medium's.
    pub async fn replay(
        &self,
        range: impl RangeBounds<u64>,
    ) -> Result<Vec<(u64, Result<Entry, ReadError>)>, std::io::Error> {
        if holds_nothing(&range) {
            return Ok(Vec::new());
        }
        let located: Vec<(u64, Located)> = self
            .keydir
            .slots
            .range(range)
            .map(|(p, at)| (*p, *at))
            .collect();
        // A position whose pair is gone reads as empty, as for `read`.
        let mut answers: Vec<Result<Entry, ReadError>> = located
            .iter()
            .map(|(position, _)| {
                Err(ReadError::Empty {
                    position: *position,
                })
            })
            .collect();
        // The live entries of each pair, as indexes into `located`.
        let mut by_pair: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
        for (index, (position, at)) in located.iter().enumerate() {
            if at.damaged {
                answers[index] = Err(ReadError::Damaged {
                    position: *position,
                    id: at.ident.id,
                });
            } else if self.pairs.contains_key(&at.file) {
                by_pair.entry(at.file).or_default().push(index);
            }
        }
        for (number, mut indexes) in by_pair {
            let data = &self.pairs[&number].data;
            indexes.sort_unstable_by_key(|index| located[*index].1.offset);
            let wants: Vec<Want> = indexes.iter().map(|i| located[*i].1.want()).collect();
            let data_len = data.size_in_blocks().await? * BLOCK_U64;
            for run_range in plan(&wants) {
                let run = read_run(data, data_len, &wants[run_range.clone()]).await?;
                for (index, want) in indexes[run_range.clone()].iter().zip(&wants[run_range]) {
                    let (position, at) = &located[*index];
                    answers[*index] = match run.checked(want, self.tag) {
                        Some((_, payload)) => Ok(Entry {
                            position: *position,
                            id: at.ident.id,
                            payload: payload.to_vec(),
                        }),
                        None => Err(ReadError::Damaged {
                            position: *position,
                            id: at.ident.id,
                        }),
                    };
                }
            }
        }
        Ok(located
            .iter()
            .zip(answers)
            .map(|((position, _), answer)| (*position, answer))
            .collect())
    }

    /// Make `batch` durable: whole, or absent after a crash.
    ///
    /// The entries go to the active data file on a fresh block, durable;
    /// then their hint records to the hint file on a fresh block, durable;
    /// then, when the batch changes the metainfo or the floor, the two
    /// metainfo copies one after the other. A hint record is written only
    /// once every entry of its batch is durable, so an intact hint proves
    /// its entry was written.
    ///
    /// # Errors
    /// [`CommitError::BelowFloor`], [`CommitError::MetaTooLarge`] and
    /// [`CommitError::BatchTooLarge`] before anything is written;
    /// [`CommitError::Io`] (the journal is then poisoned: reopen);
    /// [`CommitError::Poisoned`] after an earlier failure.
    pub async fn commit(&mut self, batch: Batch) -> Result<(), CommitError> {
        if self.poisoned {
            return Err(CommitError::Poisoned);
        }
        let floor = batch
            .floor
            .map_or(self.meta.floor, |f| f.max(self.meta.floor));
        if let Some(meta) = &batch.meta
            && meta.len() > META_MAX
        {
            return Err(CommitError::MetaTooLarge { len: meta.len() });
        }
        for write in &batch.writes {
            if let Write::Put { position, .. } = write
                && *position < floor
            {
                return Err(CommitError::BelowFloor {
                    position: *position,
                    floor,
                });
            }
        }
        if batch.writes.len() > MAX_BATCH_RECORDS {
            return Err(CommitError::BatchTooLarge);
        }
        let entry_bytes: u64 = batch
            .writes
            .iter()
            .map(|write| match write {
                Write::Put { payload, .. } => {
                    u32::try_from(payload.len()).map_or(u64::MAX / 4, entry_footprint)
                }
                Write::Clear { .. } => entry_footprint(0),
            })
            .fold(0_u64, u64::saturating_add);
        if entry_bytes > MAX_OFFSET / 2 {
            return Err(CommitError::BatchTooLarge);
        }
        self.commit_unchecked(batch, floor, entry_bytes, false)
            .await
    }

    /// Write a checked batch. `release`: write the metainfo when the
    /// oldest pair no longer holds a live position, even if the batch
    /// changes neither the floor nor the metainfo, so that pair is deleted
    /// (a merge).
    async fn commit_unchecked(
        &mut self,
        batch: Batch,
        floor: u64,
        entry_bytes: u64,
        release: bool,
    ) -> Result<(), CommitError> {
        // Poisoned from the first await until memory follows the disk: a
        // commit dropped in the middle leaves it poisoned.
        self.poisoned = true;
        let mut issued = false;
        let result = self
            .commit_inner(batch, (floor, entry_bytes, release), &mut issued)
            .await;
        if result.is_ok() {
            self.unsettled.clear();
        }
        self.publish_regions(Vec::new());
        match result {
            Ok(()) => {
                self.poisoned = false;
                Ok(())
            }
            Err(error) => match CopyChanged::position_in(&error) {
                Some(position) => {
                    // Refused while the batch was encoded, before its first
                    // write (a roll before it may have started a new, empty
                    // pair, which memory records): memory still matches the
                    // disk, and the originals stay live.
                    self.poisoned = false;
                    Err(CommitError::CopyChanged { position })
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
        batch: Batch,
        (floor, entry_bytes, release): (u64, u64, bool),
        issued: &mut bool,
    ) -> std::io::Result<()> {
        let raises_floor = floor > self.meta.floor;
        if !batch.writes.is_empty() {
            if self.data_end > self.config.max_file_size || self.data_end + entry_bytes > MAX_OFFSET
            {
                self.roll().await?;
            }
            *issued = true;
            self.write_batch(&batch.writes).await?;
        }
        let releases = release && self.first_live_pair() > self.first_pair();
        if raises_floor || batch.meta.is_some() || releases {
            if !batch.writes.is_empty() {
                // The batch is durable and the metainfo still names the old
                // one.
                moonpool_buggify::hint!("journal: batch durable, metainfo stale", HINT_PROB).await;
            }
            self.keydir.remove_range(..floor);
            let first_file = self.first_live_pair();
            let next = Meta {
                seq: self.meta.seq + 1,
                journal: self.id,
                floor,
                high_water: self.last_batch,
                first_file,
                bytes: batch.meta.unwrap_or_else(|| self.meta.bytes.clone()),
            };
            *issued = true;
            self.meta_file.update(&next).await?;
            self.meta = next;
            self.delete_below(first_file).await?;
        }
        Ok(())
    }

    /// The oldest pair that must stay: the oldest any position points into,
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
    /// nothing live, so an open deletes what a crash leaves of them.
    async fn delete_below(&mut self, first: u64) -> std::io::Result<()> {
        let dead: Vec<u64> = self.pairs.range(..first).map(|(n, _)| *n).collect();
        for number in &dead {
            self.pairs.remove(number);
            self.keydir.forget(*number);
            delete_pair(&self.provider, &self.dir, *number).await?;
        }
        Ok(())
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

    /// Write the entries of a batch, durable, then its hint records,
    /// durable: bitcask's `bitcask_fileops:write/4`, which appends the entry
    /// to the data file and its hint to the hint file, with the hints
    /// written only once the entries are synced.
    async fn write_batch(&mut self, writes: &[Write]) -> std::io::Result<()> {
        let number = self.last_batch + 1;
        let count = u16::try_from(writes.len()).expect("bounded by MAX_BATCH_RECORDS");
        let stamp = self.meta.stamp();
        let active = *self.pairs.keys().next_back().expect("an active pair");
        let entries_len = entries_len(writes);
        let mut entries = block_buf(usize_of(align_up(entries_len, BLOCK_U64)));
        let hint_blocks = u64_of(writes.len()).div_ceil(RECORDS_PER_BLOCK);
        let mut hints = block_buf(usize_of(hint_blocks * BLOCK_U64));
        let mut located = Vec::with_capacity(writes.len());
        let mut at = 0_usize;
        for (index, write) in writes.iter().enumerate() {
            let index_u16 = u16::try_from(index).expect("bounded");
            let (ident, payload, carried) = match write {
                Write::Put {
                    position,
                    id,
                    payload,
                    carried_crc,
                } => (
                    Ident {
                        kind: Kind::Put,
                        index: index_u16,
                        count,
                        len: u32::try_from(payload.len()).expect("checked"),
                        batch: number,
                        position: *position,
                        id: *id,
                    },
                    payload.as_slice(),
                    *carried_crc,
                ),
                Write::Clear { start, last } => (
                    Ident {
                        kind: Kind::Clear,
                        index: index_u16,
                        count,
                        len: 0,
                        batch: number,
                        position: *start,
                        id: Ident::clear_id(*last),
                    },
                    &[][..],
                    None,
                ),
            };
            let entry_crc = self.encode_entry(
                &ident,
                payload,
                carried,
                stamp,
                &mut entries.as_mut_slice()[at..],
            )?;
            let offset = self.data_end + u64_of(at);
            let hint_at = self.hint_end + u64_of(index) * RECORD_U64;
            Hint {
                ident,
                offset,
                entry_crc,
            }
            .encode(
                self.tag,
                &mut hints.as_mut_slice()[index * RECORD_SIZE..][..RECORD_SIZE],
            );
            located.push(Located {
                file: active,
                ident,
                offset,
                entry_crc,
                hint_at,
                damaged: false,
            });
            at += usize_of(entry_footprint(ident.len));
        }
        self.publish_in_flight(&located);
        self.grow(
            active,
            (
                self.data_end,
                self.data_end + align_up(entries_len, BLOCK_U64),
            ),
            (self.hint_end, self.hint_end + hint_blocks * BLOCK_U64),
        )
        .await?;
        let pair = &self.pairs[&active];
        write_blocks_durable(&pair.data, self.data_end / BLOCK_U64, entries).await?;
        // The entries are durable and no hint names them yet: a power loss
        // here keeps the batch only if every entry reads back whole.
        moonpool_buggify::hint!("journal: entries durable, hints not written", HINT_PROB).await;
        write_blocks_durable(&pair.hint, self.hint_end / BLOCK_U64, hints).await?;
        self.data_end += align_up(entries_len, BLOCK_U64);
        self.hint_end += hint_blocks * BLOCK_U64;
        self.last_batch = number;
        for at in located {
            self.keydir.apply(at);
        }
        Ok(())
    }

    /// Grow the active pair's files with zeros, written durable, so that
    /// each holds the `(from, to)` range the batch writes in it: by
    /// steps of the file's size so far, from an eighth of
    /// [`JournalConfig::grow_step`] up to all of it,
    /// from where each file ends, and no further than `max_file_size` unless the batch needs it.
    /// A file that holds them already is left alone, and a write of more
    /// than a quarter of `grow_step` appends instead. The roll trims the
    /// zeros no batch reached ([`pair::trim`]).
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
        let pair = &self.pairs[&active];
        let mut grown = false;
        for (file, end, (from, to)) in [
            (&pair.data, &mut self.data_grown, data),
            (&pair.hint, &mut self.hint_grown, hint),
        ] {
            if to <= *end {
                continue;
            }
            if to - from > step / 4 {
                // A large write: zeros under it would cost as much again as
                // the sync of the file's size they save. It appends.
                *end = to;
                continue;
            }
            // The step doubles from an eighth of `grow_step` up to
            // `grow_step`: a file that stays small (the hints of large
            // batches, a pair that rolls early) is never grown by a whole
            // step it does not use.
            let step = step.min((*end).max(align_up(step / 8, BLOCK_U64)));
            let target = (*end + align_up(to - *end, step)).min(cap);
            if target <= to {
                // At the cap: zeros would end where the batch ends, an
                // append of their own. The batch appends.
                *end = to;
                continue;
            }
            write_blocks_durable(file, *end / BLOCK_U64, block_buf(usize_of(target - *end)))
                .await?;
            *end = target;
            grown = true;
        }
        if grown {
            // The files hold zeros past the last batch and the batch is not
            // written yet.
            moonpool_buggify::hint!("journal: files grown, batch not written", HINT_PROB).await;
        }
        Ok(())
    }

    /// Encode one entry, header then payload, at the start of `buf`, and
    /// return its header CRC. The payload CRC is taken from the bytes in
    /// `buf`, the ones the disk gets. A merge copy carries the CRC its
    /// original entry had (`carried`): the copy is refused when the bytes
    /// differ from it, so a bit that flipped in memory between the merge's
    /// read and this write never gets a fresh, valid checksum. The carried
    /// value is the one written, so a flip after this check is found by the
    /// next read of the entry.
    fn encode_entry(
        &self,
        ident: &Ident,
        payload: &[u8],
        carried: Option<u32>,
        stamp: u32,
        buf: &mut [u8],
    ) -> std::io::Result<u32> {
        let body = &mut buf[ENTRY_HEADER..ENTRY_HEADER + payload.len()];
        body.copy_from_slice(payload);
        let written = crc(body);
        let payload_crc = match carried {
            Some(carried) if carried != written => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    CopyChanged {
                        position: ident.position,
                    },
                ));
            }
            Some(carried) => carried,
            None => written,
        };
        Ok(EntryHeader::encode(
            ident,
            payload_crc,
            stamp,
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
pub(super) struct CopyChanged {
    pub(super) position: u64,
}

impl CopyChanged {
    /// The position of the copy, when `error` carries a `CopyChanged`.
    fn position_in(error: &std::io::Error) -> Option<u64> {
        error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<Self>())
            .map(|changed| changed.position)
    }
}

impl std::fmt::Display for CopyChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the merge copy of position {} changed in memory",
            self.position
        )
    }
}

impl std::error::Error for CopyChanged {}

/// The bytes a checked batch's entries take in the data file, before the
/// padding to a block.
fn entries_len(writes: &[Write]) -> u64 {
    writes
        .iter()
        .map(|write| match write {
            Write::Put { payload, .. } => {
                entry_footprint(u32::try_from(payload.len()).expect("checked"))
            }
            Write::Clear { .. } => entry_footprint(0),
        })
        .sum()
}

fn state_of(at: &Located) -> State {
    if at.damaged {
        State::Corrupt { id: at.ident.id }
    } else {
        State::Live {
            id: at.ident.id,
            len: at.ident.len,
        }
    }
}

const _: () = assert!(BLOCK.is_multiple_of(RECORD_SIZE));

/// Whether `range` is one that `BTreeMap::range` panics on: its start is
/// above its end, or both bounds sit on one position and one of them
/// excludes it. Such a range holds no position. (A range such as
/// `(Excluded(5), Excluded(6))` holds none either, and `BTreeMap::range`
/// takes it.)
fn holds_nothing(range: &impl RangeBounds<u64>) -> bool {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    match (range.start_bound(), range.end_bound()) {
        (Unbounded, _) | (_, Unbounded) => false,
        (Included(start), Included(end)) => start > end,
        (Included(start) | Excluded(start), Excluded(end)) | (Excluded(start), Included(end)) => {
            start >= end
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ancestors_of;

    #[test]
    fn ancestors_name_every_parent() {
        assert_eq!(ancestors_of("wal"), vec!["."]);
        assert_eq!(ancestors_of("a/b/c"), vec![".", "a", "a/b"]);
        assert_eq!(ancestors_of("/a/b"), vec!["/", "/a"]);
    }

    #[test]
    fn an_empty_or_reversed_range_holds_nothing() {
        use std::ops::Bound::{Excluded, Included, Unbounded};
        assert!(super::holds_nothing(&(5..5)));
        assert!(super::holds_nothing(&(Included(6), Excluded(5))));
        assert!(super::holds_nothing(&(Included(6), Included(5))));
        assert!(super::holds_nothing(&(Excluded(5), Excluded(5))));
        assert!(super::holds_nothing(&(Excluded(5), Included(5))));
        assert!(!super::holds_nothing(&(5..6)));
        assert!(!super::holds_nothing(&(5..=5)));
        assert!(!super::holds_nothing(&(Excluded(5), Unbounded)));
        assert!(!super::holds_nothing(&(..)));
    }
}

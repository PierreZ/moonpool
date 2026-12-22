//! The bytes on disk: the file header, the entry, the hint record, the key
//! area and the metainfo. Every structure carries a CRC32C; the CRC of an
//! entry header and of a hint record is seeded with a tag of the journal's
//! identity, so bytes another journal wrote never pass for ours.
//!
//! ```text
//! file header (block 0 of N.data and of N.hint):
//!   0 u32 magic "MPJF"   4 u16 version   6 u8 copy (0 data, 1 hint)
//!   8 u128 journal      24 u64 number   32 u64 prev
//!  40 u64 prev_last_batch  48 u64 prev_data_end  56 u64 prev_hint_end
//!  4092 u32 crc
//!
//! identity (the first 60 bytes of an entry header and of a hint record):
//!   0 u8 kind   1 u8 bounds   2 u16 index   4 u16 count   6 u16 key_len
//!   8 u32 len  12 u64 batch  20 u64 stamp  28 [u8; 24] id  52 u16 split
//!  54 u16 0    56 u32 key crc
//!
//! entry (N.data, 8-byte aligned): a 72-byte header, the key, the payload
//!  60 u32 payload crc   64 u32 seq_stamp   68 u32 header crc
//!
//! hint record (N.hint, 128 bytes, 32 to a block):
//!  60 u32 offset / 8   64 u32 entry crc (the entry's header crc)
//!  68 [u8; 56] the key, when it is 56 bytes or shorter   124 u32 crc
//!
//! key area (N.hint, after the hint records of a batch, on a fresh block):
//!   the keys longer than 56 bytes, one after the other in write order
//! ```
//!
//! A key is bytes ([`Key`](crate::Key)): a put's key, or a tombstone's start
//! and end keys one after the other (`split` says where the end starts,
//! `bounds` whether each end is excluded or unbounded). The `stamp` is the
//! caller's `u64`: a timestamp, a logical clock, a versionstamp. The
//! journal never reads it. The `seq_stamp` is the journal's own: the low
//! 32 bits of the metainfo `seq` the entry was written under.

use std::ops::Bound;

use crate::JournalId;
use crate::key::MAX_KEY;

/// The journal's block: every batch starts on a fresh one, in both files.
pub const BLOCK: usize = 4096;
pub(crate) const BLOCK_U64: u64 = BLOCK as u64;

/// The size of an entry's identity: a ballot, a term, a checksum of the
/// caller's choosing.
pub const ID_SIZE: usize = 24;

/// An entry's identity, chosen by the caller.
pub type Id = [u8; ID_SIZE];

/// The size of a hint record: the persist record of CLSTORE.
pub const RECORD_SIZE: usize = 128;
pub(crate) const RECORD_U64: u64 = RECORD_SIZE as u64;

/// Hint records in one block.
pub(crate) const RECORDS_PER_BLOCK: u64 = BLOCK_U64 / RECORD_U64;

/// The longest key a hint record holds in place; a longer one goes to the
/// batch's key area.
pub const INLINE_KEY: usize = 56;

/// The size of an entry header.
pub(crate) const ENTRY_HEADER: usize = 72;
pub(crate) const ENTRY_HEADER_U64: u64 = ENTRY_HEADER as u64;

/// The most writes one batch carries.
pub const MAX_BATCH_RECORDS: usize = u16::MAX as usize;

/// The most bytes of caller metainfo.
pub const META_MAX: usize = META_FLOOR_AT - META_BYTES_AT;

/// The bytes of one metainfo copy: two blocks, to hold the caller's bytes
/// and a floor of the longest key.
pub(crate) const META_COPY: usize = 2 * BLOCK;
const META_BYTES_AT: usize = 88;
const META_FLOOR_AT: usize = 4092;
const META_CRC_AT: usize = META_COPY - 4;
const HEADER_CRC_AT: usize = BLOCK - 4;

/// Copy B of the metainfo: far from copy A, so one fault on a run of
/// blocks reaches one copy at most.
pub(crate) const META_COPY_B_AT: u64 = 16 * BLOCK_U64;
/// The bytes between the two copies: filler, no data.
pub(crate) const META_BETWEEN: usize = 14 * BLOCK;
const _: () = assert!(META_COPY_B_AT == (META_COPY + META_BETWEEN) as u64);
/// The meta file's size in blocks.
pub(crate) const META_FILE_BLOCKS: u64 = 18;

/// The largest offset an entry can start at: offsets are stored in units
/// of 8 bytes in a `u32`.
pub(crate) const MAX_OFFSET: u64 = (u32::MAX as u64) * 8;

const FILE_MAGIC: u32 = u32::from_le_bytes(*b"MPJF");
const META_MAGIC: u32 = u32::from_le_bytes(*b"MPJM");

/// The on-disk format. Version 7 is the bitcask layout: file pairs instead
/// of segments; version 8 made a tombstone's range inclusive; version 9
/// keys entries by bytes and stamps each with the caller's `u64`. Nothing of
/// an older version is read.
pub(crate) const VERSION: u16 = 9;

const _: () = assert!(META_MAX >= 4000);
const _: () = assert!(RECORDS_PER_BLOCK == 32);
const _: () = assert!(META_CRC_AT - META_FLOOR_AT >= MAX_KEY);
const _: () = assert!(2 * MAX_KEY <= u16::MAX as usize);

/// A tombstone's start is excluded.
const START_EXCLUDED: u8 = 1;
/// A tombstone has no start: it reaches the first key.
const START_UNBOUNDED: u8 = 2;
/// A tombstone's end is excluded.
const END_EXCLUDED: u8 = 4;
/// A tombstone has no end: it reaches past the last key.
const END_UNBOUNDED: u8 = 8;

pub(crate) fn crc(bytes: &[u8]) -> u32 {
    crc32c::crc32c(bytes)
}

fn put_u16(buf: &mut [u8], at: usize, value: u16) {
    buf[at..at + 2].copy_from_slice(&value.to_le_bytes());
}
fn put_u32(buf: &mut [u8], at: usize, value: u32) {
    buf[at..at + 4].copy_from_slice(&value.to_le_bytes());
}
fn put_u64(buf: &mut [u8], at: usize, value: u64) {
    buf[at..at + 8].copy_from_slice(&value.to_le_bytes());
}
fn put_u128(buf: &mut [u8], at: usize, value: u128) {
    buf[at..at + 16].copy_from_slice(&value.to_le_bytes());
}
fn get_u16(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(buf[at..at + 2].try_into().expect("two bytes"))
}
pub(crate) fn get_u32(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(buf[at..at + 4].try_into().expect("four bytes"))
}
fn get_u64(buf: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(buf[at..at + 8].try_into().expect("eight bytes"))
}
fn get_u128(buf: &[u8], at: usize) -> u128 {
    u128::from_le_bytes(buf[at..at + 16].try_into().expect("sixteen bytes"))
}

pub(crate) fn align_up(value: u64, to: u64) -> u64 {
    value.div_ceil(to) * to
}

pub(crate) fn u64_of(len: usize) -> u64 {
    u64::try_from(len).expect("usize fits u64")
}

pub(crate) fn usize_of(len: u64) -> usize {
    usize::try_from(len).expect("a journal length fits usize")
}

/// A 32-bit tag of the journal's identity: the seed of every entry and
/// hint CRC.
pub(crate) fn journal_tag(journal: JournalId) -> u32 {
    crc(&journal.0.to_le_bytes())
}

/// An intact block of another version: the magic and the CRC hold, the
/// version is not ours.
fn intact_other_version(block: &[u8], magic: u32, crc_at: usize) -> Option<u16> {
    if block.len() < crc_at + 4
        || get_u32(block, 0) != magic
        || get_u32(block, crc_at) != crc(&block[..crc_at])
    {
        return None;
    }
    let version = get_u16(block, 4);
    (version != VERSION).then_some(version)
}

/// The header of a file of a pair, in block 0 of both files. It names the
/// file and fences the file before it: that file ends at
/// `prev_last_batch`, `prev_data_end` and `prev_hint_end`, and nothing past
/// those ends is ever read again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileHeader {
    pub journal: JournalId,
    /// The pair's number: `N` of `N.data` and `N.hint`.
    pub number: u64,
    /// The pair before it (0: none).
    pub prev: u64,
    /// The last batch of the pair before it: this pair's first batch is the
    /// next one.
    pub prev_last_batch: u64,
    /// Where the data of the pair before it ends.
    pub prev_data_end: u64,
    /// Where the hints of the pair before it end.
    pub prev_hint_end: u64,
}

impl FileHeader {
    pub fn encode(&self, copy: u8, block: &mut [u8]) {
        block[..BLOCK].fill(0);
        put_u32(block, 0, FILE_MAGIC);
        put_u16(block, 4, VERSION);
        block[6] = copy;
        put_u128(block, 8, self.journal.0);
        put_u64(block, 24, self.number);
        put_u64(block, 32, self.prev);
        put_u64(block, 40, self.prev_last_batch);
        put_u64(block, 48, self.prev_data_end);
        put_u64(block, 56, self.prev_hint_end);
        put_u32(block, HEADER_CRC_AT, crc(&block[..HEADER_CRC_AT]));
    }

    /// The header in `block`, if it checks out and is the copy it claims to
    /// be.
    pub fn decode(block: &[u8], copy: u8) -> Option<Self> {
        if block.len() < BLOCK
            || get_u32(block, 0) != FILE_MAGIC
            || get_u16(block, 4) != VERSION
            || block[6] != copy
            || get_u32(block, HEADER_CRC_AT) != crc(&block[..HEADER_CRC_AT])
        {
            return None;
        }
        Some(Self {
            journal: JournalId(get_u128(block, 8)),
            number: get_u64(block, 24),
            prev: get_u64(block, 32),
            prev_last_batch: get_u64(block, 40),
            prev_data_end: get_u64(block, 48),
            prev_hint_end: get_u64(block, 56),
        })
    }

    /// The version of an intact header of another version.
    pub fn other_version(block: &[u8]) -> Option<u16> {
        if block.len() < BLOCK {
            return None;
        }
        intact_other_version(block, FILE_MAGIC, HEADER_CRC_AT)
    }
}

/// What a write is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// An entry under a key.
    Put = 1,
    /// A tombstone for a range of keys: its start and end keys are its key
    /// bytes, one after the other.
    Clear = 2,
}

impl Kind {
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Put),
            2 => Some(Self::Clear),
            _ => None,
        }
    }
}

/// The bounds of a tombstone, as bytes: borrowed from its key bytes.
pub(crate) type ByteRange<'a> = (Bound<&'a [u8]>, Bound<&'a [u8]>);

/// The `bounds` byte and the key bytes of a tombstone for `range`: the
/// start key, then the end key; `split` is the start key's length.
pub(crate) fn encode_range(range: &(Bound<Vec<u8>>, Bound<Vec<u8>>)) -> (u8, Vec<u8>, u16) {
    let mut bounds = 0;
    let mut bytes = Vec::new();
    match &range.0 {
        Bound::Included(start) => bytes.extend_from_slice(start),
        Bound::Excluded(start) => {
            bounds |= START_EXCLUDED;
            bytes.extend_from_slice(start);
        }
        Bound::Unbounded => bounds |= START_UNBOUNDED,
    }
    let split = u16::try_from(bytes.len()).expect("a key fits MAX_KEY");
    match &range.1 {
        Bound::Included(end) => bytes.extend_from_slice(end),
        Bound::Excluded(end) => {
            bounds |= END_EXCLUDED;
            bytes.extend_from_slice(end);
        }
        Bound::Unbounded => bounds |= END_UNBOUNDED,
    }
    (bounds, bytes, split)
}

/// The identity of one write of a batch: what its entry header and its hint
/// record both carry. The key bytes are not here: they follow the entry
/// header, and sit in the hint record or the batch's key area, each copy
/// checked against `key_crc`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ident {
    pub kind: Kind,
    /// A tombstone's bounds: excluded or unbounded ends. 0 for a put.
    pub bounds: u8,
    /// The write's index in its batch.
    pub index: u16,
    /// The number of writes in the batch.
    pub count: u16,
    /// The key bytes: a put's key, or a tombstone's start and end keys.
    pub key_len: u16,
    /// Where a tombstone's end key starts in its key bytes; `key_len` for a
    /// put.
    pub split: u16,
    /// The payload length.
    pub len: u32,
    pub batch: u64,
    /// The caller's stamp.
    pub stamp: u64,
    pub id: Id,
    /// The CRC of the key bytes.
    pub key_crc: u32,
}

impl Ident {
    /// Whether the key bytes are too long for the hint record: they go to
    /// the batch's key area.
    pub fn long_key(&self) -> bool {
        usize::from(self.key_len) > INLINE_KEY
    }

    /// The bounds of a tombstone whose key bytes are `bytes`.
    pub fn range<'a>(&self, bytes: &'a [u8]) -> ByteRange<'a> {
        let (start, end) = bytes.split_at(usize::from(self.split));
        let start = if self.bounds & START_UNBOUNDED != 0 {
            Bound::Unbounded
        } else if self.bounds & START_EXCLUDED != 0 {
            Bound::Excluded(start)
        } else {
            Bound::Included(start)
        };
        let end = if self.bounds & END_UNBOUNDED != 0 {
            Bound::Unbounded
        } else if self.bounds & END_EXCLUDED != 0 {
            Bound::Excluded(end)
        } else {
            Bound::Included(end)
        };
        (start, end)
    }

    fn encode(&self, buf: &mut [u8]) {
        buf[0] = self.kind as u8;
        buf[1] = self.bounds;
        put_u16(buf, 2, self.index);
        put_u16(buf, 4, self.count);
        put_u16(buf, 6, self.key_len);
        put_u32(buf, 8, self.len);
        put_u64(buf, 12, self.batch);
        put_u64(buf, 20, self.stamp);
        buf[28..52].copy_from_slice(&self.id);
        put_u16(buf, 52, self.split);
        put_u16(buf, 54, 0);
        put_u32(buf, 56, self.key_crc);
    }

    fn decode(buf: &[u8]) -> Option<Self> {
        let kind = Kind::from_byte(buf[0])?;
        let count = get_u16(buf, 4);
        let index = get_u16(buf, 2);
        if get_u16(buf, 54) != 0 || index >= count {
            return None;
        }
        let ident = Self {
            kind,
            bounds: buf[1],
            index,
            count,
            key_len: get_u16(buf, 6),
            split: get_u16(buf, 52),
            len: get_u32(buf, 8),
            batch: get_u64(buf, 12),
            stamp: get_u64(buf, 20),
            id: buf[28..52].try_into().expect("24 bytes"),
            key_crc: get_u32(buf, 56),
        };
        // Anything a commit never writes is damage.
        ident.is_well_formed().then_some(ident)
    }

    fn is_well_formed(&self) -> bool {
        let key_len = usize::from(self.key_len);
        let split = usize::from(self.split);
        match self.kind {
            Kind::Put => self.bounds == 0 && split == key_len && key_len <= MAX_KEY,
            Kind::Clear => {
                let start_unbounded = self.bounds & START_UNBOUNDED != 0;
                let end_unbounded = self.bounds & END_UNBOUNDED != 0;
                self.len == 0
                    && self.bounds & !0xF == 0
                    && split <= key_len.min(MAX_KEY)
                    && key_len - split <= MAX_KEY
                    && (!start_unbounded || (split == 0 && self.bounds & START_EXCLUDED == 0))
                    && (!end_unbounded || (split == key_len && self.bounds & END_EXCLUDED == 0))
            }
        }
    }

    /// The bytes the entry takes in the data file: its header, key and
    /// payload, padded to 8 bytes.
    pub fn footprint(&self) -> u64 {
        entry_footprint(self.key_len, self.len)
    }
}

/// The bytes an entry takes in the data file: its header, its key and its
/// payload, padded to 8 bytes.
pub(crate) fn entry_footprint(key_len: u16, len: u32) -> u64 {
    align_up(ENTRY_HEADER_U64 + u64::from(key_len) + u64::from(len), 8)
}

/// An entry header, decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EntryHeader {
    pub ident: Ident,
    pub payload_crc: u32,
    /// The low 32 bits of the metainfo `seq` durable when it was written.
    pub seq_stamp: u32,
    /// The header's own CRC: the hint record repeats it.
    pub crc: u32,
}

impl EntryHeader {
    /// Encode the header of an entry whose payload has CRC `payload_crc`
    /// into `buf` (72 bytes). Returns the header's own CRC.
    pub fn encode(
        ident: &Ident,
        payload_crc: u32,
        seq_stamp: u32,
        tag: u32,
        buf: &mut [u8],
    ) -> u32 {
        ident.encode(buf);
        put_u32(buf, 60, payload_crc);
        put_u32(buf, 64, seq_stamp);
        let sum = crc32c::crc32c_append(tag, &buf[..68]);
        put_u32(buf, 68, sum);
        sum
    }

    /// The header in `buf`, if its CRC holds.
    pub fn decode(buf: &[u8], tag: u32) -> Option<Self> {
        if buf.len() < ENTRY_HEADER {
            return None;
        }
        let sum = get_u32(buf, 68);
        if sum != crc32c::crc32c_append(tag, &buf[..68]) {
            return None;
        }
        Some(Self {
            ident: Ident::decode(buf)?,
            payload_crc: get_u32(buf, 60),
            seq_stamp: get_u32(buf, 64),
            crc: sum,
        })
    }
}

/// A hint record: the persist record of CLSTORE, the identity of an entry
/// kept in another file than the entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Hint {
    pub ident: Ident,
    /// Where the entry starts in the data file.
    pub offset: u64,
    /// The CRC of the entry's header, which covers the payload's CRC.
    pub entry_crc: u32,
    /// The key bytes, when they are [`INLINE_KEY`] bytes or fewer; zeros
    /// after them.
    pub inline: [u8; INLINE_KEY],
}

/// One 128-byte slot of a hint file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Slot {
    /// All zeros: nothing was written here.
    Zero,
    /// The CRC fails.
    Damaged,
    /// The medium failed to read it: nothing is known of what it holds.
    /// Never decoded; only a read that reported the failure says so.
    Unreadable,
    Valid(Hint),
}

impl Hint {
    /// The hint record of `ident` at `offset`, whose key bytes are `key`.
    pub fn new(ident: Ident, offset: u64, entry_crc: u32, key: &[u8]) -> Self {
        let mut inline = [0; INLINE_KEY];
        if !ident.long_key() {
            inline[..key.len()].copy_from_slice(key);
        }
        Self {
            ident,
            offset,
            entry_crc,
            inline,
        }
    }

    /// The key bytes the record holds in place; `None` when they are in
    /// the key area.
    pub fn inline_key(&self) -> Option<&[u8]> {
        (!self.ident.long_key()).then(|| &self.inline[..usize::from(self.ident.key_len)])
    }

    pub fn encode(&self, tag: u32, buf: &mut [u8]) {
        assert!(
            self.offset.is_multiple_of(8) && self.offset <= MAX_OFFSET,
            "entries start on 8 bytes"
        );
        self.ident.encode(buf);
        put_u32(
            buf,
            60,
            u32::try_from(self.offset / 8).expect("bounded by MAX_OFFSET"),
        );
        put_u32(buf, 64, self.entry_crc);
        buf[68..124].copy_from_slice(&self.inline);
        let sum = crc32c::crc32c_append(tag, &buf[..124]);
        put_u32(buf, 124, sum);
    }

    pub fn decode(buf: &[u8], tag: u32) -> Slot {
        if buf.iter().all(|byte| *byte == 0) {
            return Slot::Zero;
        }
        if get_u32(buf, 124) != crc32c::crc32c_append(tag, &buf[..124]) {
            return Slot::Damaged;
        }
        let Some(ident) = Ident::decode(buf) else {
            return Slot::Damaged;
        };
        let hint = Self {
            ident,
            offset: u64::from(get_u32(buf, 60)) * 8,
            entry_crc: get_u32(buf, 64),
            inline: buf[68..124].try_into().expect("56 bytes"),
        };
        // An inline key matches its CRC and nothing follows it: a commit
        // never writes another.
        let held = usize::from(ident.key_len).min(INLINE_KEY);
        let inline_ok = ident.long_key() || crc(&hint.inline[..held]) == ident.key_crc;
        if !inline_ok || hint.inline[held..].iter().any(|byte| *byte != 0) {
            return Slot::Damaged;
        }
        Slot::Valid(hint)
    }
}

/// The hint blocks of a batch of `count` writes.
pub(crate) fn slot_blocks(count: u16) -> u64 {
    u64::from(count).div_ceil(RECORDS_PER_BLOCK)
}

/// The bytes of a batch's key area: the long keys, padded to a block.
pub(crate) fn key_area_len<'a>(idents: impl IntoIterator<Item = &'a Ident>) -> u64 {
    let bytes: u64 = idents
        .into_iter()
        .filter(|ident| ident.long_key())
        .map(|ident| u64::from(ident.key_len))
        .sum();
    align_up(bytes, BLOCK_U64)
}

/// CLSTORE's metainfo, one copy per two blocks of the meta file.
///
/// ```text
/// 0 u32 magic "MPJM"  4 u16 version  6 u8 copy  8 u128 journal  24 u64 seq
/// 32 u64 high_water  40 u64 first_file  48 u32 len  52 u16 floor_len
/// 88 bytes..  4092 floor..  8188 u32 crc
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Meta {
    /// Bumped by every metainfo write; the higher of two valid copies wins.
    pub seq: u64,
    pub journal: JournalId,
    /// Keys below this are gone: the key's bytes.
    pub floor: Vec<u8>,
    /// The last batch durable when this copy was written: a log that ends
    /// before it lost its tail.
    pub high_water: u64,
    /// The oldest file pair kept: every pair below it held nothing live
    /// when this copy was written, and is deleted.
    pub first_file: u64,
    /// The caller's bytes.
    pub bytes: Vec<u8>,
}

impl Meta {
    pub fn encode(&self, copy: u8, block: &mut [u8]) {
        assert!(self.bytes.len() <= META_MAX, "metainfo fits its copy");
        assert!(self.floor.len() <= MAX_KEY, "a floor is a key");
        block[..META_COPY].fill(0);
        put_u32(block, 0, META_MAGIC);
        put_u16(block, 4, VERSION);
        block[6] = copy;
        put_u128(block, 8, self.journal.0);
        put_u64(block, 24, self.seq);
        put_u64(block, 32, self.high_water);
        put_u64(block, 40, self.first_file);
        put_u32(
            block,
            48,
            u32::try_from(self.bytes.len()).expect("bounded by META_MAX"),
        );
        put_u16(
            block,
            52,
            u16::try_from(self.floor.len()).expect("bounded by MAX_KEY"),
        );
        block[META_BYTES_AT..META_BYTES_AT + self.bytes.len()].copy_from_slice(&self.bytes);
        block[META_FLOOR_AT..META_FLOOR_AT + self.floor.len()].copy_from_slice(&self.floor);
        put_u32(block, META_CRC_AT, crc(&block[..META_CRC_AT]));
    }

    /// The version of an intact copy of another version. A copy of the
    /// version before this one was one block long.
    pub fn other_version(block: &[u8]) -> Option<u16> {
        intact_other_version(block, META_MAGIC, META_CRC_AT)
            .or_else(|| intact_other_version(block, META_MAGIC, BLOCK - 4))
    }

    /// The copy in `block`, if it checks out and is the copy it claims to be.
    pub fn decode(block: &[u8], copy: u8) -> Option<Self> {
        if block.len() < META_COPY
            || get_u32(block, 0) != META_MAGIC
            || get_u16(block, 4) != VERSION
            || block[6] != copy
            || get_u32(block, META_CRC_AT) != crc(&block[..META_CRC_AT])
        {
            return None;
        }
        let len = usize::try_from(get_u32(block, 48)).ok()?;
        let floor_len = usize::from(get_u16(block, 52));
        if len > META_MAX || floor_len > MAX_KEY {
            return None;
        }
        Some(Self {
            journal: JournalId(get_u128(block, 8)),
            seq: get_u64(block, 24),
            high_water: get_u64(block, 32),
            first_file: get_u64(block, 40),
            bytes: block[META_BYTES_AT..META_BYTES_AT + len].to_vec(),
            floor: block[META_FLOOR_AT..META_FLOOR_AT + floor_len].to_vec(),
        })
    }

    /// The low 32 bits of `seq`, as entries are stamped with it.
    pub fn seq_stamp(&self) -> u32 {
        u32::try_from(self.seq & u64::from(u32::MAX)).expect("masked to 32 bits")
    }
}

/// Whether `stamp` is later than the metainfo stamp `seq`: written under a
/// metainfo update the metainfo no longer holds. Stamps wrap, so "later"
/// is a positive distance of less than half the range.
pub(crate) fn stamp_is_later(stamp: u32, seq: u32) -> bool {
    let ahead = stamp.wrapping_sub(seq);
    ahead != 0 && ahead < 1 << 31
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAG: u32 = 0x1234_5678;

    fn ident(key: &[u8]) -> Ident {
        Ident {
            kind: Kind::Put,
            bounds: 0,
            index: 3,
            count: 9,
            key_len: u16::try_from(key.len()).expect("short"),
            split: u16::try_from(key.len()).expect("short"),
            len: 100,
            batch: 42,
            stamp: u64::MAX - 7,
            id: [5; ID_SIZE],
            key_crc: crc(key),
        }
    }

    #[test]
    fn a_hint_round_trips_and_a_flipped_bit_is_damage() {
        let key = 7_u64.to_be_bytes();
        let hint = Hint::new(ident(&key), 8192, 0xDEAD_BEEF, &key);
        let mut buf = [0u8; RECORD_SIZE];
        hint.encode(TAG, &mut buf);
        let Slot::Valid(back) = Hint::decode(&buf, TAG) else {
            panic!("valid");
        };
        assert_eq!(back, hint);
        assert_eq!(back.inline_key(), Some(&key[..]));
        assert_eq!(back.ident.stamp, u64::MAX - 7);
        assert_eq!(
            Hint::decode(&buf, TAG + 1),
            Slot::Damaged,
            "another journal"
        );
        for at in [17, 22, 70, 123] {
            let mut bad = buf;
            bad[at] ^= 1;
            assert_eq!(Hint::decode(&bad, TAG), Slot::Damaged, "byte {at}");
        }
        assert_eq!(Hint::decode(&[0; RECORD_SIZE], TAG), Slot::Zero);
    }

    #[test]
    fn a_key_of_56_bytes_is_inline_and_of_57_is_not() {
        for (len, inline) in [(0, true), (8, true), (56, true), (57, false), (4096, false)] {
            let key = vec![0xA5; len];
            let hint = Hint::new(ident(&key), 4096, 1, &key);
            assert_eq!(hint.ident.long_key(), !inline, "{len}");
            let mut buf = [0u8; RECORD_SIZE];
            hint.encode(TAG, &mut buf);
            let Slot::Valid(back) = Hint::decode(&buf, TAG) else {
                panic!("valid at {len}");
            };
            assert_eq!(back.inline_key(), inline.then_some(&key[..]));
        }
    }

    #[test]
    fn a_tombstone_keeps_its_bounds() {
        let ranges = [
            (
                Bound::Included(b"a".to_vec()),
                Bound::Excluded(b"zz".to_vec()),
            ),
            (Bound::Excluded(Vec::new()), Bound::Unbounded),
            (Bound::Unbounded, Bound::Included(vec![0xFF; 9])),
            (Bound::Unbounded, Bound::Unbounded),
        ];
        for range in ranges {
            let (bounds, bytes, split) = encode_range(&range);
            let ident = Ident {
                kind: Kind::Clear,
                bounds,
                split,
                key_len: u16::try_from(bytes.len()).expect("short"),
                len: 0,
                key_crc: crc(&bytes),
                ..ident(b"")
            };
            let mut buf = [0u8; ENTRY_HEADER];
            EntryHeader::encode(&ident, 0, 1, TAG, &mut buf);
            let back = EntryHeader::decode(&buf, TAG).expect("intact").ident;
            let (start, end) = back.range(&bytes);
            assert_eq!(start, range.0.as_ref().map(Vec::as_slice));
            assert_eq!(end, range.1.as_ref().map(Vec::as_slice));
        }
    }

    #[test]
    fn an_entry_header_round_trips_and_names_its_payload() {
        let mut buf = [0u8; ENTRY_HEADER];
        let sum = EntryHeader::encode(&ident(b"key"), crc(b"payload"), 9, TAG, &mut buf);
        let header = EntryHeader::decode(&buf, TAG).expect("intact");
        assert_eq!(header.ident, ident(b"key"));
        assert_eq!(header.payload_crc, crc(b"payload"));
        assert_eq!((header.seq_stamp, header.crc), (9, sum));
        buf[30] ^= 4;
        assert_eq!(EntryHeader::decode(&buf, TAG), None);
    }

    #[test]
    fn a_file_header_and_a_meta_copy_round_trip_and_name_their_copy() {
        let header = FileHeader {
            journal: JournalId(77),
            number: 5,
            prev: 4,
            prev_last_batch: 10,
            prev_data_end: 3 * BLOCK_U64,
            prev_hint_end: 2 * BLOCK_U64,
        };
        let mut block = vec![0u8; META_COPY];
        header.encode(1, &mut block);
        assert_eq!(FileHeader::decode(&block, 1), Some(header));
        assert_eq!(FileHeader::decode(&block, 0), None, "the other copy");
        let meta = Meta {
            seq: 3,
            journal: JournalId(77),
            floor: vec![0xFF; MAX_KEY],
            high_water: 9,
            first_file: 4,
            bytes: vec![7; META_MAX],
        };
        meta.encode(0, &mut block);
        assert_eq!(Meta::decode(&block, 0), Some(meta));
        block[4] = 6;
        let sum = crc(&block[..META_CRC_AT]);
        put_u32(&mut block, META_CRC_AT, sum);
        assert_eq!(Meta::other_version(&block), Some(6));
    }

    #[test]
    fn stamps_compare_across_the_wrap() {
        assert!(stamp_is_later(5, 4));
        assert!(!stamp_is_later(4, 4));
        assert!(!stamp_is_later(3, 4));
        assert!(stamp_is_later(1, u32::MAX));
    }
}

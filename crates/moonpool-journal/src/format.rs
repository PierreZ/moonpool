//! The bytes on disk: the file header, the entry, the hint record and the
//! metainfo. Every structure carries a CRC32C; the CRC of an entry header
//! and of a hint record is seeded with a tag of the journal's identity, so
//! bytes another journal wrote never pass for ours.
//!
//! ```text
//! file header (block 0 of N.data and of N.hint):
//!   0 u32 magic "MPJF"   4 u16 version   6 u8 copy (0 data, 1 hint)
//!   8 u128 journal      24 u64 number   32 u64 prev
//!  40 u64 prev_last_batch  48 u64 prev_data_end  56 u64 prev_hint_end
//!  4092 u32 crc
//!
//! entry (N.data, 8-byte aligned; header then payload):
//!   0 u8 kind   2 u16 index   4 u16 count   8 u32 len   12 u64 batch
//!  20 u64 position   28 [u8; 24] id   52 u32 payload crc   56 u32 stamp
//!  60 u32 header crc
//!
//! hint record (N.hint, 64 bytes, 64 to a block):
//!   0 u8 kind   2 u16 index   4 u16 count   8 u32 len   12 u64 batch
//!  20 u64 position   28 [u8; 24] id   52 u32 offset / 8
//!  56 u32 entry crc (the entry's header crc)   60 u32 crc
//! ```

use crate::JournalId;

/// The journal's block: every batch starts on a fresh one, in both files.
pub const BLOCK: usize = 4096;
pub(crate) const BLOCK_U64: u64 = BLOCK as u64;

/// The size of an entry's identity: a ballot, a term, a checksum of the
/// caller's choosing.
pub const ID_SIZE: usize = 24;

/// An entry's identity, chosen by the caller.
pub type Id = [u8; ID_SIZE];

/// The size of a hint record: the persist record of CLSTORE.
pub const RECORD_SIZE: usize = 64;
pub(crate) const RECORD_U64: u64 = RECORD_SIZE as u64;

/// Hint records in one block.
pub(crate) const RECORDS_PER_BLOCK: u64 = BLOCK_U64 / RECORD_U64;

/// The size of an entry header.
pub(crate) const ENTRY_HEADER: usize = 64;
pub(crate) const ENTRY_HEADER_U64: u64 = ENTRY_HEADER as u64;

/// The most writes one batch carries.
pub const MAX_BATCH_RECORDS: usize = u16::MAX as usize;

/// The most bytes of caller metainfo.
pub const META_MAX: usize = META_CRC_AT - META_BYTES_AT;

const META_BYTES_AT: usize = 88;
const META_CRC_AT: usize = BLOCK - 4;
const HEADER_CRC_AT: usize = BLOCK - 4;

/// Copy B of the metainfo: far from copy A, so one fault on a run of
/// blocks reaches one copy at most.
pub(crate) const META_COPY_B_AT: u64 = 16 * BLOCK_U64;
/// The meta file's size in blocks.
pub(crate) const META_FILE_BLOCKS: u64 = 17;

/// The largest offset an entry can start at: offsets are stored in units
/// of 8 bytes in a `u32`.
pub(crate) const MAX_OFFSET: u64 = (u32::MAX as u64) * 8;

const FILE_MAGIC: u32 = u32::from_le_bytes(*b"MPJF");
const META_MAGIC: u32 = u32::from_le_bytes(*b"MPJM");

/// The on-disk format. Version 7 is the bitcask layout: file pairs instead
/// of segments; version 8 makes a tombstone's range inclusive, so it reaches
/// `u64::MAX`. Nothing of version 7 or older is read.
pub(crate) const VERSION: u16 = 8;

const _: () = assert!(META_MAX >= 4000);
const _: () = assert!(RECORDS_PER_BLOCK == 64);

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
    if get_u32(block, 0) != magic || get_u32(block, crc_at) != crc(&block[..crc_at]) {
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
    /// An entry at a position.
    Put = 1,
    /// A tombstone for a range of positions: `position..=last`, with `last`
    /// in the first 8 bytes of the id. Inclusive, so a tombstone reaches
    /// `u64::MAX`.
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

/// The identity of one write of a batch: what its entry header and its hint
/// record both carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ident {
    pub kind: Kind,
    /// The write's index in its batch.
    pub index: u16,
    /// The number of writes in the batch.
    pub count: u16,
    /// The payload length.
    pub len: u32,
    pub batch: u64,
    pub position: u64,
    pub id: Id,
}

impl Ident {
    /// The last position of a tombstone's range.
    pub fn clear_last(&self) -> u64 {
        get_u64(&self.id, 0)
    }

    /// The id a tombstone for `start..=last` carries.
    pub fn clear_id(last: u64) -> Id {
        let mut id = [0; ID_SIZE];
        put_u64(&mut id, 0, last);
        id
    }

    fn encode(&self, buf: &mut [u8]) {
        buf[0] = self.kind as u8;
        buf[1] = 0;
        put_u16(buf, 2, self.index);
        put_u16(buf, 4, self.count);
        put_u16(buf, 6, 0);
        put_u32(buf, 8, self.len);
        put_u64(buf, 12, self.batch);
        put_u64(buf, 20, self.position);
        buf[28..52].copy_from_slice(&self.id);
    }

    fn decode(buf: &[u8]) -> Option<Self> {
        let kind = Kind::from_byte(buf[0])?;
        let count = get_u16(buf, 4);
        let index = get_u16(buf, 2);
        if buf[1] != 0 || get_u16(buf, 6) != 0 || index >= count {
            return None;
        }
        let ident = Self {
            kind,
            index,
            count,
            len: get_u32(buf, 8),
            batch: get_u64(buf, 12),
            position: get_u64(buf, 20),
            id: buf[28..52].try_into().expect("24 bytes"),
        };
        // A tombstone carries no payload and a range that holds a position:
        // a commit never writes another, so another is damage.
        if kind == Kind::Clear && (ident.len != 0 || ident.position > ident.clear_last()) {
            return None;
        }
        Some(ident)
    }
}

/// The bytes an entry takes in the data file: its header and payload,
/// padded to 8 bytes.
pub(crate) fn entry_footprint(len: u32) -> u64 {
    align_up(ENTRY_HEADER_U64 + u64::from(len), 8)
}

/// An entry header, decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EntryHeader {
    pub ident: Ident,
    pub payload_crc: u32,
    /// The low 32 bits of the metainfo `seq` durable when it was written.
    pub stamp: u32,
    /// The header's own CRC: the hint record repeats it.
    pub crc: u32,
}

impl EntryHeader {
    /// Encode the header of an entry whose payload has CRC `payload_crc`
    /// into `buf` (64 bytes). Returns the header's own CRC.
    pub fn encode(ident: &Ident, payload_crc: u32, stamp: u32, tag: u32, buf: &mut [u8]) -> u32 {
        ident.encode(buf);
        put_u32(buf, 52, payload_crc);
        put_u32(buf, 56, stamp);
        let sum = crc32c::crc32c_append(tag, &buf[..60]);
        put_u32(buf, 60, sum);
        sum
    }

    /// The header in `buf`, if its CRC holds.
    pub fn decode(buf: &[u8], tag: u32) -> Option<Self> {
        if buf.len() < ENTRY_HEADER {
            return None;
        }
        let sum = get_u32(buf, 60);
        if sum != crc32c::crc32c_append(tag, &buf[..60]) {
            return None;
        }
        Some(Self {
            ident: Ident::decode(buf)?,
            payload_crc: get_u32(buf, 52),
            stamp: get_u32(buf, 56),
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
}

/// One 64-byte slot of a hint file.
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
    pub fn encode(&self, tag: u32, buf: &mut [u8]) {
        assert!(
            self.offset.is_multiple_of(8) && self.offset <= MAX_OFFSET,
            "entries start on 8 bytes"
        );
        self.ident.encode(buf);
        put_u32(
            buf,
            52,
            u32::try_from(self.offset / 8).expect("bounded by MAX_OFFSET"),
        );
        put_u32(buf, 56, self.entry_crc);
        let sum = crc32c::crc32c_append(tag, &buf[..60]);
        put_u32(buf, 60, sum);
    }

    pub fn decode(buf: &[u8], tag: u32) -> Slot {
        if buf.iter().all(|byte| *byte == 0) {
            return Slot::Zero;
        }
        if get_u32(buf, 60) != crc32c::crc32c_append(tag, &buf[..60]) {
            return Slot::Damaged;
        }
        let Some(ident) = Ident::decode(buf) else {
            return Slot::Damaged;
        };
        Slot::Valid(Self {
            ident,
            offset: u64::from(get_u32(buf, 52)) * 8,
            entry_crc: get_u32(buf, 56),
        })
    }
}

/// CLSTORE's metainfo, one copy per block of the meta file.
///
/// ```text
/// 0 u32 magic "MPJM"  4 u16 version  6 u8 copy  8 u128 journal  24 u64 seq
/// 32 u64 floor  40 u64 high_water  48 u64 first_file  56 u32 len
/// 88 bytes..  4092 u32 crc
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Meta {
    /// Bumped by every metainfo write; the higher of two valid copies wins.
    pub seq: u64,
    pub journal: JournalId,
    /// Positions below this are gone.
    pub floor: u64,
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
        assert!(self.bytes.len() <= META_MAX, "metainfo fits one block");
        block[..BLOCK].fill(0);
        put_u32(block, 0, META_MAGIC);
        put_u16(block, 4, VERSION);
        block[6] = copy;
        put_u128(block, 8, self.journal.0);
        put_u64(block, 24, self.seq);
        put_u64(block, 32, self.floor);
        put_u64(block, 40, self.high_water);
        put_u64(block, 48, self.first_file);
        put_u32(
            block,
            56,
            u32::try_from(self.bytes.len()).expect("bounded by META_MAX"),
        );
        block[META_BYTES_AT..META_BYTES_AT + self.bytes.len()].copy_from_slice(&self.bytes);
        put_u32(block, META_CRC_AT, crc(&block[..META_CRC_AT]));
    }

    /// The version of an intact copy of another version.
    pub fn other_version(block: &[u8]) -> Option<u16> {
        intact_other_version(block, META_MAGIC, META_CRC_AT)
    }

    /// The copy in `block`, if it checks out and is the copy it claims to be.
    pub fn decode(block: &[u8], copy: u8) -> Option<Self> {
        if get_u32(block, 0) != META_MAGIC
            || get_u16(block, 4) != VERSION
            || block[6] != copy
            || get_u32(block, META_CRC_AT) != crc(&block[..META_CRC_AT])
        {
            return None;
        }
        let len = usize::try_from(get_u32(block, 56)).ok()?;
        if len > META_MAX {
            return None;
        }
        Some(Self {
            journal: JournalId(get_u128(block, 8)),
            seq: get_u64(block, 24),
            floor: get_u64(block, 32),
            high_water: get_u64(block, 40),
            first_file: get_u64(block, 48),
            bytes: block[META_BYTES_AT..META_BYTES_AT + len].to_vec(),
        })
    }

    /// The low 32 bits of `seq`, as entries are stamped with it.
    pub fn stamp(&self) -> u32 {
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

    fn ident() -> Ident {
        Ident {
            kind: Kind::Put,
            index: 3,
            count: 9,
            len: 100,
            batch: 42,
            position: 7,
            id: [5; ID_SIZE],
        }
    }

    #[test]
    fn a_hint_round_trips_and_a_flipped_bit_is_damage() {
        let hint = Hint {
            ident: ident(),
            offset: 8192,
            entry_crc: 0xDEAD_BEEF,
        };
        let mut buf = [0u8; RECORD_SIZE];
        hint.encode(TAG, &mut buf);
        assert_eq!(Hint::decode(&buf, TAG), Slot::Valid(hint));
        assert_eq!(
            Hint::decode(&buf, TAG + 1),
            Slot::Damaged,
            "another journal"
        );
        buf[17] ^= 1;
        assert_eq!(Hint::decode(&buf, TAG), Slot::Damaged);
        assert_eq!(Hint::decode(&[0; RECORD_SIZE], TAG), Slot::Zero);
    }

    #[test]
    fn an_entry_header_round_trips_and_names_its_payload() {
        let mut buf = [0u8; ENTRY_HEADER];
        let sum = EntryHeader::encode(&ident(), crc(b"payload"), 9, TAG, &mut buf);
        let header = EntryHeader::decode(&buf, TAG).expect("intact");
        assert_eq!(header.ident, ident());
        assert_eq!(header.payload_crc, crc(b"payload"));
        assert_eq!((header.stamp, header.crc), (9, sum));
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
        let mut block = vec![0u8; BLOCK];
        header.encode(1, &mut block);
        assert_eq!(FileHeader::decode(&block, 1), Some(header));
        assert_eq!(FileHeader::decode(&block, 0), None, "the other copy");
        let meta = Meta {
            seq: 3,
            journal: JournalId(77),
            floor: 2,
            high_water: 9,
            first_file: 4,
            bytes: b"vote".to_vec(),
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

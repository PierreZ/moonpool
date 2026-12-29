//! A node of the tree and its bytes.
//!
//! A node is a leaf or an index node. Each entry carries the versions it is
//! live for, `start <= v < end` (decision 2: versions are in the records).
//! Entries are kept sorted by key, then by start.
//!
//! ```text
//! node header:
//!   0 u8 kind (1 leaf, 2 index)   1 u8 level   2 u16 entries   4 u64 birth
//!  12 u16 lo_len  14 lo   then u16 hi_len (NO_HI when unbounded), hi
//! leaf entry:
//!   0 u16 key_len   2 u16 value_len   4 u64 start   12 u64 end   20 key, value
//! index entry:
//!   0 u16 lo_len    2 u16 hi_len   4 u64 start   12 u64 end   20 u64 child
//!  28 lo, hi
//! ```
//!
//! cMVBT keeps a leaf record as a key, a payload and a `VersionInfo` with an
//! insert and a delete version (`src/mv_record_model/version_info.rs`), and
//! an index entry as closed fences, an insert version and a pointer
//! (`src/mv_page_model/internal_page.rs`). We keep both ends of the version
//! range in both kinds, half-open key ranges, and sizes that vary.

use std::cmp::Ordering;

use crate::Version;

/// The end of an entry that is live at the last version: `+∞`.
pub(crate) const LIVE: Version = Version::MAX;

/// A logical page: the tree names its nodes by these, the pager maps them.
pub(crate) type PageId = u64;

/// The fixed part of a leaf entry, before its key and value.
pub(crate) const LEAF_OVERHEAD: usize = 20;
/// The fixed part of an index entry, before its two keys.
pub(crate) const INDEX_OVERHEAD: usize = 28;
/// The fixed part of a node header, before its two keys.
pub(crate) const HEADER_OVERHEAD: usize = 16;
/// `hi_len` of an unbounded upper key.
const NO_HI: u16 = u16::MAX;

/// A key-value pair live for `start <= v < end`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LeafEntry {
    pub(crate) key: Vec<u8>,
    pub(crate) start: Version,
    pub(crate) end: Version,
    pub(crate) value: Vec<u8>,
}

/// A child that holds the keys `lo <= k < hi` for `start <= v < end`. The
/// child was created at `start`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IndexEntry {
    pub(crate) lo: Vec<u8>,
    /// `None`: no upper bound.
    pub(crate) hi: Option<Vec<u8>>,
    pub(crate) start: Version,
    pub(crate) end: Version,
    pub(crate) child: PageId,
}

/// The entries of a node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Body {
    Leaf(Vec<LeafEntry>),
    Index(Vec<IndexEntry>),
}

/// A node: its level (0 for a leaf), the version it was created at, the key
/// range it holds, and its entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Node {
    pub(crate) level: u8,
    pub(crate) birth: Version,
    pub(crate) lo: Vec<u8>,
    pub(crate) hi: Option<Vec<u8>>,
    pub(crate) body: Body,
}

impl LeafEntry {
    /// Encoded size.
    pub(crate) fn size(&self) -> usize {
        LEAF_OVERHEAD + self.key.len() + self.value.len()
    }

    /// Whether version `v` sees this entry.
    pub(crate) fn visible(&self, v: Version) -> bool {
        self.start <= v && v < self.end
    }
}

impl IndexEntry {
    /// Encoded size.
    pub(crate) fn size(&self) -> usize {
        INDEX_OVERHEAD + self.lo.len() + self.hi.as_ref().map_or(0, Vec::len)
    }

    /// Whether version `v` sees this entry.
    pub(crate) fn visible(&self, v: Version) -> bool {
        self.start <= v && v < self.end
    }

    /// Whether `key` is in `[lo, hi)`.
    pub(crate) fn holds(&self, key: &[u8]) -> bool {
        in_range(key, &self.lo, self.hi.as_deref())
    }
}

/// Whether `key` is in `[lo, hi)`, `hi = None` unbounded.
pub(crate) fn in_range(key: &[u8], lo: &[u8], hi: Option<&[u8]>) -> bool {
    key >= lo && hi.is_none_or(|hi| key < hi)
}

/// Compare two upper bounds, `None` the largest.
pub(crate) fn cmp_hi(a: Option<&[u8]>, b: Option<&[u8]>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => a.cmp(b),
    }
}

impl Node {
    /// An empty leaf for the keys `[lo, hi)`, born at `birth`.
    pub(crate) fn leaf(birth: Version, lo: Vec<u8>, hi: Option<Vec<u8>>) -> Self {
        Self {
            level: 0,
            birth,
            lo,
            hi,
            body: Body::Leaf(Vec::new()),
        }
    }

    /// Whether this is a leaf.
    pub(crate) fn is_leaf(&self) -> bool {
        matches!(self.body, Body::Leaf(_))
    }

    /// The bytes of the header.
    pub(crate) fn header_size(&self) -> usize {
        HEADER_OVERHEAD + self.lo.len() + self.hi.as_ref().map_or(0, Vec::len)
    }

    /// The bytes of all the entries.
    pub(crate) fn entries_size(&self) -> usize {
        match &self.body {
            Body::Leaf(entries) => entries.iter().map(LeafEntry::size).sum(),
            Body::Index(entries) => entries.iter().map(IndexEntry::size).sum(),
        }
    }

    /// The bytes of the entries live at the last version.
    pub(crate) fn live_size(&self) -> usize {
        match &self.body {
            Body::Leaf(entries) => entries
                .iter()
                .filter(|entry| entry.end == LIVE)
                .map(LeafEntry::size)
                .sum(),
            Body::Index(entries) => entries
                .iter()
                .filter(|entry| entry.end == LIVE)
                .map(IndexEntry::size)
                .sum(),
        }
    }

    /// The bytes of the entries that version `v` sees.
    pub(crate) fn visible_size(&self, v: Version) -> usize {
        match &self.body {
            Body::Leaf(entries) => entries
                .iter()
                .filter(|entry| entry.visible(v))
                .map(LeafEntry::size)
                .sum(),
            Body::Index(entries) => entries
                .iter()
                .filter(|entry| entry.visible(v))
                .map(IndexEntry::size)
                .sum(),
        }
    }

    /// The encoded size.
    pub(crate) fn size(&self) -> usize {
        self.header_size() + self.entries_size()
    }

    /// Encode into `page_size` bytes, zero-padded.
    ///
    /// # Panics
    ///
    /// If the node does not fit: the tree never writes a node that overflows.
    pub(crate) fn encode(&self, page_size: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(page_size);
        let count = match &self.body {
            Body::Leaf(entries) => entries.len(),
            Body::Index(entries) => entries.len(),
        };
        out.push(if self.is_leaf() { 1 } else { 2 });
        out.push(self.level);
        out.extend_from_slice(&u16_of(count).to_le_bytes());
        out.extend_from_slice(&self.birth.to_le_bytes());
        put_key(&mut out, &self.lo);
        put_hi(&mut out, self.hi.as_deref());
        match &self.body {
            Body::Leaf(entries) => {
                for entry in entries {
                    out.extend_from_slice(&u16_of(entry.key.len()).to_le_bytes());
                    out.extend_from_slice(&u16_of(entry.value.len()).to_le_bytes());
                    out.extend_from_slice(&entry.start.to_le_bytes());
                    out.extend_from_slice(&entry.end.to_le_bytes());
                    out.extend_from_slice(&entry.key);
                    out.extend_from_slice(&entry.value);
                }
            }
            Body::Index(entries) => {
                for entry in entries {
                    out.extend_from_slice(&u16_of(entry.lo.len()).to_le_bytes());
                    let hi_len = entry.hi.as_ref().map_or(NO_HI, |hi| u16_of(hi.len()));
                    out.extend_from_slice(&hi_len.to_le_bytes());
                    out.extend_from_slice(&entry.start.to_le_bytes());
                    out.extend_from_slice(&entry.end.to_le_bytes());
                    out.extend_from_slice(&entry.child.to_le_bytes());
                    out.extend_from_slice(&entry.lo);
                    if let Some(hi) = &entry.hi {
                        out.extend_from_slice(hi);
                    }
                }
            }
        }
        assert!(
            out.len() <= page_size,
            "a node of {} bytes does not fit a page of {page_size}",
            out.len()
        );
        out.resize(page_size, 0);
        out
    }

    /// Decode a node, or `None` when the bytes are not one. The caller has
    /// checked the page's checksum: `None` here is a bug or another format.
    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        let mut reader = Reader { bytes, at: 0 };
        let kind = reader.u8()?;
        let level = reader.u8()?;
        let count = usize::from(reader.u16()?);
        let birth = reader.u64()?;
        let lo = reader.key()?;
        let hi = reader.hi().ok()?;
        let body = match kind {
            1 => {
                let mut entries = Vec::with_capacity(count);
                for _ in 0..count {
                    let key_len = usize::from(reader.u16()?);
                    let value_len = usize::from(reader.u16()?);
                    let start = reader.u64()?;
                    let end = reader.u64()?;
                    let key = reader.take(key_len)?.to_vec();
                    let value = reader.take(value_len)?.to_vec();
                    entries.push(LeafEntry {
                        key,
                        start,
                        end,
                        value,
                    });
                }
                Body::Leaf(entries)
            }
            2 => {
                let mut entries = Vec::with_capacity(count);
                for _ in 0..count {
                    let lo_len = usize::from(reader.u16()?);
                    let hi_len = reader.u16()?;
                    let start = reader.u64()?;
                    let end = reader.u64()?;
                    let child = reader.u64()?;
                    let lo = reader.take(lo_len)?.to_vec();
                    let hi = if hi_len == NO_HI {
                        None
                    } else {
                        Some(reader.take(usize::from(hi_len))?.to_vec())
                    };
                    entries.push(IndexEntry {
                        lo,
                        hi,
                        start,
                        end,
                        child,
                    });
                }
                Body::Index(entries)
            }
            _ => return None,
        };
        Some(Self {
            level,
            birth,
            lo,
            hi,
            body,
        })
    }
}

/// A length that the configuration bounds below `u16::MAX`.
fn u16_of(len: usize) -> u16 {
    u16::try_from(len).expect("lengths are bounded by the configuration")
}

fn put_key(out: &mut Vec<u8>, key: &[u8]) {
    out.extend_from_slice(&u16_of(key.len()).to_le_bytes());
    out.extend_from_slice(key);
}

fn put_hi(out: &mut Vec<u8>, hi: Option<&[u8]>) {
    match hi {
        Some(hi) => put_key(out, hi),
        None => out.extend_from_slice(&NO_HI.to_le_bytes()),
    }
}

/// The bytes ended inside a field.
struct Short;

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(len)?;
        let bytes = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(bytes)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn key(&mut self) -> Option<Vec<u8>> {
        let len = usize::from(self.u16()?);
        Some(self.take(len)?.to_vec())
    }

    /// An upper bound: `Ok(None)` unbounded, `Err` when the bytes end.
    fn hi(&mut self) -> Result<Option<Vec<u8>>, Short> {
        let len = self.u16().ok_or(Short)?;
        if len == NO_HI {
            return Ok(None);
        }
        Ok(Some(self.take(usize::from(len)).ok_or(Short)?.to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::{Body, IndexEntry, LIVE, LeafEntry, Node};

    #[test]
    fn a_node_reads_back_as_it_was_written() {
        let leaf = Node {
            level: 0,
            birth: 3,
            lo: b"a".to_vec(),
            hi: Some(b"m".to_vec()),
            body: Body::Leaf(vec![
                LeafEntry {
                    key: Vec::new(),
                    start: 3,
                    end: 9,
                    value: b"x".to_vec(),
                },
                LeafEntry {
                    key: b"b".to_vec(),
                    start: 4,
                    end: LIVE,
                    value: Vec::new(),
                },
            ]),
        };
        let bytes = leaf.encode(256);
        assert_eq!(bytes.len(), 256);
        assert_eq!(leaf.size(), leaf.header_size() + leaf.entries_size());
        assert_eq!(Node::decode(&bytes), Some(leaf));

        let index = Node {
            level: 2,
            birth: 0,
            lo: Vec::new(),
            hi: None,
            body: Body::Index(vec![IndexEntry {
                lo: Vec::new(),
                hi: None,
                start: 0,
                end: LIVE,
                child: 7,
            }]),
        };
        assert_eq!(Node::decode(&index.encode(128)), Some(index));
    }
}

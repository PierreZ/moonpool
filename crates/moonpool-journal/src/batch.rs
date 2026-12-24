//! A batch: what one commit makes durable together, whole or not at all.

use std::ops::{Bound, Range, RangeBounds};

use moonpool_buggify::record::Stands;

use crate::format::Id;
use crate::key::Key;

/// One write a batch carries, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Write<K> {
    Put {
        key: K,
        /// The caller's stamp.
        stamp: u64,
        id: Id,
        payload: Vec<u8>,
        /// The payload CRC a merge read and checked in the original entry,
        /// carried to the copy: the commit checks the bytes it is about to
        /// write against it and writes it, never a fresh one. `None` for a
        /// caller's put, whose CRC is computed from its bytes.
        carried_crc: Option<u32>,
        /// The other records that the entry holds too, for a simulation.
        stands: Stands,
    },
    /// A tombstone for a range of keys, which holds at least one key.
    Clear {
        start: Bound<K>,
        end: Bound<K>,
        /// The caller's stamp.
        stamp: u64,
    },
}

/// The writes one [`commit`](crate::Journal::commit) makes durable: entries
/// under any key at or above the floor, tombstones, a new floor and new
/// metainfo. Owned, so a caller can stage it across calls.
///
/// Every put and every clear carries a **stamp**: a `u64` of the caller's
/// choosing (a timestamp, a logical clock, a versionstamp) that the journal
/// keeps beside the entry and hands back, and never reads.
///
/// Writes apply in the order they were staged; a later write to a key
/// replaces an earlier one, in this batch or a previous one. After a crash
/// the batch is whole or absent: no open ever shows a part of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch<K = u64> {
    pub(crate) writes: Vec<Write<K>>,
    pub(crate) floor: Option<K>,
    pub(crate) meta: Option<Vec<u8>>,
}

impl<K> Default for Batch<K> {
    fn default() -> Self {
        Self {
            writes: Vec::new(),
            floor: None,
            meta: None,
        }
    }
}

impl<K: Key> Batch<K> {
    /// An empty batch.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Write `payload` under `key`, identified by `id`, stamped `stamp`.
    /// Any key at or above the floor, in any order, with gaps: a lagging
    /// replica fills old positions while new ones arrive. Replaces what the
    /// key held.
    pub fn put(&mut self, key: K, stamp: u64, id: Id, payload: impl Into<Vec<u8>>) -> &mut Self {
        self.push(key, stamp, id, payload.into(), Stands::Itself)
    }

    /// [`put`](Self::put) an entry that also holds the entries whose
    /// [`Key::record_id`] is in `replaced`: a snapshot of a log, whose folded
    /// entries the caller clears. The disk holds the same bytes as for a
    /// `put`. In a simulation, damage in the entry then costs this copy of
    /// each of them ([`moonpool_buggify::record::Stands`]), also after a
    /// merge or a scrub writes the entry again.
    pub fn put_for(
        &mut self,
        key: K,
        stamp: u64,
        id: Id,
        payload: impl Into<Vec<u8>>,
        replaced: Range<u64>,
    ) -> &mut Self {
        self.push(key, stamp, id, payload.into(), Stands::For(replaced))
    }

    fn push(&mut self, key: K, stamp: u64, id: Id, payload: Vec<u8>, stands: Stands) -> &mut Self {
        self.writes.push(Write::Put {
            key,
            stamp,
            id,
            payload,
            carried_crc: None,
            stands,
        });
        self
    }

    /// A merge's copy of a live entry: `payload` with its original stamp and
    /// the CRC `crc` it had in the original entry, checked when the merge
    /// read it.
    pub(crate) fn copy(&mut self, key: K, stamp: u64, id: Id, payload: Vec<u8>, crc: u32) {
        self.writes.push(Write::Put {
            key,
            stamp,
            id,
            payload,
            carried_crc: Some(crc),
            stands: Stands::AsBefore,
        });
    }

    /// Remove every entry in `range` (a Raft suffix truncation, or a
    /// caller discarding a damaged entry), stamped `stamp`. Any range: an
    /// unbounded end reaches past the last key. A range that holds no key
    /// does nothing.
    pub fn clear(&mut self, range: impl RangeBounds<K>, stamp: u64) -> &mut Self {
        let start = range.start_bound().cloned();
        let end = range.end_bound().cloned();
        if !holds_nothing(&(start.as_ref(), end.as_ref())) {
            self.writes.push(Write::Clear { start, end, stamp });
        }
        self
    }

    /// Raise the floor to `floor`: every key below it is dropped, and the
    /// oldest file pairs that hold nothing live are deleted. Never lowers
    /// it. Lands with this batch's metainfo.
    pub fn truncate_prefix(&mut self, floor: K) -> &mut Self {
        self.floor = Some(match self.floor.take() {
            Some(old) => old.max(floor),
            None => floor,
        });
        self
    }

    /// Replace the caller's metainfo (at most [`META_MAX`](crate::META_MAX)
    /// bytes): what no peer can restore, kept in two local copies.
    ///
    /// The metainfo becomes durable only after the rest of this batch: a
    /// crash may leave the batch without it, never it without the batch.
    pub fn set_meta(&mut self, meta: impl Into<Vec<u8>>) -> &mut Self {
        self.meta = Some(meta.into());
        self
    }

    /// The number of puts and clears.
    #[must_use]
    pub fn len(&self) -> usize {
        self.writes.len()
    }

    /// Whether the batch would write nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.writes.is_empty() && self.floor.is_none() && self.meta.is_none()
    }
}

/// Whether `range` holds no key, which is also when `BTreeMap::range`
/// panics on it: its start is above its end, or both bounds sit on one key
/// and one of them excludes it. (A `u64` range such as
/// `(Excluded(5), Excluded(6))` holds none either, and `BTreeMap::range`
/// takes it.)
pub(crate) fn holds_nothing<K: Ord>(range: &(Bound<&K>, Bound<&K>)) -> bool {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    match *range {
        (Unbounded, _) | (_, Unbounded) => false,
        (Included(start), Included(end)) => start > end,
        (Included(start) | Excluded(start), Excluded(end)) | (Excluded(start), Included(end)) => {
            start >= end
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Bound::{Excluded, Included, Unbounded};

    use super::holds_nothing;

    #[test]
    fn an_empty_or_reversed_range_holds_nothing() {
        let (five, six) = (5_u64, 6_u64);
        assert!(holds_nothing(&(Included(&five), Excluded(&five))));
        assert!(holds_nothing(&(Included(&six), Excluded(&five))));
        assert!(holds_nothing(&(Included(&six), Included(&five))));
        assert!(holds_nothing(&(Excluded(&five), Excluded(&five))));
        assert!(holds_nothing(&(Excluded(&five), Included(&five))));
        assert!(!holds_nothing(&(Included(&five), Excluded(&six))));
        assert!(!holds_nothing(&(Included(&five), Included(&five))));
        assert!(!holds_nothing(&(Excluded(&five), Unbounded)));
        assert!(!holds_nothing::<u64>(&(Unbounded, Unbounded)));
    }
}

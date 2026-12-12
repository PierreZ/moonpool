//! A batch: what one commit makes durable together, whole or not at all.

use std::ops::{Bound, RangeBounds};

use crate::format::Id;

/// The first and the last position of `range`, or `None` when it holds
/// none.
fn inclusive(range: &impl RangeBounds<u64>) -> Option<(u64, u64)> {
    let start = match range.start_bound() {
        Bound::Included(&start) => start,
        Bound::Excluded(&start) => start.checked_add(1)?,
        Bound::Unbounded => 0,
    };
    let last = match range.end_bound() {
        Bound::Included(&last) => last,
        Bound::Excluded(&end) => end.checked_sub(1)?,
        Bound::Unbounded => u64::MAX,
    };
    (start <= last).then_some((start, last))
}

/// One write a batch carries, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Write {
    Put {
        position: u64,
        id: Id,
        payload: Vec<u8>,
        /// The payload CRC a merge read and checked in the original entry,
        /// carried to the copy: the commit checks the bytes it is about to
        /// write against it and writes it, never a fresh one. `None` for a
        /// caller's put, whose CRC is computed from its bytes.
        carried_crc: Option<u32>,
    },
    /// A tombstone for `start..=last`: inclusive, so it can reach
    /// `u64::MAX`.
    Clear { start: u64, last: u64 },
}

/// The writes one [`commit`](crate::Journal::commit) makes durable: entries
/// at any position at or above the floor, tombstones, a new floor and new
/// metainfo. Owned, so a caller can stage it across calls.
///
/// Writes apply in the order they were staged; a later write to a position
/// replaces an earlier one, in this batch or a previous one. After a crash
/// the batch is whole or absent: no open ever shows a part of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Batch {
    pub(crate) writes: Vec<Write>,
    pub(crate) floor: Option<u64>,
    pub(crate) meta: Option<Vec<u8>>,
}

impl Batch {
    /// An empty batch.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Write `payload` at `position`, identified by `id`. Any position at
    /// or above the floor, in any order, with gaps: a lagging replica fills
    /// old positions while new ones arrive. Replaces what the position held.
    pub fn put(&mut self, position: u64, id: Id, payload: impl Into<Vec<u8>>) -> &mut Self {
        self.writes.push(Write::Put {
            position,
            id,
            payload: payload.into(),
            carried_crc: None,
        });
        self
    }

    /// A merge's copy of a live entry: `payload` with the CRC `crc` it
    /// had in the original entry, checked when the merge read it.
    pub(crate) fn copy(&mut self, position: u64, id: Id, payload: Vec<u8>, crc: u32) {
        self.writes.push(Write::Put {
            position,
            id,
            payload,
            carried_crc: Some(crc),
        });
    }

    /// Remove every entry in `range` (a Raft suffix truncation, or a
    /// caller discarding a damaged entry). Any range: `5..`,
    /// `5..=u64::MAX` and `..` reach the last position, `u64::MAX`. An
    /// empty range does nothing.
    pub fn clear(&mut self, range: impl RangeBounds<u64>) -> &mut Self {
        if let Some((start, last)) = inclusive(&range) {
            self.writes.push(Write::Clear { start, last });
        }
        self
    }

    /// Raise the floor to `floor`: every position below it is dropped, and
    /// the oldest file pairs that hold nothing live are deleted. Never
    /// lowers it. Lands with this batch's metainfo.
    pub fn truncate_prefix(&mut self, floor: u64) -> &mut Self {
        self.floor = Some(self.floor.map_or(floor, |f| f.max(floor)));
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

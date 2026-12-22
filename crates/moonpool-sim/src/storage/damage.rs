//! The damage marks of one image of a file: the bytes a random fault left
//! wrong, until the store writes them again.
//!
//! A fault that names the bytes it broke (a write the disk lost or put
//! elsewhere, a torn sector, flipped bytes) marks exactly those, so a write
//! to the rest of the sector leaves them marked. A fault that names only the
//! sector (a latent error, a writeback that failed, a lie of a sync) marks
//! it whole, and any write to the sector ends that mark: which of its bytes
//! are wrong is not known, and a mark that outlives the damage would be one
//! no store can repair.

use std::collections::BTreeMap;
use std::ops::Range;

use super::faults::SECTOR_SIZE;
use super::image::{SectorBitSet, as_index};

const SECTOR: u64 = SECTOR_SIZE as u64;

/// See the [module](self).
#[derive(Debug, Clone)]
pub(super) struct DamageMarks {
    /// The sectors marked whole.
    whole: SectorBitSet,
    /// The wrong bytes that are known, by sector: file offsets inside the
    /// sector, sorted, disjoint, never an empty list.
    spans: BTreeMap<u64, Vec<Range<u64>>>,
}

impl DamageMarks {
    /// No mark, on a file of no sectors.
    pub(super) fn new() -> Self {
        Self {
            whole: SectorBitSet::new(0),
            spans: BTreeMap::new(),
        }
    }

    /// The file has `len` bytes now: the marks past them end.
    pub(super) fn resize(&mut self, len: u64) {
        let sectors = len.div_ceil(SECTOR);
        self.whole.resize(as_index(sectors));
        self.spans.split_off(&sectors);
        if let Some(mut last) = self.spans.last_entry() {
            last.get_mut().retain_mut(|span| {
                span.end = span.end.min(len);
                !span.is_empty()
            });
            if last.get().is_empty() {
                last.remove();
            }
        }
    }

    pub(super) fn is_marked(&self, sector: u64) -> bool {
        self.whole.is_set(as_index(sector)) || self.spans.contains_key(&sector)
    }

    /// Whether `sector` has wrong bytes that are known one by one.
    pub(super) fn has_spans(&self, sector: u64) -> bool {
        self.spans.contains_key(&sector)
    }

    /// Whether any sector is marked.
    pub(super) fn any(&self) -> bool {
        !self.spans.is_empty() || self.whole.any_in(0..self.whole.len() as u64)
    }

    /// The marked sectors, in ascending order.
    pub(super) fn sectors(&self) -> Vec<u64> {
        let mut sectors: Vec<u64> = self.whole.iter_ones().collect();
        sectors.extend(self.spans.keys());
        sectors.sort_unstable();
        sectors.dedup();
        sectors
    }

    /// The marked bytes from `at` on.
    pub(super) fn past(&self, at: u64) -> Vec<Range<u64>> {
        self.whole
            .iter_ones()
            .map(|sector| sector * SECTOR..(sector + 1) * SECTOR)
            .chain(self.spans.values().flatten().cloned())
            .map(|bytes| bytes.start.max(at)..bytes.end)
            .filter(|bytes| !bytes.is_empty())
            .collect()
    }

    /// Whether a marked byte is in `bytes`.
    pub(super) fn overlaps(&self, bytes: &Range<u64>) -> bool {
        if bytes.is_empty() {
            return false;
        }
        let sectors = bytes.start / SECTOR..bytes.end.div_ceil(SECTOR);
        self.whole.any_in(sectors.clone())
            || self
                .spans
                .range(sectors)
                .flat_map(|(_, spans)| spans)
                .any(|span| span.start < bytes.end && bytes.start < span.end)
    }

    pub(super) fn mark_whole(&mut self, sector: u64) {
        self.whole.set(as_index(sector));
    }

    /// Mark `bytes`, all inside `sector`. Nothing between them and another
    /// span is marked.
    pub(super) fn mark_bytes(&mut self, sector: u64, bytes: Range<u64>) {
        if bytes.is_empty() || as_index(sector) >= self.whole.len() {
            return;
        }
        let spans = self.spans.entry(sector).or_default();
        let mut span = bytes;
        spans.retain(|other| {
            let joins = other.start <= span.end && span.start <= other.end;
            if joins {
                span = span.start.min(other.start)..span.end.max(other.end);
            }
            !joins
        });
        let at = spans.partition_point(|other| other.start < span.start);
        spans.insert(at, span);
    }

    pub(super) fn clear(&mut self, sector: u64) {
        self.whole.clear(as_index(sector));
        self.spans.remove(&sector);
    }

    /// The store wrote `bytes` of the file, in `sector` and maybe others:
    /// the marks on those bytes end. Returns whether the sector had a mark.
    pub(super) fn written(&mut self, sector: u64, bytes: &Range<u64>) -> bool {
        let marked = self.is_marked(sector);
        self.whole.clear(as_index(sector));
        if let Some(spans) = self.spans.remove(&sector) {
            let left: Vec<Range<u64>> = spans
                .into_iter()
                .flat_map(|span| {
                    [
                        span.start..span.end.min(bytes.start),
                        span.start.max(bytes.end)..span.end,
                    ]
                })
                .filter(|span| !span.is_empty())
                .collect();
            if !left.is_empty() {
                self.spans.insert(sector, left);
            }
        }
        marked
    }

    /// The wrong bytes that are known one by one in `bytes`, all inside
    /// `sector`.
    pub(super) fn spans_within(&self, sector: u64, bytes: Range<u64>) -> Vec<Range<u64>> {
        self.spans
            .get(&sector)
            .into_iter()
            .flatten()
            .map(|span| span.start.max(bytes.start)..span.end.min(bytes.end))
            .filter(|span| !span.is_empty())
            .collect()
    }

    /// Take the marks `from` has on `sector`.
    pub(super) fn copy_sector(&mut self, from: &Self, sector: u64) {
        self.clear(sector);
        if from.whole.is_set(as_index(sector)) {
            self.whole.set(as_index(sector));
        }
        if let Some(spans) = from.spans.get(&sector)
            && as_index(sector) < self.whole.len()
        {
            self.spans.insert(sector, spans.clone());
        }
    }

    /// Whether `other` has the same marks on `sector`.
    pub(super) fn same_on(&self, other: &Self, sector: u64) -> bool {
        let index = as_index(sector);
        self.whole.is_set(index) == other.whole.is_set(index)
            && self.spans.get(&sector) == other.spans.get(&sector)
    }
}

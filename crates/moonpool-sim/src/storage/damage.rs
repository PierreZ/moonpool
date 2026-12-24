//! The damage marks of one image of a file: the bytes a random fault left
//! wrong, until the store writes them again, or the bytes a boot read wrong
//! from a disk that is right, until that boot ends or reads them right (a
//! record that the store may hold lost in memory waits for a write or the end
//! of the boot).
//!
//! A fault that names the bytes it broke (a write the disk lost or put
//! elsewhere, a torn sector, a sector that a crash or a failed writeback
//! rolled back, flipped bytes) marks exactly those, so a write to the rest of
//! the sector leaves them marked. A fault that names only the sector (an
//! unreadable sector, a synced write that a lying sync lost) marks it whole,
//! and any write to the sector ends that mark: which of its bytes are wrong is
//! not known, and a mark that outlives the damage would be one no store can
//! repair. A latent fault is a third kind: one byte of the sector reads wrong,
//! the mark is on that byte, and any write to the sector ends the fault with
//! its mark. A sector can have several marks.
//!
//! A mark says that the store may act as if the bytes are wrong, not that a
//! read shows it: a misdirected read marks bytes that are right, and a mark
//! on a whole sector covers right bytes too. So the bytes that a fault
//! flipped are also kept apart ([`DamageMarks::flipped_in`]).

use std::collections::BTreeMap;
use std::ops::Range;

use super::faults::SECTOR_SIZE;
use super::image::{SectorBitSet, as_index};

const SECTOR: u64 = SECTOR_SIZE as u64;

/// Byte ranges of a file, by sector: file offsets inside the sector, sorted,
/// disjoint, never an empty list.
#[derive(Debug, Clone, Default)]
struct Spans(BTreeMap<u64, Vec<Range<u64>>>);

impl Spans {
    /// The file has `len` bytes now, in `sectors` sectors.
    fn resize(&mut self, len: u64, sectors: u64) {
        self.0.split_off(&sectors);
        if let Some(mut last) = self.0.last_entry() {
            last.get_mut().retain_mut(|span| {
                span.end = span.end.min(len);
                !span.is_empty()
            });
            if last.get().is_empty() {
                last.remove();
            }
        }
    }

    fn overlaps(&self, bytes: &Range<u64>) -> bool {
        if bytes.is_empty() {
            return false;
        }
        self.0
            .range(bytes.start / SECTOR..bytes.end.div_ceil(SECTOR))
            .flat_map(|(_, spans)| spans)
            .any(|span| span.start < bytes.end && bytes.start < span.end)
    }

    /// Add `bytes`, all inside `sector` and not empty. Nothing between them
    /// and another span is added.
    fn add(&mut self, sector: u64, bytes: Range<u64>) {
        let spans = self.0.entry(sector).or_default();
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

    /// Take `bytes` of the file out of `sector`.
    fn remove(&mut self, sector: u64, bytes: &Range<u64>) {
        if let Some(spans) = self.0.remove(&sector) {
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
                self.0.insert(sector, left);
            }
        }
    }

    /// The parts of the spans in `bytes`, all inside `sector`.
    fn within(&self, sector: u64, bytes: &Range<u64>) -> Vec<Range<u64>> {
        self.0
            .get(&sector)
            .into_iter()
            .flatten()
            .map(|span| span.start.max(bytes.start)..span.end.min(bytes.end))
            .filter(|span| !span.is_empty())
            .collect()
    }

    /// Hold on `sector` what `from` holds there.
    fn copy_sector(&mut self, from: &Self, sector: u64) {
        match from.0.get(&sector) {
            Some(spans) => self.0.insert(sector, spans.clone()),
            None => self.0.remove(&sector),
        };
    }
}

/// See the [module](self).
#[derive(Debug, Clone)]
pub(super) struct DamageMarks {
    /// The sectors marked whole.
    whole: SectorBitSet,
    /// By sector with a latent fault, the file offset of the one byte that
    /// reads wrong.
    latent: BTreeMap<u64, u64>,
    /// The bytes marked one by one.
    spans: Spans,
    /// Among [`spans`](Self::spans), the bytes that a fault flipped in place
    /// and that nothing wrote since: they are not what the store wrote.
    flipped: Spans,
}

impl DamageMarks {
    /// No mark, on a file of no sectors.
    pub(super) fn new() -> Self {
        Self {
            whole: SectorBitSet::new(0),
            latent: BTreeMap::new(),
            spans: Spans::default(),
            flipped: Spans::default(),
        }
    }

    /// The file has `len` bytes now: the marks past them end.
    pub(super) fn resize(&mut self, len: u64) {
        let sectors = len.div_ceil(SECTOR);
        self.whole.resize(as_index(sectors));
        self.latent.retain(|_, at| *at < len);
        self.spans.resize(len, sectors);
        self.flipped.resize(len, sectors);
    }

    pub(super) fn is_marked(&self, sector: u64) -> bool {
        let index = as_index(sector);
        self.whole.is_set(index) || self.latent.contains_key(&sector) || self.has_spans(sector)
    }

    /// Whether `sector` has wrong bytes that are known one by one.
    pub(super) fn has_spans(&self, sector: u64) -> bool {
        self.spans.0.contains_key(&sector)
    }

    /// The bytes of `bytes`, all inside `sector`, that are marked one by one.
    pub(super) fn spans_in(&self, sector: u64, bytes: &Range<u64>) -> Vec<Range<u64>> {
        self.spans.within(sector, bytes)
    }

    /// Whether any sector is marked.
    pub(super) fn any(&self) -> bool {
        !self.spans.0.is_empty()
            || !self.latent.is_empty()
            || self.whole.any_in(0..self.whole.len() as u64)
    }

    /// The marked sectors, in ascending order.
    pub(super) fn sectors(&self) -> Vec<u64> {
        let mut sectors: Vec<u64> = self.whole.iter_ones().collect();
        sectors.extend(self.latent.keys());
        sectors.extend(self.spans.0.keys());
        sectors.sort_unstable();
        sectors.dedup();
        sectors
    }

    /// The marked bytes from `at` on.
    pub(super) fn past(&self, at: u64) -> Vec<Range<u64>> {
        self.whole
            .iter_ones()
            .map(|sector| sector * SECTOR..(sector + 1) * SECTOR)
            .chain(self.latent.values().map(|at| *at..at + 1))
            .chain(self.spans.0.values().flatten().cloned())
            .map(|bytes| bytes.start.max(at)..bytes.end)
            .filter(|bytes| !bytes.is_empty())
            .collect()
    }

    /// Whether a marked byte is in `bytes`.
    pub(super) fn overlaps(&self, bytes: &Range<u64>) -> bool {
        !bytes.is_empty()
            && (self
                .whole
                .any_in(bytes.start / SECTOR..bytes.end.div_ceil(SECTOR))
                || (self.latent)
                    .range(bytes.start / SECTOR..bytes.end.div_ceil(SECTOR))
                    .any(|(_, at)| bytes.contains(at))
                || self.spans.overlaps(bytes))
    }

    /// Whether `bytes` hold a byte that a fault flipped in place.
    pub(super) fn flipped_in(&self, bytes: &Range<u64>) -> bool {
        self.flipped.overlaps(bytes)
    }

    pub(super) fn mark_whole(&mut self, sector: u64) {
        self.whole.set(as_index(sector));
    }

    /// `sector` has a latent fault, on the byte at `at` of the file.
    pub(super) fn mark_latent(&mut self, sector: u64, at: u64) {
        if as_index(sector) < self.whole.len() {
            self.latent.insert(sector, at);
        }
    }

    /// Mark `bytes`, all inside `sector`. Nothing between them and another
    /// span is marked.
    pub(super) fn mark_bytes(&mut self, sector: u64, bytes: Range<u64>) {
        if bytes.is_empty() || as_index(sector) >= self.whole.len() {
            return;
        }
        self.spans.add(sector, bytes);
    }

    /// Mark `bytes`, all inside `sector`, that a fault flipped with a mask
    /// that depends on the offset alone: a second flip of a byte gives the
    /// right byte back, and its mark stays.
    pub(super) fn mark_flipped(&mut self, sector: u64, bytes: Range<u64>) {
        if bytes.is_empty() || as_index(sector) >= self.whole.len() {
            return;
        }
        let back = self.flipped.within(sector, &bytes);
        self.flipped.add(sector, bytes.clone());
        for bytes in back {
            self.flipped.remove(sector, &bytes);
        }
        self.mark_bytes(sector, bytes);
    }

    /// `bytes`, all inside `sector`, hold something else now: no flip of
    /// theirs is left, and their marks stay.
    pub(super) fn forget_flips(&mut self, sector: u64, bytes: &Range<u64>) {
        self.flipped.remove(sector, bytes);
    }

    pub(super) fn clear(&mut self, sector: u64) {
        self.whole.clear(as_index(sector));
        self.latent.remove(&sector);
        self.spans.0.remove(&sector);
        self.flipped.0.remove(&sector);
    }

    /// The store wrote `bytes` of the file, in `sector` and maybe others:
    /// the marks on those bytes end. Returns whether the sector had a mark.
    pub(super) fn written(&mut self, sector: u64, bytes: &Range<u64>) -> bool {
        let marked = self.is_marked(sector);
        self.whole.clear(as_index(sector));
        self.latent.remove(&sector);
        self.spans.remove(sector, bytes);
        self.flipped.remove(sector, bytes);
        marked
    }

    /// Take the marks `from` has on `sector`, and keep the marks this has
    /// one by one on `kept`, all inside `sector`.
    pub(super) fn copy_around(&mut self, from: &Self, sector: u64, kept: &[Range<u64>]) {
        let spans: Vec<Range<u64>> = kept
            .iter()
            .flat_map(|bytes| self.spans.within(sector, bytes))
            .collect();
        let flipped: Vec<Range<u64>> = kept
            .iter()
            .flat_map(|bytes| self.flipped.within(sector, bytes))
            .collect();
        self.copy_sector(from, sector);
        for bytes in kept {
            self.flipped.remove(sector, bytes);
        }
        for bytes in spans {
            self.mark_bytes(sector, bytes);
        }
        for bytes in flipped {
            self.flipped.add(sector, bytes);
        }
    }

    /// Take the marks `from` has on `sector`.
    pub(super) fn copy_sector(&mut self, from: &Self, sector: u64) {
        self.clear(sector);
        if from.whole.is_set(as_index(sector)) {
            self.whole.set(as_index(sector));
        }
        if let Some(at) = from.latent.get(&sector) {
            self.mark_latent(sector, *at);
        }
        if as_index(sector) < self.whole.len() {
            self.spans.copy_sector(&from.spans, sector);
            self.flipped.copy_sector(&from.flipped, sector);
        }
    }

    /// Whether `other` has the same marks on `sector`.
    pub(super) fn same_on(&self, other: &Self, sector: u64) -> bool {
        let index = as_index(sector);
        self.whole.is_set(index) == other.whole.is_set(index)
            && self.latent.get(&sector) == other.latent.get(&sector)
            && self.spans.0.get(&sector) == other.spans.0.get(&sector)
    }
}

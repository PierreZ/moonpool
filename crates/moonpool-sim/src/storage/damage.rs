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
//! A passing mark is for bytes that a disk serves wrong for some boots and
//! then right again. It is apart from the other marks, so another fault that
//! marked the same byte keeps its own mark when the passing one ends.
//!
//! A refusal mark is for bytes that the program read wrong on a disk that
//! serves them right later, when that read cost the copy of a store that
//! repairs nothing: the store may have refused its copy for good. It is apart
//! for the same reason, because it ends when a later boot reads the bytes
//! right.
//!
//! A mark says that the store may act as if the bytes are wrong, not that a
//! read shows it: a misdirected read marks bytes that are right, and a mark
//! on a whole sector covers right bytes too. So the bytes that are surely not
//! what the store wrote are also kept apart ([`DamageMarks::wrong_in`]): the
//! ones that a fault flipped, and the ones where a write that the disk lost or
//! put elsewhere left another value.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use super::faults::SECTOR_SIZE;
use super::image::{SectorBitSet, as_index};

const SECTOR: u64 = SECTOR_SIZE as u64;

/// The bytes of `sector`.
fn bytes_of(sector: u64) -> Range<u64> {
    sector * SECTOR..(sector + 1) * SECTOR
}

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
    /// The file offsets of the bytes that a latent fault makes read wrong.
    latent: BTreeSet<u64>,
    /// The bytes marked one by one.
    spans: Spans,
    /// The bytes that read wrong only for some boots.
    passing: Spans,
    /// The bytes that the program read wrong when that cost it its copy.
    refused: Spans,
    /// Among [`spans`](Self::spans) and [`passing`](Self::passing), the bytes
    /// that are surely not what the store wrote: a fault flipped them in place,
    /// or a write that the disk lost or put elsewhere left another value, and
    /// nothing wrote them since.
    wrong: Spans,
}

impl DamageMarks {
    /// No mark, on a file of no sectors.
    pub(super) fn new() -> Self {
        Self {
            whole: SectorBitSet::new(0),
            latent: BTreeSet::new(),
            spans: Spans::default(),
            passing: Spans::default(),
            refused: Spans::default(),
            wrong: Spans::default(),
        }
    }

    /// The file has `len` bytes now: the marks past them end.
    pub(super) fn resize(&mut self, len: u64) {
        let sectors = len.div_ceil(SECTOR);
        self.whole.resize(as_index(sectors));
        self.latent.split_off(&len);
        self.spans.resize(len, sectors);
        self.passing.resize(len, sectors);
        self.refused.resize(len, sectors);
        self.wrong.resize(len, sectors);
    }

    pub(super) fn is_marked(&self, sector: u64) -> bool {
        let index = as_index(sector);
        self.whole.is_set(index)
            || self.latent_in(&bytes_of(sector)).next().is_some()
            || self.has_spans(sector)
    }

    /// The bytes of `bytes` that a latent fault makes read wrong.
    fn latent_in(&self, bytes: &Range<u64>) -> impl Iterator<Item = u64> + '_ {
        self.latent
            .range(bytes.start..bytes.end.max(bytes.start))
            .copied()
    }

    /// Whether `sector` has wrong bytes that are known one by one.
    pub(super) fn has_spans(&self, sector: u64) -> bool {
        [&self.spans, &self.passing, &self.refused]
            .iter()
            .any(|spans| spans.0.contains_key(&sector))
    }

    /// The bytes of `bytes`, all inside `sector`, that are marked one by one.
    pub(super) fn spans_in(&self, sector: u64, bytes: &Range<u64>) -> Vec<Range<u64>> {
        self.spans.within(sector, bytes)
    }

    /// Whether any sector is marked.
    pub(super) fn any(&self) -> bool {
        !self.spans.0.is_empty()
            || !self.passing.0.is_empty()
            || !self.refused.0.is_empty()
            || !self.latent.is_empty()
            || self.whole.any_in(0..self.whole.len() as u64)
    }

    /// The marked sectors, in ascending order.
    pub(super) fn sectors(&self) -> Vec<u64> {
        let mut sectors: Vec<u64> = self.whole.iter_ones().collect();
        sectors.extend(self.latent.iter().map(|at| at / SECTOR));
        sectors.extend(self.spans.0.keys());
        sectors.extend(self.passing.0.keys());
        sectors.extend(self.refused.0.keys());
        sectors.sort_unstable();
        sectors.dedup();
        sectors
    }

    /// The marked bytes from `at` on.
    pub(super) fn past(&self, at: u64) -> Vec<Range<u64>> {
        self.whole
            .iter_ones()
            .map(|sector| sector * SECTOR..(sector + 1) * SECTOR)
            .chain(self.latent.iter().map(|at| *at..at + 1))
            .chain(self.spans.0.values().flatten().cloned())
            .chain(self.passing.0.values().flatten().cloned())
            .chain(self.refused.0.values().flatten().cloned())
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
                || self.latent_in(bytes).next().is_some()
                || self.spans.overlaps(bytes)
                || self.passing.overlaps(bytes)
                || self.refused.overlaps(bytes))
    }

    /// Whether `bytes` hold a byte that is surely not what the store wrote.
    pub(super) fn wrong_in(&self, bytes: &Range<u64>) -> bool {
        self.wrong.overlaps(bytes)
    }

    pub(super) fn mark_whole(&mut self, sector: u64) {
        self.whole.set(as_index(sector));
    }

    /// A latent fault makes the byte at `at` of the file read wrong.
    pub(super) fn mark_latent(&mut self, at: u64) {
        if as_index(at / SECTOR) < self.whole.len() {
            self.latent.insert(at);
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

    /// Mark `bytes`, all inside `sector`, as surely not what the store wrote,
    /// until a write: also those that read wrong only for some boots so far.
    pub(super) fn mark_wrong(&mut self, sector: u64, bytes: Range<u64>) {
        if bytes.is_empty() || as_index(sector) >= self.whole.len() {
            return;
        }
        self.wrong.add(sector, bytes.clone());
        self.passing.remove(sector, &bytes);
        self.mark_bytes(sector, bytes);
    }

    /// The byte at `at` of the file reads wrong for some boots.
    pub(super) fn mark_passing(&mut self, at: u64) {
        let sector = at / SECTOR;
        if as_index(sector) < self.whole.len() {
            self.wrong.add(sector, at..at + 1);
            self.passing.add(sector, at..at + 1);
        }
    }

    /// Whether `bytes` hold one that reads wrong only for some boots.
    pub(super) fn passing_in(&self, bytes: &Range<u64>) -> bool {
        self.passing.overlaps(bytes)
    }

    /// The boots in which the byte at `at` read wrong are over. Returns
    /// whether it still read wrong. A mark that another fault put on it stays.
    pub(super) fn end_passing(&mut self, at: u64) -> bool {
        let byte = at..at + 1;
        let passed = self.passing.overlaps(&byte);
        if passed {
            self.passing.remove(at / SECTOR, &byte);
            self.wrong.remove(at / SECTOR, &byte);
        }
        passed
    }

    /// The program read `bytes`, all inside `sector`, wrong, and that cost it
    /// its copy.
    pub(super) fn mark_refused(&mut self, sector: u64, bytes: Range<u64>) {
        if !bytes.is_empty() && as_index(sector) < self.whole.len() {
            self.refused.add(sector, bytes);
        }
    }

    /// The bytes of `bytes`, all inside `sector`, with the mark of a refusal.
    pub(super) fn refused_in(&self, sector: u64, bytes: &Range<u64>) -> Vec<Range<u64>> {
        self.refused.within(sector, bytes)
    }

    /// Whether any byte has the mark of a refusal.
    pub(super) fn any_refused(&self) -> bool {
        !self.refused.0.is_empty()
    }

    /// A later boot read the byte at `at` right: the store did not refuse its
    /// copy on it. A mark that another fault put on it stays.
    pub(super) fn end_refused(&mut self, at: u64) {
        self.refused.remove(at / SECTOR, &(at..at + 1));
    }

    /// `bytes`, all inside `sector`, hold something else now: none is
    /// surely wrong any more, and their marks stay.
    pub(super) fn forget_wrong(&mut self, sector: u64, bytes: &Range<u64>) {
        self.wrong.remove(sector, bytes);
        self.passing.remove(sector, bytes);
    }

    /// The byte at `at` of the file reads right: its latent fault ended.
    pub(super) fn end_latent_at(&mut self, at: u64) {
        self.latent.remove(&at);
    }

    /// No latent fault is left on `sector`.
    fn end_latent(&mut self, sector: u64) {
        let ended: Vec<u64> = self.latent_in(&bytes_of(sector)).collect();
        for at in ended {
            self.latent.remove(&at);
        }
    }

    pub(super) fn clear(&mut self, sector: u64) {
        self.whole.clear(as_index(sector));
        self.end_latent(sector);
        self.spans.0.remove(&sector);
        self.passing.0.remove(&sector);
        self.refused.0.remove(&sector);
        self.wrong.0.remove(&sector);
    }

    /// The store wrote `bytes` of the file, in `sector` and maybe others:
    /// the marks on those bytes end. Returns whether the sector had a mark.
    pub(super) fn written(&mut self, sector: u64, bytes: &Range<u64>) -> bool {
        let marked = self.is_marked(sector);
        self.whole.clear(as_index(sector));
        self.end_latent(sector);
        self.spans.remove(sector, bytes);
        self.passing.remove(sector, bytes);
        self.refused.remove(sector, bytes);
        self.wrong.remove(sector, bytes);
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
            .flat_map(|bytes| self.wrong.within(sector, bytes))
            .collect();
        let passing: Vec<Range<u64>> = kept
            .iter()
            .flat_map(|bytes| self.passing.within(sector, bytes))
            .collect();
        let refused: Vec<Range<u64>> = kept
            .iter()
            .flat_map(|bytes| self.refused.within(sector, bytes))
            .collect();
        let latent: Vec<u64> = kept
            .iter()
            .flat_map(|bytes| self.latent_in(bytes))
            .collect();
        self.copy_sector(from, sector);
        self.latent.extend(latent);
        for bytes in kept {
            self.wrong.remove(sector, bytes);
            self.passing.remove(sector, bytes);
            self.refused.remove(sector, bytes);
        }
        for bytes in refused {
            self.refused.add(sector, bytes);
        }
        for bytes in passing {
            self.passing.add(sector, bytes);
        }
        for bytes in spans {
            self.mark_bytes(sector, bytes);
        }
        for bytes in flipped {
            self.wrong.add(sector, bytes);
        }
    }

    /// Take the marks `from` has on `sector`.
    pub(super) fn copy_sector(&mut self, from: &Self, sector: u64) {
        self.clear(sector);
        if from.whole.is_set(as_index(sector)) {
            self.whole.set(as_index(sector));
        }
        for at in from.latent_in(&bytes_of(sector)) {
            self.mark_latent(at);
        }
        if as_index(sector) < self.whole.len() {
            self.spans.copy_sector(&from.spans, sector);
            self.passing.copy_sector(&from.passing, sector);
            self.refused.copy_sector(&from.refused, sector);
            self.wrong.copy_sector(&from.wrong, sector);
        }
    }

    /// Whether `other` has the same marks on `sector`.
    pub(super) fn same_on(&self, other: &Self, sector: u64) -> bool {
        let index = as_index(sector);
        self.whole.is_set(index) == other.whole.is_set(index)
            && (self.latent_in(&bytes_of(sector))).eq(other.latent_in(&bytes_of(sector)))
            && self.spans.0.get(&sector) == other.spans.0.get(&sector)
            && self.passing.0.get(&sector) == other.passing.0.get(&sector)
            && self.refused.0.get(&sector) == other.refused.0.get(&sector)
    }
}

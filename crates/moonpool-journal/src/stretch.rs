//! Stretches: the log of a pair cut in parts of about one size, and how to
//! read the writes of a part back from the hint file.
//!
//! Memory holds the first [`Place`] of each stretch and nothing of the
//! writes in it. [`expand`] gives them back as an open would: from their
//! hint records, or from their entries where a record is damaged. An open
//! stops at a write that lost both. An expand goes past it, to the next one
//! that it can place, and at the latest to the next stretch, because only
//! the caller knows whether anybody still wants the lost write: damage on a
//! dead one must stop nothing.
//!
//! Redpanda keeps one entry for each 32 KiB of a segment in the same way
//! (`storage/segment_index`), and scans the segment from there.

use std::ops::Range;

use moonpool_core::LocalStorageFile;

use crate::format::{
    BLOCK_U64, ENTRY_HEADER_U64, EntryHeader, Ident, RECORD_U64, RECORDS_PER_BLOCK, Slot, align_up,
    usize_of,
};
use crate::io::read_bytes;
use crate::recover::{Files, Found, Hints, Place, Resolved, resolve_slot, slot_in};
use crate::runs::RUN_BYTES;

/// Each entry starts on a multiple of this many bytes of its data file.
const ENTRY_ALIGN: u64 = 8;

/// Where the stretches of one pair start, in order. A stretch ends where the
/// next one starts, and the last one where the pair ends. Each starts on a
/// block of the hint file: at a batch, or inside a large one.
#[derive(Clone, Debug, Default)]
pub(crate) struct Stretches {
    starts: Vec<Place>,
}

impl Stretches {
    /// Note the next batch of the pair, `writes` in order: what each is, and
    /// where its hint record and its entry are. A new stretch starts at a
    /// hint block once the last one holds `size` bytes of the data file.
    pub(crate) fn note(&mut self, writes: impl Iterator<Item = (Ident, u64, u64)>, size: u64) {
        let mut key_at = 0;
        for (ident, hint_at, offset) in writes {
            let mut place = Place {
                batch: ident.batch,
                index: ident.index,
                count: Some(ident.count),
                hint_at,
                offset,
                key_at: None,
            };
            if ident.index == 0 {
                key_at = place.slots_end(ident.count);
            }
            place.key_at = Some(key_at);
            let starts = u64::from(ident.index).is_multiple_of(RECORDS_PER_BLOCK)
                && self
                    .starts
                    .last()
                    .is_none_or(|last| offset - last.offset >= size);
            if starts {
                self.starts.push(place);
            }
            if ident.long_key() {
                key_at += u64::from(ident.key_len);
            }
        }
    }

    /// The number of the stretch that holds the hint record at `hint_at`,
    /// or the first one.
    pub(crate) fn holding(&self, hint_at: u64) -> usize {
        self.starts
            .partition_point(|start| start.hint_at <= hint_at)
            .saturating_sub(1)
    }

    /// Whole stretches from number `from` on: at least one, and as many as
    /// hold `len` bytes of the hint file. `end` is where the pair ends. `None`
    /// past the last stretch.
    pub(crate) fn piece(&self, from: usize, len: u64, end: Place) -> Option<Piece> {
        let first = self.starts.get(from)?;
        let next = self.starts[from + 1..]
            .iter()
            .position(|start| start.hint_at - first.hint_at >= len)
            .map_or(self.starts.len(), |more| from + 1 + more);
        Some(Piece {
            starts: self.starts[from..next].to_vec(),
            end: self.starts.get(next).copied().unwrap_or(end),
            next,
        })
    }
}

/// Some stretches that follow each other.
#[derive(Clone, Debug)]
pub(crate) struct Piece {
    pub starts: Vec<Place>,
    /// Where the last one ends.
    pub end: Place,
    /// The number of the stretch after them.
    pub next: usize,
}

impl Piece {
    /// Each stretch: where it starts and where it ends.
    fn stretches(&self) -> impl Iterator<Item = (Place, Place)> {
        let ends = self.starts.iter().skip(1).chain([&self.end]);
        self.starts.iter().copied().zip(ends.copied())
    }

    /// The bytes of the hint file that name the writes: their hint records
    /// and their long keys. The key area of a batch comes after all its
    /// records, so a stretch that starts or ends inside a batch has its keys
    /// in another place.
    fn hint_ranges(&self) -> Vec<Range<u64>> {
        let mut ranges: Vec<Range<u64>> = Vec::new();
        let mut add = |range: Range<u64>| {
            if range.is_empty() {
                return;
            }
            match ranges.iter_mut().find(|last| last.end == range.start) {
                Some(last) => last.end = range.end,
                None => ranges.push(range),
            }
        };
        for (start, end) in self.stretches() {
            let inside = |place: Place| {
                let known = place.count.zip(place.key_at).filter(|_| place.index > 0);
                known.map(|(count, key_at)| (place.slots_end(count), key_at))
            };
            match (inside(start), inside(end)) {
                (_, Some((slots_end, end_key))) if start.batch == end.batch => {
                    add(start.hint_at..end.hint_at);
                    add(inside(start).map_or(slots_end, |(_, key_at)| key_at)..end_key);
                }
                (from, to) => {
                    if let Some((slots_end, key_at)) = from {
                        add(start.hint_at..slots_end);
                        add(key_at..end.hint_at);
                    } else {
                        add(start.hint_at..end.hint_at);
                    }
                    if let Some((slots_end, end_key)) = to {
                        add(slots_end..end_key);
                    }
                }
            }
        }
        ranges
    }
}

/// What [`expand`] read.
#[derive(Debug, Default)]
pub(crate) struct Expanded {
    /// The writes whose hint record or entry is intact, in order.
    pub writes: Vec<Resolved>,
    /// The bytes read of the hint file.
    pub hint_bytes: u64,
}

/// The writes of `piece` whose hint record or entry is intact.
///
/// Bytes can read wrong once and then right, so the hint file is read again
/// before a write is taken for lost. [`resolve_slot`] does the same for an
/// entry. After a lost write the walk goes on from the next one that it can
/// place ([`resync`]), and at the latest from the next stretch, whose start
/// the journal knows.
pub(crate) async fn expand<F: LocalStorageFile>(
    files: Files<'_, F>,
    piece: &Piece,
    tag: u32,
) -> std::io::Result<Expanded> {
    let ranges = piece.hint_ranges();
    let bytes: u64 = ranges.iter().map(|range| range.end - range.start).sum();
    let mut reads = vec![read_windows(files, &ranges, tag).await?];
    let mut out = Expanded {
        writes: Vec::new(),
        hint_bytes: bytes,
    };
    for (start, end) in piece.stretches() {
        let mut next = Some(start);
        while let Some(place) = next.filter(|place| place.hint_at < end.hint_at) {
            let mut found = None;
            for windows in &reads {
                found = resolve_slot(files, windows, place, None, tag).await?;
                if found.is_some() {
                    break;
                }
            }
            if found.is_none() && reads.len() == 1 {
                reads.push(read_windows(files, &ranges, tag).await?);
                out.hint_bytes += bytes;
                continue;
            }
            next = found
                .as_ref()
                .and_then(|Found { write, .. }| after(&place, &write.ident));
            out.writes.extend(found.map(|found| found.write));
            if next.is_none() {
                next = resync(files, &reads, (place, end), tag).await?;
            }
        }
    }
    Ok(out)
}

async fn read_windows<F: LocalStorageFile>(
    files: Files<'_, F>,
    ranges: &[Range<u64>],
    tag: u32,
) -> std::io::Result<Vec<Hints>> {
    let mut windows = Vec::with_capacity(ranges.len());
    for range in ranges {
        let read = read_bytes(files.hint, range.start, usize_of(range.end - range.start)).await?;
        windows.push(
            Hints::window(range.start, read.to_vec(), tag).with_unreadable(read.unreadable()),
        );
    }
    Ok(windows)
}

/// The place after `place`, which holds the write `ident`: in the same
/// batch, or at the start of the next one. `None` when a lost write hides
/// how long the key area of the batch is.
fn after(place: &Place, ident: &Ident) -> Option<Place> {
    let long = if ident.long_key() {
        u64::from(ident.key_len)
    } else {
        0
    };
    let key_at = place.area_at(ident.count).map(|at| at + long);
    let offset = place.offset + ident.footprint();
    if place.index + 1 < ident.count {
        return Some(Place {
            index: place.index + 1,
            count: Some(ident.count),
            hint_at: place.hint_at + RECORD_U64,
            offset,
            key_at,
            ..*place
        });
    }
    Some(Place {
        batch: place.batch + 1,
        index: 0,
        count: None,
        hint_at: align_up(key_at?, BLOCK_U64),
        offset: align_up(offset, BLOCK_U64),
        key_at: None,
    })
}

/// The next place after `lost` and before `end` that an intact hint record
/// or an intact entry header names, whichever comes first.
///
/// A header does not say where its hint record is. The walk knows that in the
/// batch of `lost`, and in a later one when each batch up to the next known
/// place has one hint block. Else the write is passed.
async fn resync<F: LocalStorageFile>(
    files: Files<'_, F>,
    reads: &[Vec<Hints>],
    (lost, end): (Place, Place),
    tag: u32,
) -> std::io::Result<Option<Place>> {
    let place = |ident: &Ident, hint_at: u64, offset: u64| {
        let place = Place {
            batch: ident.batch,
            index: ident.index,
            count: Some(ident.count),
            hint_at,
            offset,
            key_at: None,
        };
        (follows(&lost, &place) && follows(&place, &end)).then_some(place)
    };
    let record = (lost.hint_at + RECORD_U64..end.hint_at)
        .step_by(usize_of(RECORD_U64))
        .find_map(|at| {
            reads.iter().find_map(|windows| match slot_in(windows, at) {
                Slot::Valid(hint) => place(&hint.ident, at, hint.offset),
                _ => None,
            })
        });
    let known = record.unwrap_or(end);
    let one_block_each =
        (known.batch_start() - lost.batch_start()) / BLOCK_U64 == known.batch - lost.batch;
    let stop = known.offset.min(files.data_len);
    let mut from = lost.offset + ENTRY_ALIGN;
    while from + ENTRY_HEADER_U64 <= stop {
        let len = (stop - from).min(RUN_BYTES);
        let read = read_bytes(files.data, from, usize_of(len)).await?;
        let final_at = len.saturating_sub(ENTRY_HEADER_U64);
        for at in (0..=final_at).step_by(usize_of(ENTRY_ALIGN)) {
            let Some(header) = EntryHeader::decode(&read[usize_of(at)..], tag) else {
                continue;
            };
            let ident = header.ident;
            if ident.batch < lost.batch || (ident.batch > lost.batch && !one_block_each) {
                continue;
            }
            let hint_at = lost.batch_start()
                + (ident.batch - lost.batch) * BLOCK_U64
                + u64::from(ident.index) * RECORD_U64;
            if let Some(place) = place(&ident, hint_at, from + at) {
                return Ok(Some(place));
            }
        }
        from += final_at + ENTRY_ALIGN;
    }
    Ok(record)
}

/// Whether a write at `later` can come after one at `place` in a pair: each
/// batch between them takes at least one hint block. A record that says
/// something else was written here by mistake.
fn follows(place: &Place, later: &Place) -> bool {
    let (Some(from), Some(to)) = (place.checked_start(), later.checked_start()) else {
        return false;
    };
    let blocks = to.checked_sub(from).map(|bytes| bytes / BLOCK_U64);
    let batches = later.batch.checked_sub(place.batch);
    place.offset < later.offset
        && match (batches, blocks) {
            (Some(0), Some(0)) => place.index < later.index,
            (Some(0) | None, _) | (_, None) => false,
            (Some(batches), Some(blocks)) => blocks >= batches,
        }
}

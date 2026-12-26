//! Stretches: the log of a pair cut in parts of about one size, and how to
//! read the writes of a part back from the hint file.
//!
//! Memory holds the first [`Place`] of each stretch and nothing of the
//! writes in it. [`expand`] gives them back as an open would: from their
//! hint records, or from their entries where a record is damaged. An open
//! stops at a write that lost both. An expand goes past it and still finds
//! each other write that has one of them, because only the caller knows
//! whether anybody wants the lost one: damage on a dead write must stop
//! nothing.
//!
//! Redpanda keeps one entry for each 32 KiB of a segment in the same way
//! (`storage/segment_index`), and scans the segment from there.

use std::collections::BTreeMap;
use std::ops::Range;

use moonpool_core::LocalStorageFile;

use crate::format::{
    BLOCK_U64, ENTRY_HEADER_U64, EntryHeader, Hint, Ident, RECORD_U64, RECORDS_PER_BLOCK, Slot,
    align_up, crc, slot_blocks, u64_of, usize_of,
};
use crate::io::read_bytes;
use crate::key::MAX_KEY;
use crate::recover::{EntryRead, Files, Found, Hints, Place, read_entry, resolve_slot, slot_in};
use crate::runs::{RUN_BYTES, Want};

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
                key_at,
            };
            if ident.index == 0 {
                key_at = place.slots_end(ident.count);
            }
            place.key_at = key_at;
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
                let count = place.count.filter(|_| place.index > 0);
                count.map(|count| (place.slots_end(count), place.key_at))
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

/// A write that the files of a pair name: what its entry is, where, and its
/// key.
#[derive(Debug)]
pub(crate) struct Named {
    pub want: Want,
    pub key: Vec<u8>,
}

/// What [`expand`] read.
#[derive(Debug, Default)]
pub(crate) struct Expanded {
    /// In the order of the data file. After a lost write, a copy of an entry
    /// that lies in a wrong place comes too, under that place: the caller
    /// knows where the write that it wants is.
    pub writes: Vec<Named>,
    /// The bytes read of the hint file.
    pub hint_bytes: u64,
}

/// The writes of `piece` whose hint record or entry is intact.
///
/// Bytes can read wrong once and then right, so the hint file is read again
/// before a write is taken for lost. [`resolve_slot`] does the same for an
/// entry. After a lost write, the places of the next ones do not follow from
/// it, so [`salvage`] takes the rest of the stretch.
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
        let mut place = start;
        while place.hint_at < end.hint_at {
            let mut found = None;
            for windows in &reads {
                found = resolve_slot(files, windows, place, None, tag).await?;
                if found.is_some() {
                    break;
                }
            }
            if let Some(Found { write, .. }) = found {
                place = after(&place, &write.ident);
                out.writes.push(Named {
                    want: write.want(),
                    key: write.key,
                });
            } else if reads.len() == 1 {
                reads.push(read_windows(files, &ranges, tag).await?);
                out.hint_bytes += bytes;
            } else {
                let rest = salvage(files, &reads, (place, end), tag).await?;
                out.writes.extend(rest);
                break;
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
/// batch, or at the start of the next one.
fn after(place: &Place, ident: &Ident) -> Place {
    let long = if ident.long_key() {
        u64::from(ident.key_len)
    } else {
        0
    };
    let key_at = place.area_at(ident.count) + long;
    let offset = place.offset + ident.footprint();
    if place.index + 1 < ident.count {
        return Place {
            index: place.index + 1,
            count: Some(ident.count),
            hint_at: place.hint_at + RECORD_U64,
            offset,
            key_at,
            ..*place
        };
    }
    Place {
        batch: place.batch + 1,
        index: 0,
        count: None,
        hint_at: align_up(key_at, BLOCK_U64),
        offset: align_up(offset, BLOCK_U64),
        key_at: 0,
    }
}

/// The writes after the lost one at `lost` and before `end` that any valid
/// hint record or entry header names.
///
/// What a valid record says of its write is true wherever the record lies: a
/// batch number names one batch, and the record holds the offset of the
/// entry. So the records are taken one by one, and no place follows from
/// another. Where they leave a hole, the data file is searched for entry
/// headers. A header does not say its own offset, so one that was written to
/// a wrong place is given under that place.
async fn salvage<F: LocalStorageFile>(
    files: Files<'_, F>,
    reads: &[Vec<Hints>],
    (lost, end): (Place, Place),
    tag: u32,
) -> std::io::Result<Vec<Named>> {
    let between = |ident: &Ident, offset: u64| {
        let at = (ident.batch, ident.index);
        (lost.batch, lost.index) < at
            && at < (end.batch, end.index)
            && (lost.offset + 1..end.offset).contains(&offset)
    };
    let mut writes = BTreeMap::new();
    let mut seen = BTreeMap::new();
    let mut keys = LongKeys::after(&lost);
    for at in (lost.hint_at + RECORD_U64..end.hint_at).step_by(usize_of(RECORD_U64)) {
        for windows in reads {
            let Slot::Valid(hint) = slot_in(windows, at) else {
                continue;
            };
            if !between(&hint.ident, hint.offset) || writes.contains_key(&hint.offset) {
                continue;
            }
            seen.insert((hint.ident.batch, hint.ident.index), hint.ident.count);
            if let Some(key) = keys.key_of(files, reads, (&hint, at), tag).await? {
                let want = Want {
                    offset: hint.offset,
                    ident: hint.ident,
                    entry_crc: hint.entry_crc,
                };
                writes.insert(hint.offset, Named { want, key });
            }
        }
    }
    // One read can come back wrong, so a hole is searched twice.
    for _ in 0..2 {
        if whole(&seen, &lost, &end) {
            break;
        }
        for (offset, header) in headers(files, lost.offset + ENTRY_ALIGN..end.offset, tag).await? {
            if !between(&header.ident, offset) || writes.contains_key(&offset) {
                continue;
            }
            let entry = read_entry(files.data, files.data_len, offset, tag).await?;
            if let EntryRead::Intact(header, key) | EntryRead::HeaderOnly(header, key) = entry
                && between(&header.ident, offset)
            {
                seen.insert((header.ident.batch, header.ident.index), header.ident.count);
                let want = Want {
                    offset,
                    ident: header.ident,
                    entry_crc: header.crc,
                };
                writes.insert(offset, Named { want, key });
            }
        }
    }
    Ok(writes.into_values().collect())
}

/// Whether `seen` (the size of its batch for each write, by batch and index)
/// holds every write after `lost` and before `end`.
fn whole(seen: &BTreeMap<(u64, u16), u16>, lost: &Place, end: &Place) -> bool {
    let next = |(batch, index): (u64, u16), count: u16| {
        if index + 1 < count {
            (batch, index + 1)
        } else {
            (batch + 1, 0)
        }
    };
    let mut in_batch = seen.range((lost.batch, 0)..(lost.batch + 1, 0));
    let count = lost.count.or(in_batch.next().map(|(_, count)| *count));
    let Some(count) = count else {
        return false;
    };
    let mut wanted = next((lost.batch, lost.index), count);
    for (at, count) in seen {
        if *at != wanted {
            return false;
        }
        wanted = next(wanted, *count);
    }
    wanted == (end.batch, end.index)
}

/// The valid entry headers in `range` of the data file, with their offsets.
async fn headers<F: LocalStorageFile>(
    files: Files<'_, F>,
    range: Range<u64>,
    tag: u32,
) -> std::io::Result<Vec<(u64, EntryHeader)>> {
    let mut found = Vec::new();
    let stop = range.end.min(files.data_len);
    let mut from = range.start;
    while from + ENTRY_HEADER_U64 <= stop {
        let len = (stop - from).min(RUN_BYTES);
        let read = read_bytes(files.data, from, usize_of(len)).await?;
        let mut at = 0;
        while at + ENTRY_HEADER_U64 <= len {
            if let Some(header) = EntryHeader::decode(&read[usize_of(at)..], tag) {
                found.push((from + at, header));
            }
            at += ENTRY_ALIGN;
        }
        from += at;
    }
    Ok(found)
}

/// Finds the long keys of writes that come after a lost one: the lost write
/// may have had a long key too, so where the next ones start in the key area
/// of its batch is not known.
struct LongKeys {
    /// In this batch, no key that is still to find starts before this offset
    /// of the hint file.
    batch: u64,
    from: u64,
}

impl LongKeys {
    fn after(lost: &Place) -> Self {
        Self {
            batch: lost.batch,
            from: lost.key_at,
        }
    }

    /// The key of the write that `hint` names, a valid record at `at`: its
    /// own bytes, or the copy in the key area right after the last key, or
    /// the one in the entry, or a copy anywhere in the key area.
    async fn key_of<F: LocalStorageFile>(
        &mut self,
        files: Files<'_, F>,
        reads: &[Vec<Hints>],
        (hint, at): (&Hint, u64),
        tag: u32,
    ) -> std::io::Result<Option<Vec<u8>>> {
        if let Some(key) = hint.inline_key() {
            return Ok(Some(key.to_vec()));
        }
        // Where the record would put the start of its batch. When the record
        // lies in a wrong place, no key there matches its CRC.
        let into = u64::from(hint.ident.index) * RECORD_U64;
        let area = at
            .checked_sub(into)
            .map(|start| start + slot_blocks(hint.ident.count) * BLOCK_U64);
        if let Some(area) = area
            && hint.ident.batch != self.batch
        {
            (self.batch, self.from) = (hint.ident.batch, area);
        }
        let from = area.map(|area| area.max(self.from));
        let len = u64::from(hint.ident.key_len);
        let copy_at = |windows: &[Hints], start: u64| {
            let range = start..start + len;
            let bytes = windows.iter().find_map(|w| w.bytes_at(range.clone()))?;
            (crc(bytes) == hint.ident.key_crc).then(|| bytes.to_vec())
        };
        if let Some(from) = from
            && let Some(key) = reads.iter().find_map(|windows| copy_at(windows, from))
        {
            self.from = from + len;
            return Ok(Some(key));
        }
        let entry = read_entry(files.data, files.data_len, hint.offset, tag).await?;
        if let EntryRead::Intact(header, key) | EntryRead::HeaderOnly(header, key) = entry
            && header.crc == hint.entry_crc
        {
            return Ok(Some(key));
        }
        let Some(from) = from else {
            return Ok(None);
        };
        for windows in reads {
            let end = windows.iter().map(Hints::end).max().unwrap_or(0);
            // Each write of the batch before this one has one key at most.
            let furthest = from + into / RECORD_U64 * u64_of(MAX_KEY) + len;
            let end = end.min(furthest);
            for start in (from + 1)..=end.saturating_sub(len) {
                if let Some(key) = copy_at(windows, start) {
                    self.from = start + len;
                    return Ok(Some(key));
                }
            }
        }
        Ok(None)
    }
}

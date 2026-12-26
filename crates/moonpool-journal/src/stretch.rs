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
use std::ops::{Range, RangeInclusive};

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
    let between = |ident: &Ident| {
        let at = (ident.batch, ident.index);
        (lost.batch, lost.index) < at && at < (end.batch, end.index)
    };
    // By offset, and by the CRC of the entry header: an entry that was written
    // over another one does not hide what the record of that one says.
    let mut writes = BTreeMap::new();
    let mut idents = BTreeMap::new();
    let mut long = Vec::new();
    for at in (lost.hint_at + RECORD_U64..end.hint_at).step_by(usize_of(RECORD_U64)) {
        for windows in reads {
            let Slot::Valid(hint) = slot_in(windows, at) else {
                continue;
            };
            if !between(&hint.ident) {
                continue;
            }
            idents.insert((hint.ident.batch, hint.ident.index), hint.ident);
            if let Some(key) = hint.inline_key() {
                writes.insert((hint.offset, hint.entry_crc), named(&hint, key.to_vec()));
            } else {
                long.push((hint, at));
            }
        }
    }
    if !whole(&idents, &lost, &end) {
        // One read can come back wrong, and a hole can be a write that is
        // gone, so the search never knows that it is done: it always runs
        // twice.
        for _ in 0..2 {
            let range = lost.offset + ENTRY_ALIGN..end.offset;
            for (offset, header) in headers(files, range, tag).await? {
                if !between(&header.ident) || writes.contains_key(&(offset, header.crc)) {
                    continue;
                }
                if let Some(key) = entry_key(files, (offset, header.crc), tag).await? {
                    idents.insert((header.ident.batch, header.ident.index), header.ident);
                    let want = Want {
                        offset,
                        ident: header.ident,
                        entry_crc: header.crc,
                    };
                    writes.insert((offset, header.crc), Named { want, key });
                }
            }
        }
    }
    long.retain(|(hint, _)| !writes.contains_key(&(hint.offset, hint.entry_crc)));
    let mut wanted = Vec::new();
    for (hint, at) in long {
        if let Some(places) = key_places(&idents, (&lost, &end), (&hint, at)) {
            wanted.push((hint, places));
        } else if let Some(key) = entry_key(files, (hint.offset, hint.entry_crc), tag).await? {
            writes.insert((hint.offset, hint.entry_crc), named(&hint, key));
        }
    }
    for (hint, key) in find_keys(reads, wanted) {
        let key = match key {
            Some(key) => Some(key),
            None => entry_key(files, (hint.offset, hint.entry_crc), tag).await?,
        };
        if let Some(key) = key {
            writes.insert((hint.offset, hint.entry_crc), named(&hint, key));
        }
    }
    Ok(writes.into_values().collect())
}

/// The write that `hint` names, under `key`.
fn named(hint: &Hint, key: Vec<u8>) -> Named {
    let want = Want {
        offset: hint.offset,
        ident: hint.ident,
        entry_crc: hint.entry_crc,
    };
    Named { want, key }
}

/// The key in the entry at `offset`, when that entry has an intact header
/// with this CRC.
async fn entry_key<F: LocalStorageFile>(
    files: Files<'_, F>,
    (offset, header_crc): (u64, u32),
    tag: u32,
) -> std::io::Result<Option<Vec<u8>>> {
    let entry = read_entry(files.data, files.data_len, offset, tag).await?;
    Ok(match entry {
        EntryRead::Intact(header, key) | EntryRead::HeaderOnly(header, key) => {
            (header.crc == header_crc).then_some(key)
        }
        EntryRead::Damaged => None,
    })
}

/// Where the long key of the write that `hint` names can start in the key
/// area of its batch; `hint` is the record at `at`. The keys lie in the order
/// of the writes, so one place, but for the writes before it that nothing
/// names (they are not in `idents`): each may have had a long key. All lie
/// before `end`. `None` when no batch can have its record there: it lies in a
/// wrong place.
fn key_places(
    idents: &BTreeMap<(u64, u16), Ident>,
    (lost, end): (&Place, &Place),
    (hint, at): (&Hint, u64),
) -> Option<RangeInclusive<u64>> {
    let Ident {
        batch,
        index,
        count,
        ..
    } = hint.ident;
    let (from, area) = if batch == lost.batch {
        (lost.index, lost.area_at(count))
    } else {
        let start = at.checked_sub(u64::from(index) * RECORD_U64)?;
        (0, start + slot_blocks(count) * BLOCK_U64)
    };
    let before = || idents.range((batch, from)..(batch, index));
    let known: u64 = before()
        .filter(|(_, ident)| ident.long_key())
        .map(|(_, ident)| u64::from(ident.key_len))
        .sum();
    let unknown = u64::from(index - from) - u64_of(before().count());
    let first = area + known;
    let widest = first + unknown * u64_of(MAX_KEY);
    let stop = if batch == end.batch {
        end.key_at
    } else {
        end.hint_at - u64::from(end.index) * RECORD_U64
    };
    Some(first..=widest.min(stop.saturating_sub(u64::from(hint.ident.key_len))))
}

/// The key of each of `wanted`: the first bytes that match its CRC among the
/// places where it can start.
///
/// The keys of one length are looked for together, so many lost writes cost
/// one pass over the key area for each length, not one for each key.
fn find_keys(
    reads: &[Vec<Hints>],
    wanted: Vec<(Hint, RangeInclusive<u64>)>,
) -> Vec<(Hint, Option<Vec<u8>>)> {
    let mut by_len: BTreeMap<u16, Vec<usize>> = BTreeMap::new();
    for (index, (hint, _)) in wanted.iter().enumerate() {
        by_len.entry(hint.ident.key_len).or_default().push(index);
    }
    let low = |sum: u32| usize::from(sum.to_le_bytes()[0]);
    let mut keys = vec![None; wanted.len()];
    for (len, indexes) in by_len {
        let len = u64::from(len);
        let places = indexes.iter().map(|index| &wanted[*index].1);
        let first = places.clone().map(|places| *places.start()).min();
        let last = places.map(|places| *places.end()).max();
        let (Some(first), Some(last)) = (first, last) else {
            continue;
        };
        // By the low byte of their CRC, so a place meets few of them.
        let mut by_low = vec![Vec::new(); 256];
        for index in indexes {
            by_low[low(wanted[index].0.ident.key_crc)].push(index);
        }
        for window in reads.iter().flatten() {
            let first = first.max(window.start());
            let last = last.min(window.end().saturating_sub(len));
            if first > last {
                continue;
            }
            for (at, sum) in Crcs::new(window.span(first..last + len), usize_of(len)) {
                let at = first + u64_of(at);
                for index in &by_low[low(sum)] {
                    let (hint, places) = &wanted[*index];
                    if keys[*index].is_none() && hint.ident.key_crc == sum && places.contains(&at) {
                        keys[*index] = window.bytes_at(at..at + len).map(<[u8]>::to_vec);
                    }
                }
            }
        }
    }
    let hints = wanted.into_iter().map(|(hint, _)| hint);
    hints.zip(keys).collect()
}

/// The CRC of each `len` bytes in a row of some bytes, and where they start,
/// from the first on.
///
/// Each follows from the one before it, so all of them cost the length of the
/// bytes, not that times `len`. Apart from `zeros`, a CRC of a fixed length is
/// the exclusive or of what each of its bits adds, so a byte leaves the sum as
/// it entered it.
struct Crcs<'a> {
    bytes: &'a [u8],
    len: usize,
    /// Where the next `len` bytes start.
    at: usize,
    /// The CRC of the bytes at `at`, without `zeros`.
    sum: u32,
    /// The CRC of `len` zeros.
    zeros: u32,
    /// What each value of a byte adds as the last byte, and as the one before
    /// the first.
    enters: [u32; 256],
    leaves: [u32; 256],
}

impl<'a> Crcs<'a> {
    /// `bytes` holds `len` bytes or more.
    fn new(bytes: &'a [u8], len: usize) -> Self {
        let zeros = crc(&vec![0; len]);
        Self {
            bytes,
            len,
            at: 0,
            sum: crc(&bytes[..len]) ^ zeros,
            zeros,
            enters: byte_sums(0),
            leaves: byte_sums(len),
        }
    }
}

impl Iterator for Crcs<'_> {
    type Item = (usize, u32);

    fn next(&mut self) -> Option<(usize, u32)> {
        if self.at + self.len > self.bytes.len() {
            return None;
        }
        let found = (self.at, self.sum ^ self.zeros);
        if let Some(next) = self.bytes.get(self.at + self.len) {
            let [low, ..] = self.sum.to_le_bytes();
            self.sum = (self.sum >> 8)
                ^ self.enters[usize::from(low ^ next)]
                ^ self.leaves[usize::from(self.bytes[self.at])];
        }
        self.at += 1;
        Some(found)
    }
}

/// What each value of a byte adds to a CRC when `after` bytes follow it.
fn byte_sums(after: usize) -> [u32; 256] {
    let mut bytes = vec![0; after + 1];
    let zeros = crc(&bytes);
    let mut sums = [0; 256];
    for bit in 0..8 {
        bytes[0] = 1 << bit;
        let sum = crc(&bytes) ^ zeros;
        for low in 0..1 << bit {
            sums[(1 << bit) + low] = sum ^ sums[low];
        }
    }
    sums
}

/// Whether `seen` (writes by batch and index) holds every write after `lost` and before `end`.
fn whole(seen: &BTreeMap<(u64, u16), Ident>, lost: &Place, end: &Place) -> bool {
    let next = |(batch, index): (u64, u16), count: u16| {
        if index + 1 < count {
            (batch, index + 1)
        } else {
            (batch + 1, 0)
        }
    };
    let mut in_batch = seen.range((lost.batch, 0)..(lost.batch + 1, 0));
    let count = lost.count.or(in_batch.next().map(|(_, ident)| ident.count));
    let Some(count) = count else {
        return false;
    };
    let mut wanted = next((lost.batch, lost.index), count);
    for (at, ident) in seen {
        if *at != wanted {
            return false;
        }
        wanted = next(wanted, ident.count);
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

#[cfg(test)]
mod tests {
    use super::Crcs;
    use crate::format::crc;

    #[test]
    fn the_crc_of_each_part_is_the_one_of_its_bytes() {
        let bytes: Vec<u8> = (0..=250)
            .cycle()
            .map(|at: u8| at ^ (at >> 3))
            .take(1200)
            .collect();
        for len in [1, 57, 300, 1200] {
            let wanted: Vec<_> = bytes.windows(len).map(crc).enumerate().collect();
            assert_eq!(Crcs::new(&bytes, len).collect::<Vec<_>>(), wanted, "{len}");
        }
    }
}

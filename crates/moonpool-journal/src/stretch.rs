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

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use moonpool_assertions::reachable;
use moonpool_core::LocalStorageFile;

use crate::format::{
    BLOCK, BLOCK_U64, ENTRY_HEADER_U64, EntryHeader, Hint, Ident, RECORD_U64, RECORDS_PER_BLOCK,
    Slot, align_up, crc, u64_of, usize_of,
};
use crate::io::read_bytes;
use crate::recover::{
    EntryRead, Files, Found, Hints, Place, named_by_hint, read_entry, resolve_slot, slot_in,
};
use crate::runs::{RUN_BYTES, RUN_GAP, Want};

/// Each entry starts on a multiple of this many bytes of its data file.
const ENTRY_ALIGN: u64 = 8;

/// Where the stretches of one pair start, in order. A stretch ends where the
/// next one starts, and the last one where the pair ends. Each starts on a
/// block of the hint file: at a batch, or inside a large one.
#[derive(Clone, Debug, Default)]
pub(crate) struct Stretches {
    starts: Vec<Place>,
    /// Where the next long key of the last batch goes.
    key_at: u64,
}

impl Stretches {
    /// Note the next write of the pair: what it is, and where its hint record
    /// and its entry are. A new stretch starts at a hint block once the last
    /// one holds `size` bytes of the data file. Returns the number of the
    /// stretch that holds the write.
    pub(crate) fn note(
        &mut self,
        ident: &Ident,
        (hint_at, offset): (u64, u64),
        size: u64,
    ) -> usize {
        let mut place = Place {
            batch: ident.batch,
            index: ident.index,
            count: Some(ident.count),
            hint_at,
            offset,
            key_at: self.key_at,
        };
        if ident.index == 0 {
            place.key_at = place.slots_end(ident.count);
        }
        self.key_at = place.key_at;
        if ident.long_key() {
            self.key_at += u64::from(ident.key_len);
        }
        let full = |last: &Place| offset - last.offset >= size;
        if u64::from(ident.index).is_multiple_of(RECORDS_PER_BLOCK)
            && self.starts.last().is_none_or(full)
        {
            self.starts.push(place);
        }
        self.starts.len() - 1
    }

    /// The number of the stretch that holds the write `ident`.
    pub(crate) fn of(&self, ident: &Ident) -> usize {
        let at = (ident.batch, ident.index);
        self.starts
            .partition_point(|start| (start.batch, start.index) <= at)
            .saturating_sub(1)
    }

    /// The number of the stretch that holds the hint record at `hint_at`,
    /// or the first one.
    pub(crate) fn holding(&self, hint_at: u64) -> usize {
        self.starts
            .partition_point(|start| start.hint_at <= hint_at)
            .saturating_sub(1)
    }

    /// Where stretch number `at` starts.
    pub(crate) fn start(&self, at: usize) -> Place {
        self.starts[at]
    }

    /// How many stretches there are.
    pub(crate) fn len(&self) -> usize {
        self.starts.len()
    }

    /// Where stretch number `at` starts and ends. `end` is where the pair ends.
    pub(crate) fn bounds(&self, at: usize, end: Place) -> (Place, Place) {
        (
            self.starts[at],
            self.starts.get(at + 1).copied().unwrap_or(end),
        )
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
    pub(crate) fn stretches(&self) -> Vec<(Place, Place)> {
        let ends = self.starts.iter().skip(1).chain([&self.end]);
        self.starts.iter().copied().zip(ends.copied()).collect()
    }
}

/// The bytes of the hint file that name the writes of `stretches` (each from
/// its start to its end): their hint records
/// and their long keys. The key area of a batch comes after all its
/// records, so a stretch that starts or ends inside a batch has its keys
/// in another place.
fn hint_ranges(stretches: &[(Place, Place)]) -> Vec<Range<u64>> {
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
    for &(start, end) in stretches {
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

/// `ranges` as the reads that take them: a gap of [`RUN_GAP`] bytes or fewer
/// between two of them is read through, as one between two entries. The log of
/// several families of keys puts the hint records of one family a block apart.
fn hint_reads(mut ranges: Vec<Range<u64>>) -> Vec<Range<u64>> {
    ranges.sort_by_key(|range| range.start);
    let mut reads: Vec<Range<u64>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match reads.last_mut() {
            Some(last) if range.start <= last.end + RUN_GAP => last.end = last.end.max(range.end),
            _ => reads.push(range),
        }
    }
    reads
}

/// A write that the files of a pair name: what its entry is, where, and its
/// key.
#[derive(Debug)]
pub(crate) struct Named {
    pub want: Want,
    /// Where its hint record is, when that follows from what was read: not
    /// for a write after a lost one that only its entry names.
    pub hint_at: Option<u64>,
    /// Whether its entry was read, and all of it is intact.
    pub whole: bool,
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

/// The writes of `stretches` (each from its start to its end, in the order of
/// the file) whose hint record or entry is intact. What a read takes between two
/// of them is not looked at.
///
/// Bytes can read wrong once and then right, so the hint file is read again
/// before a hint record or a long key is taken for damaged. Its write then
/// comes from its entry, with disk calls for each entry, and one wrong block
/// names many of them. After a lost write, the places of the next ones do not
/// follow from it, so [`salvage`] takes the rest of the stretch.
pub(crate) async fn expand<F: LocalStorageFile>(
    files: Files<'_, F>,
    stretches: &[(Place, Place)],
    tag: u32,
) -> std::io::Result<Expanded> {
    let needed = hint_ranges(stretches);
    let ranges = hint_reads(needed.clone());
    let bytes: u64 = ranges.iter().map(|range| range.end - range.start).sum();
    let mut first = read_bytes_of(files, &ranges).await?;
    wrong_once(&mut first, &needed);
    let mut reads = vec![windows_of(first, tag)];
    let mut out = Expanded {
        writes: Vec::new(),
        hint_bytes: bytes,
    };
    for &(start, end) in stretches {
        let mut place = start;
        while place.hint_at < end.hint_at {
            let mut found = named_by_hint(files, &reads[0], place).await?;
            if found.is_none() {
                if reads.len() == 1 {
                    reads.push(windows_of(read_bytes_of(files, &ranges).await?, tag));
                    out.hint_bytes += bytes;
                }
                found = named_by_hint(files, &reads[1], place).await?;
                if found.is_some() {
                    reachable!("journal: an expand read a hint record wrong once, then right");
                }
            }
            if found.is_none() {
                for windows in &reads {
                    let entry = resolve_slot(files, windows, place, None, tag).await?;
                    if let Some(Found { write, .. }) = entry {
                        reachable!("journal: an expand rebuilt a hint record from its entry");
                        found = Some(write);
                        break;
                    }
                }
            }
            if let Some(write) = found {
                place = after(&place, &write.ident);
                out.writes.push(Named {
                    want: write.want(),
                    hint_at: Some(write.hint_at),
                    whole: false,
                    key: write.key,
                });
            } else {
                let rest = salvage(files, &reads, (place, end), tag).await?;
                out.writes.extend(rest);
                break;
            }
        }
    }
    Ok(out)
}

/// The bytes of one range of a hint file: where they start, the bytes, and
/// the ranges in them that the medium failed to read.
type HintBytes = (u64, Vec<u8>, Vec<Range<usize>>);

async fn read_bytes_of<F: LocalStorageFile>(
    files: Files<'_, F>,
    ranges: &[Range<u64>],
) -> std::io::Result<Vec<HintBytes>> {
    let mut out = Vec::with_capacity(ranges.len());
    for range in ranges {
        let read = read_bytes(files.hint, range.start, usize_of(range.end - range.start)).await?;
        out.push((range.start, read.to_vec(), read.unreadable().to_vec()));
    }
    Ok(out)
}

fn windows_of(read: Vec<HintBytes>, tag: u32) -> Vec<Hints> {
    let windows = read.into_iter();
    windows
        .map(|(start, bytes, unreadable)| {
            if !unreadable.is_empty() {
                reachable!("journal: an expand met a read error in a hint file");
            }
            Hints::window(start, bytes, tag).with_unreadable(&unreadable)
        })
        .collect()
}

/// In a simulation, now and then: one block of the first read comes back
/// wrong or not at all, as from a bus that fails once. The disk is right, and
/// so is the second read, so no answer of the journal may change. The block is
/// one of the ranges `needed`: nobody looks at the other ones.
fn wrong_once(read: &mut [HintBytes], needed: &[Range<u64>]) {
    let mut blocks = needed.iter().flat_map(|range| range.clone().step_by(BLOCK));
    let count = blocks.clone().count();
    let Some(at) = moonpool_buggify::buggify_pick!(0.05, count * 2) else {
        return;
    };
    let block = blocks.nth(at / 2).expect("the pick is one of the blocks");
    let of = |(start, bytes, _): &&mut HintBytes| {
        (*start..*start + u64_of(bytes.len())).contains(&block)
    };
    let (start, bytes, unreadable) = read.iter_mut().find(of).expect("a read takes each range");
    let from = usize_of(block - *start);
    let range = from..bytes.len().min(from + BLOCK);
    if at % 2 == 0 {
        bytes[range.clone()].fill(0);
        unreadable.push(range);
    } else {
        bytes[range].iter_mut().for_each(|byte| *byte ^= 0x5A);
    }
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
/// another. The data file is searched for entry headers too. A header does not
/// say its own offset, so one that was written to a wrong place is given under
/// that place.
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
    let mut long = BTreeMap::new();
    for at in (lost.hint_at + RECORD_U64..end.hint_at).step_by(usize_of(RECORD_U64)) {
        for windows in reads {
            let Slot::Valid(hint) = slot_in(windows, at) else {
                continue;
            };
            if !between(&hint.ident) {
                continue;
            }
            if let Some(key) = hint.inline_key() {
                writes.insert(
                    (hint.offset, hint.entry_crc),
                    named((&hint, at), key.to_vec()),
                );
            } else {
                long.insert((hint.offset, hint.entry_crc), (hint, at));
            }
        }
    }
    // One read can come back wrong, and a hole can be a write that is gone, so
    // the search never knows that it is done: it always runs twice.
    for _ in 0..2 {
        let range = lost.offset + ENTRY_ALIGN..end.offset;
        for (offset, header) in headers(files, range, tag).await? {
            if !between(&header.ident) || writes.contains_key(&(offset, header.crc)) {
                continue;
            }
            let read = read_entry(files.data, files.data_len, offset, tag).await?;
            let whole = matches!(read, EntryRead::Intact(..));
            if let EntryRead::Intact(header, key) | EntryRead::HeaderOnly(header, key) = read {
                let want = Want {
                    offset,
                    ident: header.ident,
                    entry_crc: header.crc,
                };
                writes.insert(
                    (offset, header.crc),
                    Named {
                        want,
                        hint_at: None,
                        whole,
                        key,
                    },
                );
            }
        }
    }
    long.retain(|at, _| !writes.contains_key(at));
    let found = find_keys(
        reads,
        &hint_ranges(&[(lost, end)]),
        &long.into_values().collect::<Vec<_>>(),
    );
    let mut writes: Vec<Named> = writes.into_values().chain(found).collect();
    writes.sort_by_key(|write| write.want.offset);
    Ok(writes)
}

/// The write that `hint` names, under `key`; the record is at `at`. A record in
/// another place of its block than its index says is in a wrong place.
fn named((hint, at): (&Hint, u64), key: Vec<u8>) -> Named {
    let index = u64::from(hint.ident.index);
    let in_place = (at / RECORD_U64) % RECORDS_PER_BLOCK == index % RECORDS_PER_BLOCK;
    let want = Want {
        offset: hint.offset,
        ident: hint.ident,
        entry_crc: hint.entry_crc,
    };
    Named {
        want,
        hint_at: in_place.then_some(at),
        whole: false,
        key,
    }
}

/// The writes that `long` names, under each key in `ranges` of the bytes read
/// that has their CRC. Where a key lies does not follow from the record alone, and other
/// bytes can have the same CRC, so one write can come under several keys: the
/// caller knows the key of the one it wants.
///
/// The keys of one length are looked for together, so many writes cost one
/// pass over the bytes for each length, not one for each key.
fn find_keys(reads: &[Vec<Hints>], ranges: &[Range<u64>], long: &[(Hint, u64)]) -> Vec<Named> {
    let mut by_len: BTreeMap<u16, Vec<usize>> = BTreeMap::new();
    for (index, (hint, _)) in long.iter().enumerate() {
        by_len.entry(hint.ident.key_len).or_default().push(index);
    }
    let low = |sum: u32| usize::from(sum.to_le_bytes()[0]);
    let mut keys = vec![BTreeSet::new(); long.len()];
    for (len, indexes) in by_len {
        let len = u64::from(len);
        // By the low byte of their CRC, so a place meets few of them.
        let mut by_low = vec![Vec::new(); 256];
        for index in indexes {
            by_low[low(long[index].0.ident.key_crc)].push(index);
        }
        let windows = reads.iter().flatten();
        let parts = windows.flat_map(|window| ranges.iter().map(move |range| (window, range)));
        for (window, range) in parts {
            let start = range.start.max(window.start());
            let end = range.end.min(window.end());
            if end.saturating_sub(start) < len {
                continue;
            }
            for (at, sum) in Crcs::new(window.span(start..end), usize_of(len)) {
                let at = start + u64_of(at);
                for index in &by_low[low(sum)] {
                    if long[*index].0.ident.key_crc == sum {
                        keys[*index].extend(window.bytes_at(at..at + len));
                    }
                }
            }
        }
    }
    let each = long.iter().zip(keys);
    each.flat_map(|((hint, at), keys)| keys.into_iter().map(|key| named((hint, *at), key.to_vec())))
        .collect()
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

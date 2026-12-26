//! Stretches: the log of a pair cut in parts of about one size, and how to
//! read the writes of a part back from the hint file.
//!
//! Memory holds the first [`Place`] of each stretch and nothing of the
//! writes in it. [`expand`] gives them back as an open would: from their
//! hint records, or from their entries where a record is damaged. An open
//! stops at a write that lost both. An expand goes past it, to the next
//! record that is intact, because only the caller knows whether anybody
//! still wants the lost write: damage on a dead one must stop nothing.
//!
//! Redpanda keeps one entry for each 32 KiB of a segment in the same way
//! (`storage/segment_index`), and scans the segment from there.

use std::ops::Range;

use moonpool_core::LocalStorageFile;

use crate::format::{BLOCK_U64, Ident, RECORD_U64, RECORDS_PER_BLOCK, Slot, align_up, usize_of};
use crate::io::read_bytes;
use crate::recover::{Files, Found, Hints, Place, Resolved, resolve_slot};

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
    /// hold `len` bytes of a hint file that ends at `end`. Where they start,
    /// where they end in the hint file, and the number of the next one.
    /// `None` past the last one.
    pub(crate) fn piece(&self, from: usize, len: u64, end: u64) -> Option<(Place, u64, usize)> {
        let first = *self.starts.get(from)?;
        let next = self.starts[from + 1..]
            .iter()
            .position(|start| start.hint_at - first.hint_at >= len)
            .map_or(self.starts.len(), |more| from + 1 + more);
        let to = self.starts.get(next).map_or(end, |start| start.hint_at);
        Some((first, to, next))
    }
}

/// Which records of a hint file a walk may go on from, past a lost write.
#[derive(Clone, Debug)]
pub(crate) struct Bounds {
    /// Where the walk ends in the hint file, on a block.
    pub hint_end: u64,
    /// The batches of the pair: a valid record of another one was written
    /// here by mistake.
    pub batches: Range<u64>,
}

/// The writes from `start` to the end of `bounds` whose hint record or entry
/// is intact, in order.
///
/// Bytes can read wrong once and then right, so the hint file is read again
/// before a write is taken for lost. [`resolve_slot`] does the same for an
/// entry.
pub(crate) async fn expand<F: LocalStorageFile>(
    files: Files<'_, F>,
    start: Place,
    bounds: &Bounds,
    tag: u32,
) -> std::io::Result<Vec<Resolved>> {
    let mut hints = read_hints(files, start.hint_at..bounds.hint_end, tag).await?;
    let mut read_again = false;
    let mut writes = Vec::new();
    let mut next = Some(start);
    while let Some(place) = next.filter(|place| place.hint_at < bounds.hint_end) {
        if let Some(Found { write, .. }) = resolve_slot(files, &hints, place, None, tag).await? {
            next = after(&place, &write.ident)
                .or_else(|| next_intact(&hints, place.hint_at + RECORD_U64, bounds));
            writes.push(write);
        } else if read_again {
            next = next_intact(&hints, place.hint_at + RECORD_U64, bounds);
        } else {
            let again = read_hints(files, start.hint_at..bounds.hint_end, tag).await?;
            hints.mend(&again);
            read_again = true;
        }
    }
    Ok(writes)
}

async fn read_hints<F: LocalStorageFile>(
    files: Files<'_, F>,
    range: Range<u64>,
    tag: u32,
) -> std::io::Result<Hints> {
    let read = read_bytes(files.hint, range.start, usize_of(range.end - range.start)).await?;
    Ok(Hints::window(range.start, read.to_vec(), tag).with_unreadable(read.unreadable()))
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

/// The place of the first valid record at `from` or later that is where a
/// record of its batch and its index can be.
fn next_intact(hints: &Hints, from: u64, bounds: &Bounds) -> Option<Place> {
    (from..bounds.hint_end)
        .step_by(usize_of(RECORD_U64))
        .find_map(|hint_at| {
            let Slot::Valid(hint) = hints.slot(hint_at) else {
                return None;
            };
            let ident = hint.ident;
            let before = u64::from(ident.index) * RECORD_U64;
            let placed = bounds.batches.contains(&ident.batch)
                && hint_at >= before
                && (hint_at - before).is_multiple_of(BLOCK_U64);
            placed.then_some(Place {
                batch: ident.batch,
                index: ident.index,
                count: Some(ident.count),
                hint_at,
                offset: hint.offset,
                key_at: None,
            })
        })
}

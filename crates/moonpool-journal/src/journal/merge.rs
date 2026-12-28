//! Merge: copy the live entries of the oldest pairs forward and delete those
//! pairs. Bitcask's `bitcask:merge/3` (`merge1/4`, `merge_files/1`,
//! `merge_single_entry/6`, `out_of_date/8`, `inner_merge_write/6`) with a
//! prefix of the readable files as input.
//!
//! Bitcask folds each input data file from its start, every entry, dead
//! ones too, and asks the keydir of each whether it still points there
//! (`out_of_date/8`: same file, same offset). Here the merge goes through
//! the input pair stretch by stretch ([`stretch`](crate::stretch)), reads
//! back the writes of each from the 128-byte hint records, and asks the
//! keydir the same question of each write. A cursor survives between calls,
//! so a call costs the stretches it passes, not the size of the keydir. The
//! merge reads only the entries it copies, in runs of entries that sit close
//! together ([`runs`](crate::runs)), and it stops reading the hint file once
//! it has met every live key the pair holds (the keydir counts them).
//!
//! A hint record can be damaged, or a block of the hint file can fail to
//! read: the write then comes from its entry, as at an open. A write whose
//! hint record and entry are both damaged stops nothing when no key points
//! at it. When a pair ends and a live key was not met, both copies of what
//! that key was are gone, and the merge answers
//! [`CommitError::DoubleFault`], as the next open would. The key of a live
//! write can also lie in the key area for another write of it. When the merge
//! finds that one after a lost write, it knows all but the payload, and reports
//! the entry as damaged ([`Merge::damaged`]). A live entry that
//! is known damaged ([`Journal::damaged`]) needs no hint record: the keydir
//! knows what it was, and each call reports it until the caller writes it
//! again or clears it. Bitcask's fold skips a file whose fold fails
//! (`merge_files/1` logs "skipping file"), and the file stays.
//!
//! The copies of one call go into their batch in key order, so keys that
//! were written out of order lie in order after a merge. The largest copy
//! goes first: the last one of a batch owns the zeros after it, and damage
//! there costs a simulation what that copy holds, which is most for a
//! snapshot of many records.
//!
//! Bitcask writes into separate merge files while the writer goes on; here
//! one owner does both, so the copies are an ordinary batch in the active
//! pair: whole or absent after a crash, and the chain of pairs stays one
//! line. A tombstone is never copied: the input is always the oldest pairs,
//! so nothing older is left for it to hide (bitcask drops a tombstone in a
//! `prefix` or `full` merge for the same reason). A damaged entry is never
//! skipped as bitcask's fold does: it is reported, and its pair stays until
//! the caller writes the key again or clears it.
//!
//! A copy keeps the payload CRC of its original entry, the one the read
//! checked (`Batch::copy`). Bitcask's `inner_merge_write/6` hands the
//! value to `bitcask_fileops:write/4`, which computes a new CRC over it, so
//! a bit that flips in memory between the fold's check and the write gets
//! a valid checksum. Here the commit computes the CRC of the bytes it is
//! about to write and refuses the batch when it differs from the carried
//! one ([`CommitError::CopyChanged`]); the header then holds the carried
//! value, so a flip after that check is found by the next read. That last
//! window is detected, not closed: the same commit lets the original's
//! pair go, so such a copy reads as damaged and comes back from a peer.

use std::collections::BTreeSet;
use std::num::NonZeroU64;
use std::ops::Range;

use super::Journal;
use super::keydir::{Located, Spot, entries_of, key_of};
use crate::batch::{Batch, Write};
use crate::format::{BLOCK_U64, FileHeader, Id, MAX_BATCH_RECORDS, MAX_OFFSET, RECORD_U64};
use crate::io::{blocks_held, is_full};
use crate::key::Key;
use crate::runs::{RUN_BYTES, Run, Want, plan, read_run};
use crate::stretch::{Expanded, Named};
use crate::{CommitError, Durable};
use moonpool_core::LocalStorageProvider;

/// Where the next merge goes on in the oldest pair that still holds a live
/// key: in the stretch of the hint record at `hint_off`. Every live key
/// before it is known damaged.
#[derive(Clone, Copy, Debug)]
pub(super) struct Cursor {
    pair: u64,
    hint_off: u64,
}

/// What one [`Journal::merge`] call did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merge<K = u64> {
    /// Live entries copied into the active pair, in one batch.
    pub copied: u32,
    /// The bytes those entries take in the data file.
    pub bytes: u64,
    /// File pairs deleted: they held nothing live any more.
    pub pairs_removed: u32,
    /// Live keys whose entry is damaged, with their identity: they
    /// keep their pair, and every pair after it, from going. As for a
    /// [`read`](Journal::read) that returned [`ReadError::Damaged`](crate::ReadError::Damaged), fetch
    /// each from a peer and write it again, or clear it.
    pub damaged: Vec<(K, Id)>,
    /// Hint records this call read: those of the stretches it passed from
    /// where the last call stopped, padding, long keys and what lies
    /// between them included, not the whole keydir.
    pub hints_read: u64,
    /// Only the active pair is left: there is nothing to merge. Live data
    /// larger than one pair never fits in the active pair, so a loop that
    /// waits for this copies it for ever. To compact what is there now, stop
    /// when the pairs older than the one that is active at the start are
    /// gone from [`Journal::pairs`].
    pub done: bool,
}

impl<K> Default for Merge<K> {
    fn default() -> Self {
        Self {
            copied: 0,
            bytes: 0,
            pairs_removed: 0,
            damaged: Vec::new(),
            hints_read: 0,
            done: false,
        }
    }
}

/// The length of the prefix of `run` (at least one entry) that
/// a merge with `entry_bytes` copied so far can still take: entries are taken
/// while the copied bytes stay under `budget` and `slots` records are free,
/// as the merge loop checks them.
fn fits(run: &[Want], entry_bytes: u64, budget: u64, slots: usize) -> usize {
    let mut bytes = entry_bytes;
    let mut taken = 0;
    for want in run {
        if taken > 0 && (taken >= slots || bytes >= budget) {
            break;
        }
        bytes = bytes.saturating_add(want.ident.footprint());
        taken += 1;
    }
    taken
}

/// The next run of `runs` to read, no further than the merge has room for:
/// `(entry_bytes, budget, slots)`, as [`fits`] takes them. What is left of a
/// cut run is the next run.
fn next_range(
    runs: &mut [Range<usize>],
    next_run: &mut usize,
    wants: &[Want],
    (entry_bytes, budget, slots): (u64, u64, usize),
) -> Range<usize> {
    let planned = runs[*next_run].clone();
    let end = planned.start + fits(&wants[planned.clone()], entry_bytes, budget, slots);
    if end < planned.end {
        runs[*next_run].start = end;
    } else {
        *next_run += 1;
    }
    planned.start..end
}

/// The [`buggify_named!`](moonpool_buggify::buggify_named) label of the
/// site that flips one bit of one copy before the merge commits it, as
/// memory that fails would. A simulation can turn it on per seed.
pub const COPY_FLIP: &str = "journal: a merge copy changes in memory";

/// Flip one bit of the middle copy of `batch`, if it holds a copy with a
/// payload.
fn flip_one_copy<K>(batch: &mut Batch<K>) {
    let mut copies: Vec<&mut Vec<u8>> = batch
        .writes
        .iter_mut()
        .filter_map(|write| match write {
            Write::Put {
                payload,
                carried_crc: Some(_),
                ..
            } if !payload.is_empty() => Some(payload),
            _ => None,
        })
        .collect();
    let middle = copies.len() / 2;
    if let Some(payload) = copies.get_mut(middle) {
        let at = payload.len() / 2;
        payload[at] ^= 0x10;
    }
}

/// Put the copies of `batch` in key order, but the largest one first.
fn in_key_order<K: Key>(batch: &mut Batch<K>) {
    let order = |write: &Write<K>| match write {
        Write::Put { key, payload, .. } => (key.clone(), payload.len()),
        Write::Clear { .. } => unreachable!("a merge copies puts only"),
    };
    batch.writes.sort_by_cached_key(|write| order(write).0);
    let largest = batch.writes.iter().map(|write| order(write).1).max();
    let at = batch
        .writes
        .iter()
        .position(|write| Some(order(write).1) == largest);
    if let Some(at) = at {
        batch.writes[..=at].rotate_right(1);
    }
}

/// The first hint read of a pair takes one stretch; each next one as many as
/// hold twice the bytes, up to [`RUN_BYTES`]: a call that copies a little reads a little,
/// and a long walk takes few calls. Bitcask's fold reads 64 KiB and grows
/// for a large entry (`bitcask_fileops:fold_file_loop/8`).
const FIRST_HINT_READ: u64 = BLOCK_U64;

/// The batch one merge call builds, and what it found so far.
struct Copies<K> {
    out: Merge<K>,
    batch: Batch<K>,
    entry_bytes: u64,
    budget: u64,
}

impl<K: Key> Copies<K> {
    /// The batch takes no more: full of records, or past the budget with
    /// at least one copy.
    fn full(&self) -> bool {
        self.batch.len() == MAX_BATCH_RECORDS
            || (!self.batch.is_empty() && self.entry_bytes >= self.budget)
    }
}

/// One pair's part of a merge call.
struct PairPass<K> {
    /// The pair's data file length, read with its first stretch.
    data_len: Option<u64>,
    /// Keys this call copied or reported from the pair.
    handled: BTreeSet<K>,
    /// The batch took no more before the pair was done: the hint record of
    /// the first live entry it did not take, where the next call starts.
    stopped: Option<u64>,
    /// Whether a live entry of the pair is damaged: the pair stays.
    damaged: bool,
}

impl<K> Default for PairPass<K> {
    fn default() -> Self {
        Self {
            data_len: None,
            handled: BTreeSet::new(),
            stopped: None,
            damaged: false,
        }
    }
}

impl<P: LocalStorageProvider, K: Key> Journal<P, K> {
    /// Copy the live entries of the oldest pairs into the active pair, up to
    /// about `budget` bytes, then delete each pair that holds nothing live
    /// any more. A call copies at least one entry when there is one, so a
    /// budget of 0 still makes progress, and it goes on where the last one
    /// stopped: the records it passed are not read again.
    ///
    /// The active pair is closed first, and becomes an input, when it holds
    /// [stale damage](Self::holds_stale_damage), or at least half of the
    /// bytes of a journal that [needs a merge](Self::needs_merge) for its
    /// dead bytes. A budget of [`MERGE_BATCH`](crate::MERGE_BATCH) or more
    /// is what ends that need: the copies of a smaller one are mostly
    /// padding.
    ///
    /// The copies are one batch, committed like any other: a crash leaves
    /// all of them or none, and the old entries stay live until the batch is
    /// durable. A pair is deleted only after the metainfo that lets it go is
    /// durable, and that metainfo's high-water mark covers the batch of
    /// copies, so the copies are witnessed before their originals are gone.
    ///
    /// Entries are read and checked before they are copied. A damaged one is
    /// reported in [`Merge::damaged`] and marked
    /// [`State::Corrupt`](crate::State::Corrupt); its pair stays, and the
    /// merge goes no further than it.
    ///
    /// # Errors
    /// [`CommitError::Io`] (the journal is then poisoned: reopen), with
    /// [`Durable::No`] when a read failed before anything was written;
    /// [`CommitError::Poisoned`] after an earlier failure;
    /// [`CommitError::CopyChanged`] when a copy's bytes changed in memory
    /// after the merge read them: nothing of the batch was written, the
    /// journal is not poisoned, and the next call goes on from the same
    /// cursor; [`CommitError::NoSpace`], likewise, when the disk has no room
    /// for the copies; [`CommitError::DoubleFault`], likewise, when both the
    /// hint record and the entry of a live key are damaged: the next open
    /// refuses this journal, so rebuild it from peers.
    pub async fn merge(&mut self, budget: u64) -> Result<Merge<K>, CommitError<K>> {
        if self.poisoned {
            return Err(CommitError::Poisoned);
        }
        if self.closes_active_pair() {
            self.poisoned = true;
            match self.roll().await {
                Ok(()) => self.poisoned = false,
                Err(error) if is_full(&error) => {
                    self.poisoned = false;
                    return Err(CommitError::NoSpace { error });
                }
                Err(error) => {
                    return Err(CommitError::Io {
                        error,
                        durable: Durable::Unknown,
                    });
                }
            }
        }
        let mut copies = Copies {
            out: Merge::default(),
            batch: Batch::new(),
            entry_bytes: 0,
            budget,
        };
        let active = self.active_pair();
        let inputs: Vec<u64> = self.pairs.range(..active).map(|(n, _)| *n).collect();
        let started_at = self.merge_at.take();
        let mut cursor = None;
        for number in inputs {
            let start = started_at.filter(|cursor| cursor.pair == number);
            let pass = match self.merge_pair(number, start, &mut copies).await {
                Ok(pass) => pass,
                Err(error) => {
                    self.merge_at = started_at;
                    return Err(error);
                }
            };
            if pass.stopped.is_some() || pass.damaged {
                cursor = Some(Cursor {
                    pair: number,
                    hint_off: pass
                        .stopped
                        .unwrap_or_else(|| self.header_after(number).prev_hint_end),
                });
                // The pair stays, and no later pair can go before it.
                break;
            }
        }
        let Copies {
            mut out,
            batch,
            entry_bytes,
            ..
        } = copies;
        out.bytes = entry_bytes;
        let mut batch = batch;
        in_key_order(&mut batch);
        // Memory that flips a bit between the read above and the commit:
        // the commit must refuse the copy, not give it a fresh checksum.
        if moonpool_buggify::buggify_named!(COPY_FLIP, 0.1) {
            flip_one_copy(&mut batch);
        }
        // Counted by number: the commit may roll onto a new pair too.
        let before: Vec<u64> = self.pairs.range(..active).map(|(n, _)| *n).collect();
        if !batch.is_empty() || self.first_live_pair() > self.first_pair() {
            let floor = self.floor.clone();
            match self
                .commit_unchecked(batch, (floor, entry_bytes, true))
                .await
            {
                Ok(()) => {}
                Err(
                    error @ (CommitError::CopyChanged { .. }
                    | CommitError::NoSpace { .. }
                    | CommitError::DoubleFault { .. }),
                ) => {
                    // Nothing of the batch was written: the next call
                    // starts where this one did.
                    self.merge_at = started_at;
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
        }
        self.merge_at = cursor;
        let removed = before
            .iter()
            .filter(|n| !self.pairs.contains_key(n))
            .count();
        out.pairs_removed = u32::try_from(removed).unwrap_or(u32::MAX);
        out.done = self.pairs.len() == 1;
        if !self.holds_stale_damage() {
            self.stale = None;
        }
        Ok(out)
    }

    /// Copy what the batch has room for of pair `number`'s live entries, from
    /// the cursor on, and report the damaged ones.
    async fn merge_pair(
        &mut self,
        number: u64,
        start: Option<Cursor>,
        copies: &mut Copies<K>,
    ) -> Result<PairPass<K>, CommitError<K>> {
        let mut pass = PairPass::default();
        let live = self.keydir.live_in(number);
        if live == 0 {
            return Ok(pass);
        }
        // The keydir knows what a damaged entry was, so no hint record is
        // needed for it. The caller has not written these again.
        for (key, id) in self.keydir.damaged_in(number) {
            Self::report_damaged(key, id, copies, &mut pass);
        }
        let mut from = start.map_or(BLOCK_U64, |cursor| cursor.hint_off);
        loop {
            self.merge_stretches(number, (from, live), copies, &mut pass)
                .await?;
            if pass.stopped.is_some() || pass.handled.len() == live {
                return Ok(pass);
            }
            if from == BLOCK_U64 {
                break;
            }
            // A live key before the cursor: a copy of it was refused, or it
            // was damaged then and reads whole now.
            from = BLOCK_U64;
        }
        let lost = self
            .keydir
            .missing(number, &pass.handled)
            .expect("the keydir counts more live keys in the pair than were met");
        Err(CommitError::DoubleFault { key: lost })
    }

    /// Go through the stretches of pair `number` from the one that holds the
    /// hint record at `from`, until the pass handled `live` keys or the
    /// batch is full.
    async fn merge_stretches(
        &mut self,
        number: u64,
        (from, live): (u64, usize),
        copies: &mut Copies<K>,
        pass: &mut PairPass<K>,
    ) -> Result<(), CommitError<K>> {
        let hint_end = self.header_after(number).prev_hint_end;
        if from >= hint_end {
            return Ok(());
        }
        let mut at = self.pairs[&number].stretches.holding(from);
        let mut len = FIRST_HINT_READ;
        while pass.stopped.is_none() && pass.handled.len() < live {
            let stretches = &self.pairs[&number].stretches;
            let Some(piece) = stretches.piece(at, len, self.end_of(number)) else {
                break;
            };
            if copies.full() {
                pass.stopped = Some(piece.starts[0].hint_at);
                break;
            }
            let expanded = match self.data_len_of(number, &mut pass.data_len).await {
                Ok(len) => self.expand_stretches(number, &piece.stretches(), len).await,
                Err(error) => Err(error),
            };
            let Expanded { writes, hint_bytes } = match expanded {
                Ok(expanded) => expanded,
                Err(error) => return Err(self.read_failed(error)),
            };
            copies.out.hints_read += hint_bytes.div_ceil(RECORD_U64);
            let live_writes = writes.iter().filter_map(|named| {
                let key = self.live_key(number, named)?;
                (!pass.handled.contains(&key)).then_some((key, named))
            });
            let mut found: Vec<(K, Located)> =
                entries_of(number, live_writes).into_iter().collect();
            found.sort_by_key(|(_, located)| located.offset);
            self.copy_live(number, &found, copies, pass).await?;
            if let Some(stopped) = pass.stopped {
                let stretches = &self.pairs[&number].stretches;
                if stopped > stretches.start(stretches.holding(stopped)).hint_at {
                    moonpool_assertions::reachable!(
                        "journal: a merge stopped in the middle of a stretch"
                    );
                }
                // The commit of the copies cuts this stretch: it is read.
                let stretch = (number, self.pairs[&number].stretches.holding(stopped));
                let of_it = writes.iter().filter_map(|named| {
                    let same = self.stretch_of(number, &named.want.ident) == stretch;
                    Some((key_of(named).filter(|_| same)?, named))
                });
                let entries = entries_of(number, of_it);
                self.keep(stretch, entries);
            }
            at = piece.next;
            len = (len * 2).min(RUN_BYTES);
        }
        Ok(())
    }

    /// The key of `named`, a write of pair `number`, if it is the live one.
    fn live_key(&self, number: u64, named: &Named) -> Option<K> {
        let key = key_of(named)?;
        let live = match self.keydir.spot(&key)? {
            Spot::Exact(at) => at.file == number && at.want() == named.want,
            // Its stretch put it once.
            Spot::In(stretch) => stretch == self.stretch_of(number, &named.want.ident),
        };
        live.then_some(key)
    }

    /// Copy `live` (keys of pair `number`, in hint order, not known damaged)
    /// into the batch while it has room; report the ones found damaged.
    async fn copy_live(
        &mut self,
        number: u64,
        live: &[(K, Located)],
        copies: &mut Copies<K>,
        pass: &mut PairPass<K>,
    ) -> Result<(), CommitError<K>> {
        let wants: Vec<Want> = live.iter().map(|(_, located)| located.want()).collect();
        let mut runs = plan(&wants);
        let mut next_run = 0;
        let mut run: Option<(Range<usize>, Run)> = None;
        for (index, (key, located)) in live.iter().enumerate() {
            if copies.full() {
                pass.stopped = Some(self.resume_at(located));
                return Ok(());
            }
            let want = wants[index];
            if !run
                .as_ref()
                .is_some_and(|(range, _)| range.contains(&index))
            {
                // Runs cover the wants in order, so the next want starts the
                // next run.
                let room = (
                    copies.entry_bytes,
                    copies.budget,
                    MAX_BATCH_RECORDS - copies.batch.len(),
                );
                let range = next_range(&mut runs, &mut next_run, &wants, room);
                match self
                    .read_merge_run(number, &mut pass.data_len, &wants[range.clone()])
                    .await
                {
                    Ok(bytes) => run = Some((range, bytes)),
                    Err(error) => return Err(self.read_failed(error)),
                }
            }
            let payload = run
                .as_ref()
                .and_then(|(_, bytes)| bytes.checked(&want, self.tag));
            if let Some(entry) = payload {
                let footprint = want.ident.footprint();
                if copies.entry_bytes.saturating_add(footprint) > MAX_OFFSET / 2 {
                    pass.stopped = Some(self.resume_at(located));
                    return Ok(());
                }
                copies.entry_bytes += footprint;
                copies.out.copied += 1;
                copies.batch.copy(
                    key.clone(),
                    want.ident.stamp,
                    want.ident.id,
                    entry.payload.to_vec(),
                    entry.header.payload_crc,
                );
                pass.handled.insert(key.clone());
            } else {
                if let Err(error) = self.note_damaged(key, located).await {
                    return Err(self.read_failed(error));
                }
                Self::report_damaged(key.clone(), located.ident.id, copies, pass);
            }
        }
        Ok(())
    }

    /// Report a live key whose entry is damaged: it keeps its pair, and each
    /// call reports it again until the caller writes it again or clears it.
    fn report_damaged(key: K, id: Id, copies: &mut Copies<K>, pass: &mut PairPass<K>) {
        copies.out.damaged.push((key.clone(), id));
        pass.damaged = true;
        pass.handled.insert(key);
    }

    /// The header of the pair after pair `number`.
    fn header_after(&self, number: u64) -> &FileHeader {
        let (_, next) = self
            .pairs
            .range(number + 1..)
            .next()
            .expect("an input pair has a pair after it");
        debug_assert_eq!(next.header.prev, number, "pairs chain one to the next");
        &next.header
    }

    /// Where the next call finds the write at `located`: its hint record, or
    /// the start of its stretch when nothing says where that one is.
    fn resume_at(&self, located: &Located) -> u64 {
        let (number, stretch) = self.stretch_of(located.file, &located.ident);
        let start = || self.pairs[&number].stretches.start(stretch).hint_at;
        located.hint_at.map_or_else(start, NonZeroU64::get)
    }

    /// The length of pair `number`'s data file, kept in `known`: it is read
    /// once, and a pair with nothing live costs no call.
    async fn data_len_of(&self, number: u64, known: &mut Option<u64>) -> std::io::Result<u64> {
        Ok(match *known {
            Some(len) => len,
            None => *known.insert(blocks_held(&self.pairs[&number].data).await? * BLOCK_U64),
        })
    }

    /// Read one run of pair `number`'s data file.
    async fn read_merge_run(
        &self,
        number: u64,
        data_len: &mut Option<u64>,
        wants: &[Want],
    ) -> std::io::Result<Run> {
        let len = self.data_len_of(number, data_len).await?;
        read_run(&self.pairs[&number].data, len, wants, self.tag).await
    }

    /// A read of a merge or of a commit failed before anything was written:
    /// the journal is poisoned, as for a failed write.
    pub(super) fn read_failed(&mut self, error: std::io::Error) -> CommitError<K> {
        self.poisoned = true;
        CommitError::Io {
            error,
            durable: Durable::No,
        }
    }

    /// The number of the active pair.
    pub(super) fn active_pair(&self) -> u64 {
        *self.pairs.keys().next_back().expect("an active pair")
    }
}

#[cfg(test)]
mod tests {
    use super::fits;
    use crate::format::{Ident, Kind};
    use crate::runs::Want;

    fn wants(lens: &[u32]) -> Vec<Want> {
        let mut offset = 4096;
        lens.iter()
            .map(|&len| {
                let want = Want {
                    offset,
                    ident: Ident {
                        kind: Kind::Put,
                        bounds: 0,
                        index: 0,
                        count: 1,
                        key_len: 8,
                        split: 8,
                        len,
                        batch: 1,
                        stamp: offset,
                        id: [0; crate::ID_SIZE],
                        key_crc: 0,
                    },
                    entry_crc: 0,
                };
                offset += want.ident.footprint();
                want
            })
            .collect()
    }

    #[test]
    fn a_run_takes_what_the_budget_and_the_batch_can_take() {
        let run = wants(&[64; 10]);
        // Each entry is 144 bytes: the loop takes entries while the copied
        // bytes stay under the budget, the one that crosses it included.
        assert_eq!(fits(&run, 0, 300, usize::MAX), 3);
        assert_eq!(fits(&run, 0, 1 << 20, usize::MAX), 10);
        assert_eq!(fits(&run, 0, 1 << 20, 4), 4);
        // At least one entry, even past the budget.
        assert_eq!(fits(&run, 500, 300, usize::MAX), 1);
    }
}

//! Merge: copy the live entries of the oldest pairs forward and delete those
//! pairs. Bitcask's `bitcask:merge/3` (`merge1/4`, `merge_files/1`,
//! `merge_single_entry/6`, `out_of_date/8`, `inner_merge_write/6`) with a
//! prefix of the readable files as input.
//!
//! Bitcask folds each input data file from its start, every entry, dead
//! ones too, and asks the keydir of each whether it still points there
//! (`out_of_date/8`: same file, same offset). Here the merge walks the
//! input pair's hint file, the 128-byte records, with a cursor that
//! survives between calls, and asks the keydir the same question of each
//! record: does its key still point at this pair and this very record? So
//! a call costs the records it passes, not the size of the keydir. It reads
//! only the entries it copies, in runs of entries that sit close together
//! ([`runs`](crate::runs)), and it stops reading the hint file once it has
//! met every live key the pair holds (the keydir counts them).
//!
//! A record whose key is too long for it (its key is in the batch's key
//! area) does not say its key without one more read: the walk passes it,
//! and the keydir walk at the end of the pair finds its key. The cursor
//! then carries the keys that walk found, so both walks happen once per
//! pair, however many calls the copies take. A key area read as records
//! decodes as nothing the keydir points at.
//!
//! A hint record can be damaged, or a block of the hint file can fail to
//! read, while its entry is live: the open rebuilt that key from its
//! entry, so the keydir knows it and the hint file does not. When a walk
//! ends without meeting every live key of the pair, the merge walks
//! the keydir for that pair instead, as it did before the cursor
//! ([`Merge::keydir_walks`]). The cursor goes past such a record: the
//! keydir walk finds what it hides, whatever the cursor says. A damaged
//! live entry the cursor passes is carried with it, and reported again by
//! each call until the caller writes it again or clears it. Bitcask's fold has no such fallback: it skips
//! a file whose fold fails (`merge_files/1` logs "skipping file"), and the
//! file stays.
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
use std::ops::Range;
use std::sync::Arc;

use super::{Journal, Located};
use crate::batch::{Batch, Write};
use crate::format::{
    BLOCK_U64, Hint, Id, Kind, MAX_BATCH_RECORDS, MAX_OFFSET, RECORD_SIZE, RECORD_U64, Slot,
    u64_of, usize_of,
};
use crate::io::{blocks_held, is_full, read_bytes};
use crate::key::Key;
use crate::runs::{RUN_BYTES, Run, Want, plan, read_run};
use crate::{CommitError, Durable};
use moonpool_core::LocalStorageProvider;

/// Where the next merge goes on in the oldest pair that still holds a live
/// key: a hint record, and the damaged live entries the merge passed
/// in the pair, to report again. A live key whose hint record is
/// before the cursor and not in that list (its record was damaged, or the
/// medium failed to read it) is found by the keydir walk. Once that walk
/// was made, `rest` holds what it found and the hint file is not read again.
#[derive(Clone, Debug)]
pub(super) struct Cursor<K> {
    pair: u64,
    hint_off: u64,
    damaged: Vec<K>,
    rest: Option<Rest<K>>,
}

/// The keys of a pair that its keydir walk found, with their hint records,
/// in hint order. Their pair is closed, so none is added later: a key only
/// leaves, when a write moves it. The merge copies them from `next` on. The
/// list is shared, because a failed call goes back to the cursor it had.
#[derive(Clone, Debug)]
struct Rest<K> {
    keys: Arc<[(K, u64)]>,
    next: usize,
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
    /// Hint records this call read: the records it passed from where the
    /// last call stopped, padding included, not the whole keydir.
    pub hints_read: u64,
    /// Pairs whose hint walk missed a live key that its hint record holds
    /// inline (a damaged hint record, a block that failed to read), so the
    /// merge walked the keydir for them, as a merge did before the cursor.
    /// A walk that found only keys in a key area, which the hint walk
    /// passes by design, is not counted: on a disk with no damage this
    /// stays zero. A record that a scrub repairs after the cursor passed it
    /// still counts: the cursor does not go back. The walk is made and counted once per pair, by the call
    /// that reaches the end of its hint file, and once more after an open.
    pub keydir_walks: u32,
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
            keydir_walks: 0,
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

/// The first hint read of a pair takes one block; each next one twice as
/// many, up to [`RUN_BYTES`]: a call that copies a little reads a little,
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
    /// The pair's data file length, read with its first run.
    data_len: Option<u64>,
    /// Keys this call copied or reported from the pair: a keydir walk
    /// after the hint walk leaves them out.
    handled: BTreeSet<K>,
    /// The batch took no more before the pair was done: the hint record of
    /// the first live entry it did not take, where the next call starts.
    stopped: Option<u64>,
    /// Where the pair's hint records end.
    hint_end: u64,
    /// The live keys of the pair whose entry is damaged, reported by
    /// this call: the pair stays.
    damaged: Vec<K>,
    /// What the keydir walk of the pair found, if it was made.
    rest: Option<Rest<K>>,
}

impl<K> Default for PairPass<K> {
    fn default() -> Self {
        Self {
            data_len: None,
            handled: BTreeSet::new(),
            stopped: None,
            hint_end: 0,
            damaged: Vec::new(),
            rest: None,
        }
    }
}

impl<K> PairPass<K> {
    /// Where the next call goes on in this pair, if the pair stays.
    fn cursor(self, pair: u64) -> Option<Cursor<K>> {
        if self.stopped.is_none() && self.damaged.is_empty() {
            return None;
        }
        Some(Cursor {
            pair,
            hint_off: self.stopped.unwrap_or(self.hint_end),
            damaged: self.damaged,
            rest: self.rest,
        })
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
    /// for the copies.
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
        let started_at = self.merge_at.clone();
        let mut from = self.merge_at.take();
        let mut cursor = None;
        for number in inputs {
            let start = from.take().filter(|cursor| cursor.pair == number);
            let pass = self.merge_pair(number, start, &mut copies).await?;
            cursor = pass.cursor(number);
            if cursor.is_some() {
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
        // Memory that flips a bit between the read above and the commit:
        // the commit must refuse the copy, not give it a fresh checksum.
        if moonpool_buggify::buggify_named!(COPY_FLIP, 0.1) {
            flip_one_copy(&mut batch);
        }
        // Counted by number: the commit may roll onto a new pair too.
        let before: Vec<u64> = self.pairs.range(..active).map(|(n, _)| *n).collect();
        if !batch.is_empty() || self.first_live_pair() > self.first_pair() {
            let floor = self.floor.clone();
            match self.commit_unchecked(batch, floor, entry_bytes, true).await {
                Ok(()) => {}
                Err(error @ (CommitError::CopyChanged { .. } | CommitError::NoSpace { .. })) => {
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

    /// Copy what the batch has room for of pair `number`'s live entries:
    /// walk its hint file from the cursor and ask the keydir of each record,
    /// then walk the keydir for the pair if the hint walk did not meet every
    /// live key. A cursor past both walks goes on with what they found.
    async fn merge_pair(
        &mut self,
        number: u64,
        start: Option<Cursor<K>>,
        copies: &mut Copies<K>,
    ) -> Result<PairPass<K>, CommitError<K>> {
        let mut pass = PairPass::default();
        let live_count = self.keydir.refs.get(&number).copied().unwrap_or(0);
        if live_count == 0 {
            return Ok(pass);
        }
        let hint_end = self.hint_end_of(number);
        pass.hint_end = hint_end;
        let (mut at, passed, rest) = start.map_or((BLOCK_U64, Vec::new(), None), |cursor| {
            (cursor.hint_off, cursor.damaged, cursor.rest)
        });
        pass.rest = rest;
        let mut met = 0_usize;
        // The damaged entries the cursor passed, reported again while they
        // still point here: the caller has not written them again.
        for key in passed {
            if let Some(located) = self.keydir.slots.get(&key).copied()
                && located.file == number
                && located.damaged
            {
                Self::report_damaged(key, located, copies, &mut pass);
                met += 1;
            }
        }
        if copies.full() {
            pass.stopped = Some(at);
            return Ok(pass);
        }
        if pass.rest.is_some() {
            self.copy_rest(number, copies, &mut pass).await?;
            return Ok(pass);
        }
        let mut piece = FIRST_HINT_READ;
        while at < hint_end && met < live_count && pass.stopped.is_none() {
            let len = piece.min(hint_end - at);
            let bytes = match read_bytes(&self.pairs[&number].hint, at, usize_of(len)).await {
                Ok(bytes) => bytes,
                Err(error) => return Err(self.read_failed(error)),
            };
            copies.out.hints_read += len / RECORD_U64;
            let mut live = Vec::new();
            for (index, record) in bytes.as_chunks::<RECORD_SIZE>().0.iter().enumerate() {
                let hint_at = at + u64_of(index) * RECORD_U64;
                match Hint::decode(record, self.tag) {
                    Slot::Valid(hint) => {
                        if let Some((key, located)) = self.live_at(number, &hint, hint_at)
                            && !pass.handled.contains(&key)
                        {
                            live.push((key, located));
                        }
                    }
                    // A damaged record may name a live entry the open
                    // rebuilt from the data file: the walk does not meet
                    // it, and the keydir walk below finds it. So does a
                    // record whose key is in the key area.
                    Slot::Damaged | Slot::Zero | Slot::Unreadable => {}
                }
            }
            met += live.len();
            at += len;
            piece = (piece * 2).min(RUN_BYTES);
            self.copy_live(number, &live, copies, &mut pass).await?;
        }
        if met < live_count && pass.stopped.is_none() {
            // The walk reached the end of the hint file without meeting
            // every live key: the keydir knows the rest.
            let mut live: Vec<(K, Located)> = self
                .keydir
                .slots
                .iter()
                .filter(|(key, located)| located.file == number && !pass.handled.contains(key))
                .map(|(key, located)| (key.clone(), *located))
                .collect();
            // In hint order, which is file order: the reads go through the
            // data file once, in runs, and the cursor moves forward.
            live.sort_unstable_by_key(|(_, located)| located.hint_at);
            if live.iter().any(|(_, located)| located.key_at.is_none()) {
                copies.out.keydir_walks += 1;
            }
            pass.rest = Some(Rest {
                keys: live
                    .into_iter()
                    .map(|(key, located)| (key, located.hint_at))
                    .collect(),
                next: 0,
            });
            self.copy_rest(number, copies, &mut pass).await?;
        }
        Ok(pass)
    }

    /// Copy what the batch has room for of the keys that the keydir walk of
    /// pair `number` found. A key that no longer points at the hint record
    /// it had then was written again, moved or cleared: it is passed.
    async fn copy_rest(
        &mut self,
        number: u64,
        copies: &mut Copies<K>,
        pass: &mut PairPass<K>,
    ) -> Result<(), CommitError<K>> {
        let Some(Rest { keys, mut next }) = pass.rest.take() else {
            return Ok(());
        };
        while next < keys.len() && pass.stopped.is_none() {
            // As many as one batch can take: a call that copies a little
            // does not look up every key that is left.
            let end = keys.len().min(next + MAX_BATCH_RECORDS);
            let piece = &keys[next..end];
            let live: Vec<(K, Located)> = piece
                .iter()
                .filter_map(|(key, hint_at)| {
                    let located = self.keydir.slots.get(key)?;
                    (located.file == number && located.hint_at == *hint_at)
                        .then(|| (key.clone(), *located))
                })
                .collect();
            self.copy_live(number, &live, copies, pass).await?;
            next = pass.stopped.map_or(end, |stopped| {
                next + piece.partition_point(|(_, hint_at)| *hint_at < stopped)
            });
        }
        pass.rest = Some(Rest { keys, next });
        Ok(())
    }

    /// The key `hint` names and the keydir's record of it, if it still
    /// points at this very hint record of pair `number`: the entry is live.
    /// `None` too for a key the record does not hold in place.
    fn live_at(&self, number: u64, hint: &Hint, hint_at: u64) -> Option<(K, Located)> {
        if hint.ident.kind != Kind::Put {
            return None;
        }
        let key = K::from_bytes(hint.inline_key()?)?;
        let located = self
            .keydir
            .slots
            .get(&key)
            .filter(|located| located.file == number && located.hint_at == hint_at)
            .copied()?;
        Some((key, located))
    }

    /// Copy `live` (keys of pair `number`, in hint order) into the
    /// batch while it has room; report the damaged ones.
    async fn copy_live(
        &mut self,
        number: u64,
        live: &[(K, Located)],
        copies: &mut Copies<K>,
        pass: &mut PairPass<K>,
    ) -> Result<(), CommitError<K>> {
        let wants: Vec<Want> = live
            .iter()
            .filter(|(_, located)| !located.damaged)
            .map(|(_, located)| located.want())
            .collect();
        let mut runs = plan(&wants);
        let mut next_run = 0;
        let mut run: Option<(Range<usize>, Run)> = None;
        let mut next_want = 0;
        for (key, located) in live {
            let located = *located;
            if located.damaged {
                Self::report_damaged(key.clone(), located, copies, pass);
                continue;
            }
            if copies.full() {
                pass.stopped = Some(located.hint_at);
                return Ok(());
            }
            let want = located.want();
            let index = next_want;
            next_want += 1;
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
                    pass.stopped = Some(located.hint_at);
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
                if let Some(at) = self.keydir.slots.get_mut(key) {
                    at.damaged = true;
                }
                Self::report_damaged(key.clone(), located, copies, pass);
            }
        }
        Ok(())
    }

    /// Report a live key whose entry is damaged: it keeps its pair,
    /// and the cursor carries it, so the next call reports it again until
    /// the caller writes it again or clears it.
    fn report_damaged(key: K, located: Located, copies: &mut Copies<K>, pass: &mut PairPass<K>) {
        copies.out.damaged.push((key.clone(), located.ident.id));
        pass.damaged.push(key.clone());
        pass.handled.insert(key);
    }

    /// Where pair `number`'s hint records end: the next pair's header
    /// fences it.
    fn hint_end_of(&self, number: u64) -> u64 {
        let (_, next) = self
            .pairs
            .range(number + 1..)
            .next()
            .expect("an input pair has a pair after it");
        debug_assert_eq!(next.header.prev, number, "pairs chain one to the next");
        next.header.prev_hint_end
    }

    /// Read one run of pair `number`'s data file. The file's length is
    /// read once, when the pair's first run is: a pair with nothing to copy
    /// costs no call.
    async fn read_merge_run(
        &self,
        number: u64,
        data_len: &mut Option<u64>,
        wants: &[Want],
    ) -> std::io::Result<Run> {
        let data = &self.pairs[&number].data;
        let len = match *data_len {
            Some(len) => len,
            None => *data_len.insert(blocks_held(data).await? * BLOCK_U64),
        };
        read_run(data, len, wants, self.tag).await
    }

    /// A read of the merge input failed before anything was written: the
    /// journal is poisoned, as for a failed commit.
    fn read_failed(&mut self, error: std::io::Error) -> CommitError<K> {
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

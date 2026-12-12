//! Merge: copy the live entries of the oldest pairs forward and delete those
//! pairs. Bitcask's `bitcask:merge/3` (`merge1/4`, `merge_files/1`,
//! `merge_single_entry/6`, `inner_merge_write/6`) with a prefix of the
//! readable files as input.
//!
//! Bitcask folds each input file and copies an entry when the keydir still
//! points at it (`out_of_date/8`); here the keydir already says where each
//! live position is, so the merge walks it and reads only what it copies,
//! in runs of entries that sit close together ([`runs`](crate::runs)), where
//! bitcask reads the whole file in chunks, dead entries too.
//! Bitcask writes into separate merge files while the writer goes on; here
//! one owner does both, so the copies are an ordinary batch in the active
//! pair: whole or absent after a crash, and the chain of pairs stays one
//! line. A tombstone is never copied: the input is always the oldest pairs,
//! so nothing older is left for it to hide (bitcask drops a tombstone in a
//! `prefix` or `full` merge for the same reason). A damaged entry is never
//! skipped as bitcask's fold does: it is reported, and its pair stays until
//! the caller writes the position again or clears it.

use std::ops::Range;

use super::{Journal, entry_footprint};
use crate::batch::Batch;
use crate::format::{BLOCK_U64, Id, MAX_BATCH_RECORDS, MAX_OFFSET};
use crate::runs::{Run, Want, plan, read_run};
use crate::{CommitError, Durable};
use moonpool_core::LocalStorageProvider;

/// What one [`Journal::merge`] call did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Merge {
    /// Live entries copied into the active pair, in one batch.
    pub copied: u32,
    /// The bytes those entries take in the data file.
    pub bytes: u64,
    /// File pairs deleted: they held nothing live any more.
    pub pairs_removed: u32,
    /// Live positions whose entry is damaged, with their identity: they
    /// keep their pair, and every pair after it, from going. As for a
    /// [`read`](Journal::read) that returned [`ReadError::Damaged`], fetch
    /// each from a peer and write it again, or clear it.
    pub damaged: Vec<(u64, Id)>,
    /// Only the active pair is left: there is nothing to merge.
    pub done: bool,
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
        bytes = bytes.saturating_add(entry_footprint(want.ident.len));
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

impl<P: LocalStorageProvider> Journal<P> {
    /// Copy the live entries of the oldest pairs into the active pair, up to
    /// about `budget` bytes, then delete each pair that holds nothing live
    /// any more. A call copies at least one entry when there is one, so a
    /// budget of 0 still makes progress.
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
    /// [`CommitError::Poisoned`] after an earlier failure.
    pub async fn merge(&mut self, budget: u64) -> Result<Merge, CommitError> {
        if self.poisoned {
            return Err(CommitError::Poisoned);
        }
        let mut out = Merge::default();
        let active = self.active_pair();
        let mut batch = Batch::new();
        let mut entry_bytes = 0_u64;
        let inputs: Vec<u64> = self.pairs.range(..active).map(|(n, _)| *n).collect();
        'pairs: for number in inputs {
            let mut live: Vec<(u64, bool, Want)> = self
                .keydir
                .slots
                .iter()
                .filter(|(_, at)| at.file == number)
                .map(|(position, at)| (*position, at.damaged, at.want()))
                .collect();
            // In file order: the reads go through the data file once, in
            // runs.
            live.sort_unstable_by_key(|(_, _, want)| want.offset);
            let wants: Vec<Want> = live
                .iter()
                .filter(|(_, damaged, _)| !damaged)
                .map(|(_, _, want)| *want)
                .collect();
            let mut runs = plan(&wants);
            let mut next_run = 0;
            let mut run: Option<(Range<usize>, Run)> = None;
            let mut data_len = None;
            let mut next_want = 0;
            for (position, damaged, want) in live {
                if damaged {
                    out.damaged.push((position, want.ident.id));
                    continue;
                }
                if batch.len() == MAX_BATCH_RECORDS || (!batch.is_empty() && entry_bytes >= budget)
                {
                    break 'pairs;
                }
                let index = next_want;
                next_want += 1;
                if !run
                    .as_ref()
                    .is_some_and(|(range, _)| range.contains(&index))
                {
                    // Runs cover the wants in order, so the next want
                    // starts the next run.
                    let room = (entry_bytes, budget, MAX_BATCH_RECORDS - batch.len());
                    let range = next_range(&mut runs, &mut next_run, &wants, room);
                    match self
                        .read_merge_run(number, &mut data_len, &wants[range.clone()])
                        .await
                    {
                        Ok(bytes) => run = Some((range, bytes)),
                        Err(error) => return Err(self.read_failed(error)),
                    }
                }
                let payload = run
                    .as_ref()
                    .and_then(|(_, bytes)| bytes.checked(&want, self.tag));
                if let Some((_, payload)) = payload {
                    let footprint = entry_footprint(want.ident.len);
                    if entry_bytes.saturating_add(footprint) > MAX_OFFSET / 2 {
                        break 'pairs;
                    }
                    entry_bytes += footprint;
                    out.copied += 1;
                    batch.put(position, want.ident.id, payload.to_vec());
                } else {
                    if let Some(at) = self.keydir.slots.get_mut(&position) {
                        at.damaged = true;
                    }
                    out.damaged.push((position, want.ident.id));
                }
            }
            if !out.damaged.is_empty() {
                // The pair stays: no later pair can go before it.
                break;
            }
        }
        out.bytes = entry_bytes;
        // Counted by number: the commit may roll onto a new pair too.
        let before: Vec<u64> = self.pairs.range(..active).map(|(n, _)| *n).collect();
        if !batch.is_empty() || self.first_live_pair() > self.first_pair() {
            let floor = self.meta.floor;
            self.commit_unchecked(batch, floor, entry_bytes, true)
                .await?;
        }
        let removed = before
            .iter()
            .filter(|n| !self.pairs.contains_key(n))
            .count();
        out.pairs_removed = u32::try_from(removed).unwrap_or(u32::MAX);
        out.done = self.pairs.len() == 1;
        Ok(out)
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
            None => *data_len.insert(data.size_in_blocks().await? * BLOCK_U64),
        };
        read_run(data, len, wants).await
    }

    /// A read of the merge input failed before anything was written: the
    /// journal is poisoned, as for a failed commit.
    fn read_failed(&mut self, error: std::io::Error) -> CommitError {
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
    use crate::format::{Ident, Kind, entry_footprint};
    use crate::runs::Want;

    fn wants(lens: &[u32]) -> Vec<Want> {
        let mut offset = 4096;
        lens.iter()
            .map(|&len| {
                let want = Want {
                    offset,
                    ident: Ident {
                        kind: Kind::Put,
                        index: 0,
                        count: 1,
                        len,
                        batch: 1,
                        position: offset,
                        id: [0; crate::ID_SIZE],
                    },
                    entry_crc: 0,
                };
                offset += entry_footprint(len);
                want
            })
            .collect()
    }

    #[test]
    fn a_run_takes_what_the_budget_and_the_batch_can_take() {
        let run = wants(&[64; 10]);
        // Each entry is 128 bytes: the loop takes entries while the copied
        // bytes stay under the budget, the one that crosses it included.
        assert_eq!(fits(&run, 0, 300, usize::MAX), 3);
        assert_eq!(fits(&run, 0, 1 << 20, usize::MAX), 10);
        assert_eq!(fits(&run, 0, 1 << 20, 4), 4);
        // At least one entry, even past the budget.
        assert_eq!(fits(&run, 500, 300, usize::MAX), 1);
    }
}

//! Scrub: read the journal back from the device in steps and repair each
//! damaged copy from its twin before a second fault makes the next open
//! refuse.
//!
//! Bitcask has no scrub: it reads a data file only to serve a `get`, a
//! fold or a merge, and a hint file only at open, and it skips what fails
//! its CRC. Each structure here has a twin, and a scrub uses it:
//!
//! - a metainfo copy and the other copy (both rewritten from the value the
//!   open holds, so even two damaged copies are repaired);
//! - a file header copy, in the data file and in the hint file;
//! - a hint record and its entry's header, which repeats its identity;
//! - a key in the key area and the key after its entry's header.
//!
//! An entry has no twin on this node: a damaged live entry is reported, for
//! the caller to fetch from a peer.
//!
//! The walk is the open's, batch by batch through both files
//! ([`recover`](crate::recover)), with a cursor that survives between calls.

use moonpool_core::{BlockFile, LocalStorageFile, LocalStorageProvider};

use std::collections::BTreeSet;

use super::Journal;
use crate::format::{
    BLOCK, BLOCK_U64, FileHeader, Id, Kind, RECORDS_PER_BLOCK, align_up, key_area_len, slot_blocks,
    usize_of,
};
use crate::io::{block_buf, blocks_held, read_bytes, read_from_device, write_blocks_durable};
use crate::key::Key;
use crate::pair::{self, DATA_COPY, HINT_COPY};
use crate::recover::{
    Context, Files, Hints, Resolved, Slots, batch_size, encode_hints, hint_at, resolve,
};
use crate::runs::{Run, Want, plan, read_run};

/// Where the scrub goes on: the next batch to check, and where it starts.
#[derive(Clone, Copy, Debug)]
pub(super) struct Cursor {
    pair: u64,
    batch: u64,
    hint_off: u64,
    data_off: u64,
}

/// What one [`Journal::scrub`] call did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scrub<K = u64> {
    /// Batches checked: every hint record and every entry of each, live or
    /// not.
    pub batches: u64,
    /// Bytes read from the data and hint files.
    pub bytes_read: u64,
    /// Live keys whose entry this call found damaged, with the
    /// identity that survived. They now read as
    /// [`State::Corrupt`](crate::State::Corrupt). As for a
    /// [`read`](Journal::read) that returned
    /// [`ReadError::Damaged`](crate::ReadError::Damaged), fetch each from a
    /// peer and write it again. A key already known damaged is not
    /// reported again.
    pub damaged: Vec<(K, Id)>,
    /// Hint records (or key area copies of keys) rewritten from their
    /// intact entries.
    pub hints_repaired: u32,
    /// Damaged hint records (or key area copies) left as they are: another
    /// entry their block names is damaged too, so a torn rewrite of the
    /// block could lose the only identity of that entry; or they belong to
    /// the last batch while nothing else witnesses it, where a torn rewrite
    /// would leave the batch no valid hint. The next open rebuilds them
    /// from their entries.
    pub hints_unrepaired: u32,
    /// Metainfo copies rewritten from the value this open holds.
    pub meta_repaired: u32,
    /// File header copies rewritten from the header the pair holds.
    pub headers_repaired: u32,
    /// Damaged entries that no key points at any more: nothing reads them
    /// and nothing can repair them, but the open still reads their batch.
    /// The journal then [holds stale damage](Journal::holds_stale_damage)
    /// until a merge removes their pair. A damaged padding that only a dead
    /// record owns counts here too.
    pub stale: u32,
    /// Paddings (the zeros after a batch's last hint record or last entry)
    /// that did not read as zeros and were written again.
    pub padding_repaired: u32,
    /// This call ended a pass over every batch of every pair. The next call
    /// starts a new pass, with the metainfo and the file headers.
    pub pass_done: bool,
}

impl<K> Default for Scrub<K> {
    fn default() -> Self {
        Self {
            batches: 0,
            bytes_read: 0,
            damaged: Vec::new(),
            hints_repaired: 0,
            hints_unrepaired: 0,
            meta_repaired: 0,
            headers_repaired: 0,
            stale: 0,
            padding_repaired: 0,
            pass_done: false,
        }
    }
}

/// Why a scrub stopped.
#[derive(Debug, thiserror::Error)]
pub enum ScrubError {
    /// The storage provider failed. The journal is poisoned: reopen it.
    #[error("journal scrub I/O failed: {0}")]
    Io(#[from] std::io::Error),
    /// An earlier commit or rewrite failed: memory no longer matches the
    /// disk. Reopen.
    #[error("the journal is poisoned by an earlier failure; reopen it")]
    Poisoned,
    /// A hint record and its entry are both damaged: nothing on this node
    /// says what was there. The next open refuses with
    /// [`OpenError::DoubleFault`](crate::OpenError::DoubleFault), or, for a
    /// last batch that nothing witnesses, drops it as torn. Rebuild the
    /// journal from peers.
    #[error("double fault in batch {batch}: hint {index} and its entry are both damaged")]
    DoubleFault {
        /// The batch.
        batch: u64,
        /// The write's index within its batch.
        index: u16,
    },
}

impl<P: LocalStorageProvider, K: Key> Journal<P, K> {
    /// Check the journal against the device, about `budget` bytes per call,
    /// and repair what one fault damaged while its twin still holds.
    ///
    /// Opening reads the hint records and the last batch's entries, and
    /// [`read`](Self::read) checks an entry only when the caller reads it.
    /// A fault elsewhere waits for the next open, when a second fault on its
    /// twin may have come too: a rotted metainfo copy whose twin then rots
    /// is [`OpenError::MetaLost`](crate::OpenError::MetaLost), a rotted
    /// hint record whose entry then rots is
    /// [`OpenError::DoubleFault`](crate::OpenError::DoubleFault). A scrub
    /// finds the first fault before the second. Call it on a schedule, with
    /// a budget that fits beside the commits; each call goes on where the
    /// last one stopped and checks at least one batch.
    ///
    /// A pass starts with the metainfo and the file headers: each copy that
    /// is not the value this open holds is rewritten from it, durably, one
    /// at a time. Then each call walks batches, oldest pair first, as an
    /// open does, and reads every hint record and every entry:
    ///
    /// - a damaged live entry is marked corrupt and reported
    ///   ([`Scrub::damaged`]);
    /// - a damaged hint record is rebuilt from its entry, and its block of
    ///   the hint file is rewritten when every entry the block names is
    ///   intact ([`Scrub::hints_repaired`]), so a torn rewrite loses
    ///   nothing an open cannot rebuild.
    ///
    /// Every file is synced and its cached pages dropped before it is read,
    /// so the checks see the device, not the page cache.
    ///
    /// # Errors
    /// [`ScrubError::DoubleFault`] when a hint record and its entry are both
    /// damaged; [`ScrubError::Io`] when the provider fails (the journal is
    /// then poisoned: a rewrite may have been in flight);
    /// [`ScrubError::Poisoned`] after an earlier failure. A scrub future
    /// dropped while it rewrites a copy leaves the journal poisoned too.
    pub async fn scrub(&mut self, budget: u64) -> Result<Scrub<K>, ScrubError> {
        if self.poisoned {
            return Err(ScrubError::Poisoned);
        }
        let result = self.scrub_inner(budget).await;
        if matches!(result, Err(ScrubError::Io(_))) {
            self.poisoned = true;
        }
        result
    }

    async fn scrub_inner(&mut self, budget: u64) -> Result<Scrub<K>, ScrubError> {
        let mut out = Scrub::default();
        let mut cursor = if let Some(cursor) = self.scrub_at {
            cursor
        } else {
            self.scrub_copies(&mut out).await?;
            self.pair_start(self.first_pair())
        };
        let mut synced = None;
        loop {
            if !self.pairs.contains_key(&cursor.pair) {
                // A merge deleted the pair: go on with the oldest one left.
                cursor = self.pair_start(self.first_pair());
            }
            if cursor.batch > self.pair_last_batch(cursor.pair) {
                if let Some((&next, _)) = self.pairs.range(cursor.pair + 1..).next() {
                    cursor = self.pair_start(next);
                    continue;
                }
                out.pass_done = true;
                self.scrub_at = None;
                return Ok(out);
            }
            if out.batches > 0 && out.bytes_read >= budget {
                self.scrub_at = Some(cursor);
                return Ok(out);
            }
            if synced != Some(cursor.pair) {
                let pair = &self.pairs[&cursor.pair];
                read_from_device(&pair.data).await?;
                read_from_device(&pair.hint).await?;
                synced = Some(cursor.pair);
            }
            cursor = self.scrub_batch(cursor, &mut out).await?;
            out.batches += 1;
        }
    }

    /// Rewrite each metainfo copy and file header copy that is not the
    /// value this open holds.
    async fn scrub_copies(&mut self, out: &mut Scrub<K>) -> Result<(), ScrubError> {
        // A copy rewrite may be in flight from here on (the meta file's
        // scrub reads and writes in one call).
        self.poisoned = true;
        out.meta_repaired = self.meta_file.scrub(&self.meta).await?;
        self.poisoned = false;
        let numbers: Vec<u64> = self.pairs.keys().copied().collect();
        for number in numbers {
            let pair = &self.pairs[&number];
            for (file, copy) in [(&pair.data, DATA_COPY), (&pair.hint, HINT_COPY)] {
                read_from_device(file).await?;
                if header_copy(file, copy).await? != Some(pair.header) {
                    let mut block = block_buf(BLOCK);
                    pair.header.encode(copy, block.as_mut_slice());
                    if self.config.declares_unnamed() {
                        pair::declare_header(&self.dir, number);
                    }
                    self.poisoned = true;
                    write_blocks_durable(file, 0, block).await?;
                    self.poisoned = false;
                    out.headers_repaired += 1;
                }
            }
        }
        Ok(())
    }

    /// The first batch of pair `number`, where it starts.
    fn pair_start(&self, number: u64) -> Cursor {
        Cursor {
            pair: number,
            batch: self.pairs[&number].header.prev_last_batch + 1,
            hint_off: BLOCK_U64,
            data_off: BLOCK_U64,
        }
    }

    /// The last batch of pair `number`: where the next pair's header fences
    /// it, or the journal's last batch for the active pair.
    fn pair_last_batch(&self, number: u64) -> u64 {
        self.pairs
            .range(number + 1..)
            .next()
            .map_or(self.last_batch, |(_, next)| next.header.prev_last_batch)
    }

    /// Check the batch at `cursor` and repair its hint records and key area;
    /// return where the next batch starts.
    async fn scrub_batch(
        &mut self,
        cursor: Cursor,
        out: &mut Scrub<K>,
    ) -> Result<Cursor, ScrubError> {
        let Cursor {
            pair: number,
            batch,
            hint_off,
            data_off,
        } = cursor;
        let context = Context {
            tag: self.tag,
            high_water: self.meta.high_water,
            seq_stamp: self.meta.seq_stamp(),
        };
        let pair = &self.pairs[&number];
        let data_len = blocks_held(&pair.data).await? * BLOCK_U64;
        let files = Files {
            data: &pair.data,
            data_len,
            hint: &pair.hint,
        };
        let first = read_bytes(&pair.hint, hint_off, BLOCK).await?;
        let hints =
            Hints::window(hint_off, first.to_vec(), self.tag).with_unreadable(first.unreadable());
        let (count, first_entry) = batch_size(files, &hints, (batch, hint_off, data_off), &context)
            .await
            .map_err(evidence)?;
        let Some(count) = count else {
            return Err(ScrubError::DoubleFault { batch, index: 0 });
        };
        let hint_blocks = slot_blocks(count);
        let hints = if hint_blocks > 1 {
            let bytes = read_bytes(&pair.hint, hint_off, usize_of(hint_blocks * BLOCK_U64)).await?;
            Hints::window(hint_off, bytes.to_vec(), self.tag).with_unreadable(bytes.unreadable())
        } else {
            hints
        };
        let Slots {
            writes,
            offset,
            both_damaged,
            ..
        } = resolve(
            files,
            &hints,
            (batch, count, hint_off, data_off),
            first_entry,
            &context,
        )
        .await
        .map_err(evidence)?;
        if let Some(index) = both_damaged {
            return Err(ScrubError::DoubleFault { batch, index });
        }
        let region = hint_blocks * BLOCK_U64 + key_area_len(writes.iter().map(|w| &w.ident));
        out.bytes_read += region;

        // Every hint record, every key and every entry read whole: the open
        // reads only those it must.
        let slot_bad = bad_slots(&hints, &writes, batch, count);
        let entry_intact = entries_intact(&pair.data, data_len, &writes, self.tag).await?;
        out.bytes_read += writes
            .iter()
            .map(|write| write.ident.footprint())
            .sum::<u64>();
        // The last batch, when nothing but its own hints witnesses it: a
        // torn rewrite would leave it no valid hint, and one more fault on
        // an entry would then drop it as torn where it is now reported. The
        // next open writes its hints back.
        let unwitnessed = batch == self.last_batch && batch > self.meta.high_water;
        if unwitnessed {
            let damaged = writes
                .iter()
                .zip(&slot_bad)
                .filter(|(write, bad)| **bad || write.key_rebuilt)
                .count();
            out.hints_unrepaired += u32::try_from(damaged).unwrap_or(u32::MAX);
        } else {
            self.repair_hints(
                (number, hint_off, region),
                (&writes, &hints),
                (&slot_bad, &entry_intact),
                out,
            )
            .await?;
            self.repair_padding(
                (number, hint_off, offset),
                &writes,
                (&slot_bad, &entry_intact),
                out,
            )
            .await?;
        }

        self.mark_corrupt(number, &writes, &entry_intact, out);
        Ok(Cursor {
            pair: number,
            batch: batch + 1,
            hint_off: hint_off + region,
            data_off: align_up(offset, BLOCK_U64),
        })
    }

    /// Write the last data block of a batch again when its padding (the
    /// zeros after the batch's last entry, up to `entries_end` aligned up)
    /// does not read as zeros: nothing reads it, so nothing else would
    /// repair it, and the simulator counts it to the batch's last record.
    /// The block is written whole, with the bytes of the entries in it as
    /// they read: every entry in it must be intact, and its last write the
    /// copy of its key the journal reads; else the pair holds stale damage
    /// and waits for a merge. It waits while an entry of the block has an
    /// unsound hint record or key copy (a torn rewrite would leave it
    /// nothing to come back from) or a damaged live entry (the caller
    /// writes it again).
    async fn repair_padding(
        &mut self,
        (number, hint_off, entries_end): (u64, u64, u64),
        writes: &[Resolved],
        (slot_bad, entry_intact): (&[bool], &[bool]),
        out: &mut Scrub<K>,
    ) -> std::io::Result<()> {
        let pad_end = align_up(entries_end, BLOCK_U64);
        if pad_end == entries_end {
            return Ok(());
        }
        let first = pad_end - BLOCK_U64;
        let in_block = |write: &Resolved| write.offset + write.ident.footprint() > first;
        // One read covers every entry of the block and its padding: the
        // block is written back from these bytes, so the entries in it are
        // checked on these bytes too, never on an earlier read.
        let start = writes
            .iter()
            .filter(|write| in_block(write))
            .map(|write| write.offset)
            .min()
            .unwrap_or(first)
            .min(first);
        let data = &self.pairs[&number].data;
        let run = Run::new(
            start,
            read_bytes(data, start, usize_of(pad_end - start)).await?,
        );
        let block = &run.bytes()[usize_of(first - start)..];
        let pad = usize_of(entries_end - first)..BLOCK;
        // An unreadable block holds an entry too: the entry check reports it.
        if !run.bytes().unreadable().is_empty() || block[pad.clone()].iter().all(|byte| *byte == 0)
        {
            return Ok(());
        }
        // An entry of the block that this read does not hold intact (a
        // misdirected read, or damage since the entry check): the block is
        // not written from these bytes, and the next pass sees it again.
        let read_intact = writes
            .iter()
            .all(|write| !in_block(write) || run.checked(&write.want(), self.tag).is_some());
        if !read_intact {
            return Ok(());
        }
        // A torn rewrite of the block tears its entries: each must have a
        // sound hint record (and key copy) to come back from at the next
        // open. A hint the scrub just repaired reads sound at the next pass.
        let twins = writes
            .iter()
            .zip(slot_bad)
            .all(|(write, bad)| !in_block(write) || (!*bad && !write.key_rebuilt));
        if !twins {
            return Ok(());
        }
        // A damaged live entry in the block is corrupt: the caller writes
        // it again, and the next pass sees the block once more.
        let damaged_live = writes
            .iter()
            .zip(entry_intact)
            .any(|(write, intact)| !*intact && in_block(write) && self.is_live(number, write));
        if damaged_live {
            return Ok(());
        }
        let whole = writes
            .iter()
            .zip(entry_intact)
            .all(|(write, intact)| *intact || !in_block(write));
        let owner_live = writes
            .last()
            .is_some_and(|last| last.ident.kind == Kind::Put && self.is_live(number, last));
        if !whole || !owner_live {
            self.note_stale(number, out);
            return Ok(());
        }
        let mut buf = block_buf(BLOCK);
        buf.as_mut_slice()[..pad.start].copy_from_slice(&block[..pad.start]);
        // Only writes whose entries read intact are declared again: a
        // damaged entry elsewhere in the batch keeps its damage.
        let marked: Vec<Resolved> = writes
            .iter()
            .zip(entry_intact)
            .map(|(write, intact)| {
                let mut write = write.clone();
                write.damaged |= !*intact;
                write
            })
            .collect();
        self.declare_rewrite_to(number, &marked, hint_off, None, Some(pad_end));
        self.poisoned = true;
        write_blocks_durable(&self.pairs[&number].data, first / BLOCK_U64, buf).await?;
        self.poisoned = false;
        out.padding_repaired += 1;
        Ok(())
    }

    /// Pair `number` holds damage that only a merge removes.
    fn note_stale(&mut self, number: u64, out: &mut Scrub<K>) {
        out.stale += 1;
        self.stale = Some(self.stale.map_or(number, |pair| pair.max(number)));
    }

    /// Mark each damaged entry the keydir still points at, in pair
    /// `number`: it is live, so it is corrupt. A damaged entry it does not
    /// point at is stale: the pair waits for a merge.
    fn mark_corrupt(
        &mut self,
        number: u64,
        writes: &[Resolved],
        entry_intact: &[bool],
        out: &mut Scrub<K>,
    ) {
        for (write, intact) in writes.iter().zip(entry_intact) {
            if *intact {
                continue;
            }
            let live = (write.ident.kind == Kind::Put)
                .then(|| K::from_bytes(&write.key))
                .flatten()
                .and_then(|key| {
                    let at = self.keydir.slots.get_mut(&key)?;
                    (at.file == number && at.offset == write.offset).then_some((key, at))
                });
            match live {
                Some((key, at)) => {
                    if !at.damaged {
                        at.damaged = true;
                        out.damaged.push((key, write.ident.id));
                    }
                }
                None => self.note_stale(number, out),
            }
        }
    }

    /// Rewrite each block of a batch's hint region (`region` bytes from
    /// `hint_off`) that holds a damaged record or a damaged key, when every
    /// entry the block names is intact, so a torn rewrite loses nothing an
    /// open cannot rebuild. A hint block names the writes of its records; a
    /// key area block names the writes whose keys touch it.
    ///
    /// A hint block whose padding (the zeros after its last record) does not
    /// read as zeros is written again too: nothing reads the padding, so
    /// nothing else would ever repair it, and the simulator counts it to
    /// the last record of the batch. When that record is no longer the
    /// copy of its key, the pair holds stale damage instead.
    async fn repair_hints(
        &mut self,
        (number, hint_off, region): (u64, u64, u64),
        (writes, read): (&[Resolved], &Hints),
        (slot_bad, entry_intact): (&[bool], &[bool]),
        out: &mut Scrub<K>,
    ) -> std::io::Result<()> {
        let bytes = encode_hints(writes, self.tag);
        let count = u16::try_from(writes.len()).expect("bounded by count");
        let slots_end = hint_off + slot_blocks(count) * BLOCK_U64;
        let mut slots_fixed = BTreeSet::new();
        let mut keys_fixed = BTreeSet::new();
        for block in 0..region / BLOCK_U64 {
            let first = hint_off + block * BLOCK_U64;
            let span = first..first + BLOCK_U64;
            // The writes this block names, and whether each is damaged here.
            let in_slots = first < slots_end;
            let named: Vec<(usize, bool)> = if in_slots {
                let per_block = usize_of(RECORDS_PER_BLOCK);
                let start = usize_of(block) * per_block;
                (start..writes.len().min(start + per_block))
                    .map(|index| (index, slot_bad[index]))
                    .collect()
            } else {
                writes
                    .iter()
                    .enumerate()
                    .filter(|(_, write)| {
                        write
                            .key_area()
                            .is_some_and(|area| area.start < span.end && span.start < area.end)
                    })
                    .map(|(index, write)| (index, write.key_rebuilt))
                    .collect()
            };
            let from = usize_of(first - hint_off);
            // Only the padding can differ here once no record is damaged.
            let padding_bad = in_slots
                && read
                    .bytes_at(span.clone())
                    .is_some_and(|held| held != &bytes[from..from + BLOCK]);
            let damaged = named.iter().any(|(_, damaged)| *damaged);
            if !damaged && !padding_bad {
                continue;
            }
            if !named.iter().all(|(index, _)| entry_intact[*index]) {
                // A damaged entry the block names that is still live is
                // corrupt, and the caller writes it again; once none is,
                // the block waits for a merge.
                let live = named.iter().any(|(index, _)| {
                    !entry_intact[*index] && self.is_live(number, &writes[*index])
                });
                if !live && (damaged || padding_bad) {
                    self.note_stale(number, out);
                }
                continue;
            }
            if !damaged && !writes.last().is_some_and(|last| self.is_live(number, last)) {
                // Only a dead record owns this padding: a merge removes it.
                self.note_stale(number, out);
                continue;
            }
            // A damaged record makes the block differ too: the rewrite
            // counts as a hint repair then.
            if padding_bad && !damaged {
                out.padding_repaired += 1;
            }
            self.declare_rewrite(number, writes, hint_off, Some(&span));
            let mut buf = block_buf(BLOCK);
            buf.as_mut_slice()
                .copy_from_slice(&bytes[from..from + BLOCK]);
            self.poisoned = true;
            write_blocks_durable(&self.pairs[&number].hint, first / BLOCK_U64, buf).await?;
            self.poisoned = false;
            let fixed = if in_slots {
                &mut slots_fixed
            } else {
                &mut keys_fixed
            };
            fixed.extend(named.iter().filter(|(_, d)| *d).map(|(index, _)| *index));
        }
        for (index, write) in writes.iter().enumerate() {
            if !slot_bad[index] && !write.key_rebuilt {
                continue;
            }
            // A write counts as repaired when every copy of it that was
            // damaged was written again.
            let whole = (!slot_bad[index] || slots_fixed.contains(&index))
                && (!write.key_rebuilt || keys_fixed.contains(&index));
            if whole {
                out.hints_repaired += 1;
            } else {
                out.hints_unrepaired += 1;
            }
        }
        Ok(())
    }
}

/// Whether each write's entry reads back whole and matches its identity,
/// read in runs ([`runs`](crate::runs)).
async fn entries_intact<F: LocalStorageFile>(
    data: &BlockFile<F>,
    data_len: u64,
    writes: &[Resolved],
    tag: u32,
) -> std::io::Result<Vec<bool>> {
    let wants: Vec<Want> = writes.iter().map(Resolved::want).collect();
    let mut intact = Vec::with_capacity(writes.len());
    for range in plan(&wants) {
        let run = read_run(data, data_len, &wants[range.clone()]).await?;
        intact.extend(
            wants[range]
                .iter()
                .map(|want| run.checked(want, tag).is_some()),
        );
    }
    Ok(intact)
}

/// The header copy `copy` holds, if it checks out.
async fn header_copy<F: LocalStorageFile>(
    file: &BlockFile<F>,
    copy: u8,
) -> std::io::Result<Option<FileHeader>> {
    if file.size_in_blocks().await? == 0 {
        return Ok(None);
    }
    let block = read_bytes(file, 0, BLOCK).await?;
    Ok(FileHeader::decode(&block, copy))
}

/// An open error met while walking: the I/O kind stays I/O; anything else
/// the walk reports (an entry stamped later than the metainfo) cannot come
/// from a live journal, whose metainfo is the newest.
fn evidence(error: crate::OpenError) -> ScrubError {
    match error {
        crate::OpenError::Io(error) => ScrubError::Io(error),
        crate::OpenError::DoubleFault { batch, index } => ScrubError::DoubleFault { batch, index },
        other => ScrubError::Io(std::io::Error::other(other.to_string())),
    }
}

/// Whether each hint record of a batch of `count` writes fails to read
/// back as the record of its write.
fn bad_slots(hints: &Hints, writes: &[Resolved], batch: u64, count: u16) -> Vec<bool> {
    writes
        .iter()
        .enumerate()
        .map(|(index, write)| {
            let index = u16::try_from(index).expect("bounded by count");
            hint_at(
                hints.slot(write.hint_at),
                batch,
                index,
                Some(count),
                Some(write.offset),
            )
            .is_none()
        })
        .collect()
}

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
//! the caller to fetch from a peer. For the same reason a scrub never writes a
//! data block again: a power loss could tear the entries in it.
//!
//! The walk is the open's, batch by batch through both files
//! ([`recover`](crate::recover)), with a cursor that survives between calls.

use moonpool_core::{BlockFile, LocalStorageFile, LocalStorageProvider};

use std::collections::BTreeSet;

use super::keydir::Located;
use super::{Journal, Rewritten};
use crate::format::{
    BLOCK, BLOCK_U64, FileHeader, Id, Meta, RECORDS_PER_BLOCK, align_up, key_area_len, slot_blocks,
    usize_of,
};
use crate::io::{
    block_buf, blocks_held, is_all, is_full, read_bytes, read_decoded, read_from_device,
    write_blocks_durable,
};
use crate::key::Key;
use crate::pair::{self, DATA_COPY, HINT_COPY};
use crate::recover::{
    Context, Files, Hints, Resolved, Slots, batch_size, encode_hints, hint_at, resolve,
};
use crate::reserve;
use crate::runs::{Want, plan, read_run};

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
    /// block could lose the only identity of that entry. The next open
    /// rebuilds them from their entries.
    pub hints_unrepaired: u32,
    /// Metainfo copies rewritten from the value this open holds.
    pub meta_repaired: u32,
    /// File header copies rewritten from the header the pair holds.
    pub headers_repaired: u32,
    /// Pairs with a damaged file header copy that a full disk refused to
    /// write again: the other copy serves, until a scrub or the first batch
    /// of the pair writes this one.
    pub headers_unrepaired: u32,
    /// Whether the reserve, the file that keeps space for a full disk, was
    /// damaged. It holds no data; the scrub wrote it again.
    pub reserve_repaired: bool,
    /// Damaged entries that no key points at any more: nothing reads them
    /// and nothing can repair them, but the open still reads their batch.
    /// The journal then [holds stale damage](Journal::holds_stale_damage)
    /// until a merge removes their pair. A damaged padding counts here too
    /// when it follows an entry, or when only a dead record owns it.
    pub stale: u32,
    /// Paddings of hint and key area blocks (the zeros after a batch's last
    /// hint record, and after its last long key) that did not read as zeros
    /// and were written again. The padding after an entry is never written
    /// again: see [`stale`](Self::stale).
    pub padding_repaired: u32,
    /// Whether the files of the active pair held damage past the last batch, in
    /// the zeros that they grow ahead. The scrub cut the files at that batch.
    pub grown_repaired: bool,
    /// This call ended a pass over every batch of every pair. The next call
    /// starts a new pass, with the metainfo.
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
            headers_unrepaired: 0,
            reserve_repaired: false,
            stale: 0,
            padding_repaired: 0,
            grown_repaired: false,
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
    /// last one stopped and checks at least one batch, or the file headers
    /// of the last pair and the zeros that its files grow ahead when no batch
    /// is left.
    ///
    /// A pass starts with the metainfo, and with the file headers of a pair when
    /// it comes to the pair: each copy that is not the value this open holds is
    /// rewritten from it, durably, one at a time, and so is a damaged reserve.
    /// So no call reads more in a journal of many pairs. Each call walks batches,
    /// oldest pair first, as an open does, and reads every hint record and every
    /// entry:
    ///
    /// - a damaged live entry is marked corrupt and reported
    ///   ([`Scrub::damaged`]);
    /// - a damaged hint record is rebuilt from its entry, and its block of
    ///   the hint file is rewritten when every entry the block names is
    ///   intact ([`Scrub::hints_repaired`]), so a torn rewrite loses
    ///   nothing an open cannot rebuild. The metainfo names the last batch
    ///   first when nothing else witnesses it.
    ///
    /// A pass ends with the zeros that the active files hold past the last
    /// batch: when they do not read as zeros, both files are cut there
    /// ([`Scrub::grown_repaired`]).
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
            let full = out.batches > 0 && out.bytes_read >= budget;
            if synced != Some(cursor.pair) {
                if full {
                    // Also before a pair with no batch: its file headers wait
                    // for the next call, and the pass is not done.
                    self.scrub_at = Some(cursor);
                    return Ok(out);
                }
                let pair = &self.pairs[&cursor.pair];
                read_from_device(&pair.data).await?;
                read_from_device(&pair.hint).await?;
                synced = Some(cursor.pair);
                if cursor.hint_off == BLOCK_U64 {
                    self.scrub_headers(cursor.pair, &mut out).await?;
                }
            }
            if cursor.batch > self.pair_last_batch(cursor.pair) {
                if let Some((&next, _)) = self.pairs.range(cursor.pair + 1..).next() {
                    cursor = self.pair_start(next);
                    continue;
                }
                if full {
                    // The rest of the active files waits for the next call.
                    self.scrub_at = Some(cursor);
                    return Ok(out);
                }
                self.scrub_grown(cursor.pair, &mut out).await?;
                out.pass_done = true;
                self.scrub_at = None;
                return Ok(out);
            }
            if full {
                self.scrub_at = Some(cursor);
                return Ok(out);
            }
            cursor = self.scrub_batch(cursor, &mut out).await?;
            out.batches += 1;
        }
    }

    /// Rewrite each metainfo copy that is not the value this open holds, and the
    /// reserve when it is damaged.
    async fn scrub_copies(&mut self, out: &mut Scrub<K>) -> Result<(), ScrubError> {
        // A copy rewrite may be in flight from here on (the scrubs of the
        // meta file and of the reserve read and write in one call).
        self.poisoned = true;
        out.meta_repaired = self.meta_file.scrub(&self.meta).await?;
        out.reserve_repaired = reserve::scrub(&self.provider, &self.dir).await?;
        self.poisoned = false;
        Ok(())
    }

    /// Cut the files of the active pair `number` at its last batch when what they
    /// hold past it does not read as the zeros that they
    /// [grew](super::JournalConfig::grow_step): no commit writes there while the
    /// journal is idle, and an open looks there for the last batch. The next
    /// commit grows the files again. A cut needs no space, and it writes no block.
    async fn scrub_grown(&mut self, number: u64, out: &mut Scrub<K>) -> Result<(), ScrubError> {
        let pair = &self.pairs[&number];
        let mut whole = true;
        for (file, end) in [(&pair.data, self.data_end), (&pair.hint, self.hint_end)] {
            let grown = file.get_ref().size().await?.saturating_sub(end);
            whole &= is_all(file, end, usize_of(align_up(grown, BLOCK_U64)), 0).await?;
            out.bytes_read += grown;
        }
        if !whole {
            self.poisoned = true;
            self.cut_back(number).await?;
            self.poisoned = false;
            out.grown_repaired = true;
        }
        Ok(())
    }

    /// Rewrite each file header copy of pair `number` that is not the header the
    /// pair holds. The files were read through to the device before.
    async fn scrub_headers(&mut self, number: u64, out: &mut Scrub<K>) -> Result<(), ScrubError> {
        match self.write_headers(number, |intact| !intact).await {
            Err(error) if is_full(&error) => out.headers_unrepaired += 1,
            written => out.headers_repaired += written?,
        }
        out.bytes_read += 2 * BLOCK_U64;
        Ok(())
    }

    /// Write the file header copies of pair `number` that `chosen` picks,
    /// told whether the copy is the header the pair holds, and return how
    /// many were written. The files were read through to the device before.
    /// A full disk may refuse a copy ([`is_full`]): the twin serves then, and
    /// the journal goes on.
    pub(super) async fn write_headers(
        &mut self,
        number: u64,
        chosen: impl Fn(bool) -> bool,
    ) -> std::io::Result<u32> {
        let mut written = 0;
        let pair = &self.pairs[&number];
        for (file, copy) in [(&pair.data, DATA_COPY), (&pair.hint, HINT_COPY)] {
            let intact = header_copy(file, copy).await? == Some(pair.header);
            if chosen(intact) {
                let mut block = block_buf(BLOCK);
                pair.header.encode(copy, block.as_mut_slice());
                if self.config.declares_unnamed() {
                    pair::declare_header(&self.dir, number);
                }
                // A commit that writes the copy it owes stays poisoned.
                let poisoned = std::mem::replace(&mut self.poisoned, true);
                let result = write_blocks_durable(file, 0, block).await;
                if result.as_ref().map_or_else(is_full, |_| true) {
                    self.poisoned = poisoned;
                }
                result?;
                written += 1;
            }
        }
        Ok(written)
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
        let entries = check_entries(&pair.data, data_len, &writes, self.tag).await?;
        out.bytes_read += writes
            .iter()
            .map(|write| write.ident.footprint())
            .sum::<u64>();
        self.repair_hints(
            (number, batch, hint_off, region),
            (&writes, &hints),
            (&slot_bad, &entries.intact),
            out,
        )
        .await?;
        self.check_data_padding(number, (&writes, &entries), out);

        self.mark_corrupt(number, &writes, &entries.intact, out)
            .await?;
        Ok(Cursor {
            pair: number,
            batch: batch + 1,
            hint_off: hint_off + region,
            data_off: align_up(offset, BLOCK_U64),
        })
    }

    /// Make something other than its own hints witness `batch`, before a
    /// block of them is written again: a torn rewrite would leave the last
    /// batch no valid hint, and one more fault on an entry would then drop it
    /// as torn. The high-water mark of the metainfo names it.
    async fn witness(&mut self, batch: u64) -> std::io::Result<()> {
        if batch < self.last_batch || batch <= self.meta.high_water {
            return Ok(());
        }
        let next = Meta {
            seq: self.meta.seq + 1,
            high_water: batch,
            ..self.meta.clone()
        };
        self.poisoned = true;
        self.meta_file.update(&next).await?;
        self.meta = next;
        self.poisoned = false;
        Ok(())
    }

    /// Note the damage in the paddings of a batch's entries: the zeros that
    /// align the next entry, and those after the last entry, up to the end
    /// of its block. No read of an entry checks them, and the simulator
    /// counts them to the record they follow. Their blocks hold entry bytes
    /// too, and an entry has no twin here: a power loss that tears a
    /// rewrite of the block would lose a durable entry. So the block is
    /// never written again: damage there is stale, and a merge copies the
    /// entries out. While a live entry of the batch is damaged, the caller
    /// writes that entry again first, because a merge cannot remove the
    /// pair before: a later pass notes the paddings.
    fn check_data_padding(
        &mut self,
        number: u64,
        (writes, entries): (&[Resolved], &Entries),
        out: &mut Scrub<K>,
    ) {
        let damaged_live = writes
            .iter()
            .zip(&entries.intact)
            .any(|(write, intact)| !*intact && self.is_live(number, write));
        if !entries.padding_clean && !damaged_live {
            self.note_stale(number, out);
        }
    }

    /// Pair `number` holds damage that only a merge removes.
    fn note_stale(&mut self, number: u64, out: &mut Scrub<K>) {
        out.stale += 1;
        self.stale = Some(self.stale.map_or(number, |pair| pair.max(number)));
    }

    /// Mark each damaged entry the keydir still points at, in pair
    /// `number`: it is live, so it is corrupt. A damaged entry it does not
    /// point at is stale: the pair waits for a merge.
    async fn mark_corrupt(
        &mut self,
        number: u64,
        writes: &[Resolved],
        entry_intact: &[bool],
        out: &mut Scrub<K>,
    ) -> std::io::Result<()> {
        for (write, intact) in writes.iter().zip(entry_intact) {
            if *intact {
                continue;
            }
            let key = K::from_bytes(&write.key).filter(|_| self.is_live(number, write));
            let Some(key) = key else {
                self.note_stale(number, out);
                continue;
            };
            let at = Located::from((number, write));
            if self.note_damaged(&key, &at).await? == Some(true) {
                out.damaged.push((key, write.ident.id));
            }
        }
        Ok(())
    }

    /// Rewrite each block of a batch's hint region (`region` bytes from
    /// `hint_off`) that holds a damaged record or a damaged key, when every
    /// entry the block names is intact, so a torn rewrite loses nothing an
    /// open cannot rebuild. A hint block names the writes of its records; a
    /// key area block names the writes whose keys touch it.
    ///
    /// A block whose padding (the zeros after its last record, or after the
    /// last long key) does not read as zeros is written again too: nothing
    /// reads the padding, so nothing else would ever repair it, and the
    /// simulator counts it to the last record of the batch, or to its last
    /// long key. When that record is no longer the copy of its key, the pair
    /// holds stale damage instead.
    async fn repair_hints(
        &mut self,
        (number, batch, hint_off, region): (u64, u64, u64, u64),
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
            // Only the padding can differ here once no record and no key is
            // damaged. The keys fill every block of the key area but the
            // last one, which the window over the hint records does not hold.
            let block_bytes = &bytes[from..from + BLOCK];
            let padding_bad = if in_slots {
                read.bytes_at(span.clone())
                    .is_some_and(|held| held != block_bytes)
            } else if span.end == hint_off + region {
                let held = read_bytes(&self.pairs[&number].hint, first, BLOCK).await?;
                out.bytes_read += BLOCK_U64;
                held.unreadable().is_empty() && *held != *block_bytes
            } else {
                false
            };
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
            // The last record owns the padding of the hint block, and the
            // last long key the one of the key area.
            let owner = if in_slots {
                writes.last()
            } else {
                writes.iter().rfind(|write| write.key_at.is_some())
            };
            if !damaged && !owner.is_some_and(|owner| self.is_live(number, owner)) {
                // Only a dead record owns this padding: a merge removes it.
                self.note_stale(number, out);
                continue;
            }
            // A damaged record makes the block differ too: the rewrite
            // counts as a hint repair then.
            if padding_bad && !damaged {
                out.padding_repaired += 1;
            }
            self.witness(batch).await?;
            self.declare_rewrite(number, writes, hint_off, &Rewritten::Block(span.clone()));
            let mut buf = block_buf(BLOCK);
            buf.as_mut_slice().copy_from_slice(block_bytes);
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

/// What a read of every entry of a batch showed.
struct Entries {
    /// Whether each entry checks out.
    intact: Vec<bool>,
    /// Whether every padding after an entry reads as zeros.
    padding_clean: bool,
}

/// Read every entry of a batch whole, with the padding after it.
async fn check_entries<F: LocalStorageFile>(
    data: &BlockFile<F>,
    data_len: u64,
    writes: &[Resolved],
    tag: u32,
) -> std::io::Result<Entries> {
    let wants: Vec<Want> = writes.iter().map(Resolved::want).collect();
    let mut entries = Entries {
        intact: Vec::with_capacity(writes.len()),
        padding_clean: true,
    };
    for range in plan(&wants) {
        let run = read_run(data, data_len, &wants[range.clone()], tag).await?;
        for index in range {
            let want = &wants[index];
            entries.intact.push(run.checked(want, tag).is_some());
            let end = want.offset + want.ident.footprint();
            let stop = wants
                .get(index + 1)
                .map_or_else(|| align_up(end, BLOCK_U64), |next| next.offset);
            if !run.padding_is_clean(want, stop) {
                // One read can come back wrong over a disk that is whole.
                let len = usize_of(stop.min(data_len).saturating_sub(want.end()));
                let again = read_bytes(data, want.end(), len).await?;
                entries.padding_clean &= again.iter().all(|byte| *byte == 0);
            }
        }
    }
    Ok(entries)
}

/// The header copy `copy` holds, if it checks out.
async fn header_copy<F: LocalStorageFile>(
    file: &BlockFile<F>,
    copy: u8,
) -> std::io::Result<Option<FileHeader>> {
    if file.size_in_blocks().await? == 0 {
        return Ok(None);
    }
    let decode = |block: &[u8]| FileHeader::decode(block, copy);
    Ok(read_decoded(file, 0, BLOCK, decode).await?.1)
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

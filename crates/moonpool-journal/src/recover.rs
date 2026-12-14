//! The scan of one file pair at open: bitcask's `fold_keys` in recovery
//! mode (`bitcask_fileops:fold_keys/4`, `fold_hintfile/3`, and the data
//! file fold `fold_keys_loop/4` when a hint file is unusable), made to
//! report damage instead of skipping it.
//!
//! Bitcask reads a hint file when its one CRC holds and folds the data file
//! otherwise; a bad entry is skipped with a log line, 20 at most. Here each
//! hint record has its own CRC, and the walk goes batch by batch through
//! both files at once:
//!
//! - a valid hint record names its entry; the entry is read only when it
//!   is in the last batch of the last file;
//! - a damaged hint record is rebuilt from its entry, read whole;
//! - an entry whose payload is damaged under an intact header or an intact
//!   hint is corrupt, and keeps its identity;
//! - a hint record and its entry both damaged are two faults, unless the
//!   batch is the torn tail of the last file: nothing proves it durable.
//!
//! A batch starts on a fresh block in both files, so the walk always knows
//! where the next batch starts: the hint blocks of `count` records, and the
//! entries, padded to a block.

use moonpool_core::{BlockFile, LocalStorageFile};

use crate::OpenError;
use crate::format::{
    BLOCK_U64, ENTRY_HEADER, EntryHeader, Hint, Ident, RECORD_SIZE, RECORD_U64, RECORDS_PER_BLOCK,
    Slot, align_up, crc, entry_footprint, stamp_is_later, u64_of, usize_of,
};
use crate::io::read_bytes;
use crate::runs::{Want, plan, read_run};

/// Where the file before a pair ends, from the pair's header.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Fence {
    pub last_batch: u64,
    pub data_end: u64,
    pub hint_end: u64,
}

/// One write of a batch, as the scan resolved it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Resolved {
    pub ident: Ident,
    /// Where its entry starts in the data file.
    pub offset: u64,
    /// The CRC its entry header holds.
    pub entry_crc: u32,
    /// Where its hint record is in the hint file.
    pub hint_at: u64,
    /// The entry is damaged and its identity survived: corrupt.
    pub damaged: bool,
}

impl Resolved {
    /// The entry this write expects in the data file.
    pub(crate) fn want(&self) -> Want {
        Want {
            offset: self.offset,
            ident: self.ident,
            entry_crc: self.entry_crc,
        }
    }
}

/// What the scan of one pair found.
#[derive(Debug, Default)]
pub(crate) struct FileScan {
    /// The batches, in order, each with its writes in order.
    pub batches: Vec<Vec<Resolved>>,
    pub last_batch: u64,
    pub data_end: u64,
    pub hint_end: u64,
    /// The tail batch was torn by a crash and dropped.
    pub torn: bool,
    /// Hint records rebuilt from their entries.
    pub rebuilt: u32,
    /// The hint blocks of each tail batch whose hints were rebuilt, whole:
    /// the open writes them back before it fences the pair.
    pub rewrite: Vec<(u64, Vec<u8>, Vec<Resolved>)>,
}

/// The facts of the open the scan judges against.
pub(crate) struct Context {
    /// The seed of every entry and hint CRC.
    pub tag: u32,
    /// The metainfo's high-water mark: a batch at or below it is durable.
    pub high_water: u64,
    /// The metainfo's stamp: no entry is stamped later.
    pub stamp: u32,
}

/// An entry read whole.
pub(crate) enum EntryRead {
    /// Header and payload intact.
    Intact(EntryHeader),
    /// The header is intact and the payload is not.
    HeaderOnly(EntryHeader),
    /// No intact header.
    Damaged,
}

impl EntryRead {
    pub(crate) fn header(&self) -> Option<&EntryHeader> {
        match self {
            Self::Intact(header) | Self::HeaderOnly(header) => Some(header),
            Self::Damaged => None,
        }
    }
}

/// The hint file's slots from `base` on, and the highest valid batch at or
/// after each.
pub(crate) struct Hints {
    /// The offset in the hint file of `bytes[0]`.
    base: u64,
    bytes: Vec<u8>,
    /// `later[slot]`: the highest batch of a valid record at `slot` or
    /// after.
    later: Vec<u64>,
    tag: u32,
    /// Offsets in the hint file the medium failed to read.
    unreadable: Vec<std::ops::Range<u64>>,
}

impl Hints {
    fn new(bytes: Vec<u8>, tag: u32) -> Self {
        Self::window(0, bytes, tag)
    }

    /// The hint records in `bytes`, read from offset `base` of the hint
    /// file.
    pub(crate) fn window(base: u64, bytes: Vec<u8>, tag: u32) -> Self {
        let slots = bytes.len() / RECORD_SIZE;
        let mut later = vec![0; slots + 1];
        for slot in (0..slots).rev() {
            let batch = match Hint::decode(&bytes[slot * RECORD_SIZE..][..RECORD_SIZE], tag) {
                Slot::Valid(hint) => hint.ident.batch,
                _ => 0,
            };
            later[slot] = later[slot + 1].max(batch);
        }
        Self {
            base,
            bytes,
            later,
            tag,
            unreadable: Vec::new(),
        }
    }

    /// Mark `ranges` (offsets in `bytes`) as bytes the medium failed to
    /// read: their slots are [`Slot::Unreadable`], never "never written".
    fn with_unreadable(mut self, ranges: &[std::ops::Range<usize>]) -> Self {
        self.unreadable = ranges
            .iter()
            .map(|range| self.base + u64_of(range.start)..self.base + u64_of(range.end))
            .collect();
        self
    }

    /// Whether any byte at `from` or later is one the medium failed to
    /// read: a record of a later batch may hide there.
    fn unreadable_from(&self, from: u64) -> bool {
        self.unreadable.iter().any(|range| range.end > from)
    }

    /// Whether any byte of `range` is one the medium failed to read.
    fn unreadable_in(&self, range: std::ops::Range<u64>) -> bool {
        self.unreadable
            .iter()
            .any(|bad| bad.start < range.end && range.start < bad.end)
    }

    /// The offset in the hint file past the last slot held.
    fn end(&self) -> u64 {
        self.base + u64_of(self.bytes.len())
    }

    pub(crate) fn slot(&self, at: u64) -> Slot {
        let Some(at) = at.checked_sub(self.base) else {
            return Slot::Zero;
        };
        let at = usize_of(at);
        if at + RECORD_SIZE > self.bytes.len() {
            return Slot::Zero;
        }
        let file_at = self.base + u64_of(at);
        if self.unreadable_in(file_at..file_at + RECORD_U64) {
            return Slot::Unreadable;
        }
        Hint::decode(&self.bytes[at..at + RECORD_SIZE], self.tag)
    }

    /// Whether a valid record of a batch after `batch` is at `from` or
    /// later: a later batch exists, so `batch` is not the tail.
    fn later_than(&self, from: u64, batch: u64) -> bool {
        let slot = usize_of(from.saturating_sub(self.base) / RECORD_U64).min(self.later.len() - 1);
        self.later[slot] > batch
    }
}

/// Read the entry at `offset`, whole, if the file holds it.
pub(crate) async fn read_entry<F: LocalStorageFile>(
    data: &BlockFile<F>,
    data_len: u64,
    offset: u64,
    tag: u32,
) -> std::io::Result<EntryRead> {
    if offset + u64_of(ENTRY_HEADER) > data_len {
        return Ok(EntryRead::Damaged);
    }
    let head = read_bytes(data, offset, ENTRY_HEADER).await?;
    let Some(header) = EntryHeader::decode(&head, tag) else {
        return Ok(EntryRead::Damaged);
    };
    let len = header.ident.len;
    if offset + u64_of(ENTRY_HEADER) + u64::from(len) > data_len {
        return Ok(EntryRead::HeaderOnly(header));
    }
    let payload = read_bytes(
        data,
        offset + u64_of(ENTRY_HEADER),
        usize_of(u64::from(len)),
    )
    .await?;
    if crc(&payload) == header.payload_crc {
        Ok(EntryRead::Intact(header))
    } else {
        Ok(EntryRead::HeaderOnly(header))
    }
}

/// Whether an entry header is the `index`th write of `batch` of `count`.
fn is_slot(header: &EntryHeader, batch: u64, index: u16, count: u16) -> bool {
    header.ident.batch == batch && header.ident.index == index && header.ident.count == count
}

/// A valid hint record that is the `index`th of `batch` of `count`, with
/// its entry at `offset`. Any other valid record here was written to the
/// wrong place (a misdirected write) and counts as damaged.
pub(crate) fn hint_at(
    slot: Slot,
    batch: u64,
    index: u16,
    count: Option<u16>,
    offset: Option<u64>,
) -> Option<Hint> {
    match slot {
        Slot::Valid(hint)
            if hint.ident.batch == batch
                && hint.ident.index == index
                && count.is_none_or(|c| c == hint.ident.count)
                && offset.is_none_or(|o| o == hint.offset) =>
        {
            Some(hint)
        }
        _ => None,
    }
}

/// The size of the batch that starts at `hint_off` and `data_off`: from a
/// valid record of it in its first hint block, or from its first entry
/// (which comes back, read), or from a valid record of it in any later
/// hint block.
///
/// Every hint record of a batch witnesses it, the last of its 65 535 too:
/// a batch whose first hint block and first entry are both damaged is still
/// found here, and the scan refuses it as a double fault instead of taking
/// it for the end of the log.
pub(crate) async fn batch_size<F: LocalStorageFile>(
    data: &BlockFile<F>,
    data_len: u64,
    hints: &Hints,
    (batch, hint_off, data_off): (u64, u64, u64),
    context: &Context,
) -> Result<(Option<u16>, Option<EntryRead>), OpenError> {
    let count_at = |indexes: std::ops::Range<u16>| {
        indexes
            .map(|index| (index, hint_off + u64::from(index) * RECORD_U64))
            .take_while(|(_, at)| *at < hints.end())
            .find_map(|(index, at)| {
                let offset = (index == 0).then_some(data_off);
                hint_at(hints.slot(at), batch, index, None, offset).map(|hint| hint.ident.count)
            })
    };
    let first_block = u16::try_from(RECORDS_PER_BLOCK).expect("64 records to a block");
    if let Some(count) = count_at(0..first_block) {
        return Ok((Some(count), None));
    }
    let entry = read_entry(data, data_len, data_off, context.tag).await?;
    if let Some(header) = entry.header()
        && header.ident.batch == batch
        && header.ident.index == 0
    {
        return Ok((Some(header.ident.count), Some(entry)));
    }
    // A batch has at most 65 535 writes: indexes 0 to 65 534.
    Ok((count_at(first_block..u16::MAX), None))
}

/// What [`resolve`] found of one batch's slots.
pub(crate) struct Slots {
    pub writes: Vec<Resolved>,
    /// The data offset past the last slot resolved.
    pub offset: u64,
    /// The first slot whose hint and entry are both damaged.
    pub both_damaged: Option<u16>,
    /// Some slot's entry has an intact header over a damaged payload.
    pub header_only: bool,
    /// Hint records rebuilt from intact entries.
    pub rebuilt: u32,
}

/// Resolve each slot of a batch of `count` from its hint record, or from its
/// entry where the record is damaged; stop at the first slot where both are.
pub(crate) async fn resolve<F: LocalStorageFile>(
    data: &BlockFile<F>,
    data_len: u64,
    hints: &Hints,
    (batch, count, hint_off, data_off): (u64, u16, u64, u64),
    mut first_entry: Option<EntryRead>,
    context: &Context,
) -> Result<Slots, OpenError> {
    let mut out = Slots {
        writes: Vec::with_capacity(usize::from(count)),
        offset: data_off,
        both_damaged: None,
        header_only: false,
        rebuilt: 0,
    };
    for index in 0..count {
        let at = hint_off + u64::from(index) * RECORD_U64;
        let offset = out.offset;
        if let Some(hint) = hint_at(hints.slot(at), batch, index, Some(count), Some(offset)) {
            out.writes.push(Resolved {
                ident: hint.ident,
                offset,
                entry_crc: hint.entry_crc,
                hint_at: at,
                damaged: false,
            });
            out.offset += entry_footprint(hint.ident.len);
            continue;
        }
        let entry = match first_entry.take() {
            Some(entry) if index == 0 => entry,
            _ => read_entry(data, data_len, offset, context.tag).await?,
        };
        match entry {
            EntryRead::Intact(header) | EntryRead::HeaderOnly(header)
                if is_slot(&header, batch, index, count) =>
            {
                check_stamp(&header, context)?;
                let damaged = matches!(entry, EntryRead::HeaderOnly(_));
                out.header_only |= damaged;
                out.rebuilt += u32::from(!damaged);
                out.writes.push(Resolved {
                    ident: header.ident,
                    offset,
                    entry_crc: header.crc,
                    hint_at: at,
                    damaged,
                });
                out.offset += entry_footprint(header.ident.len);
            }
            _ => {
                out.both_damaged = Some(index);
                break;
            }
        }
    }
    Ok(out)
}

/// Scan one pair. `first_batch` is the pair's first batch; `fence` is where
/// the next pair's header says it ends (`None`: the last pair, whose tail a
/// crash may have torn).
pub(crate) async fn scan<F: LocalStorageFile>(
    data: &BlockFile<F>,
    hint: &BlockFile<F>,
    first_batch: u64,
    fence: Option<Fence>,
    context: &Context,
) -> Result<FileScan, OpenError> {
    let data_len = data.size_in_blocks().await? * BLOCK_U64;
    let hint_len = match fence {
        Some(fence) => fence.hint_end.min(hint.size_in_blocks().await? * BLOCK_U64),
        None => hint.size_in_blocks().await? * BLOCK_U64,
    };
    let read = read_bytes(hint, 0, usize_of(hint_len)).await?;
    let hints = Hints::new(read.to_vec(), context.tag).with_unreadable(read.unreadable());

    let mut out = FileScan::default();
    let mut batch = first_batch;
    let mut hint_off = BLOCK_U64;
    let mut data_off = BLOCK_U64;
    loop {
        if let Some(fence) = fence
            && batch > fence.last_batch
        {
            if hint_off != fence.hint_end || data_off != fence.data_end {
                return Err(OpenError::LostBatch { batch });
            }
            break;
        }
        let (count, first_entry) =
            batch_size(data, data_len, &hints, (batch, hint_off, data_off), context).await?;
        let Some(count) = count else {
            // Nothing names this batch: the end of the log, unless something
            // proves it was written.
            if fence.is_some()
                || hints.later_than(hint_off, batch)
                || hints.unreadable_from(hint_off)
            {
                // A later batch exists, or the next pair's header says this
                // one is here: its first hint and its first entry are both
                // damaged. Or the medium failed to read a hint here or past
                // here: a crash leaves no such thing, and the record that
                // names this batch, or a later one, may be there.
                return Err(OpenError::DoubleFault { batch, index: 0 });
            }
            if context.high_water >= batch {
                return Err(OpenError::LostBatch { batch });
            }
            break;
        };
        let hint_blocks = u64::from(count).div_ceil(RECORDS_PER_BLOCK);
        let next_hint_off = hint_off + hint_blocks * BLOCK_U64;
        // A valid hint record of this batch proves its entries were durable
        // before it was written.
        let proven = (0..u64::from(count)).any(|index| {
            matches!(hints.slot(hint_off + index * RECORD_U64),
                Slot::Valid(hint) if hint.ident.batch == batch)
        });
        let tail = fence.is_none() && !hints.later_than(next_hint_off, batch);
        // A hint the medium failed to read may have been written: only a
        // record a crash can explain lets the scan drop the tail batch.
        let hidden = hints.unreadable_from(hint_off);
        let witnessed = proven || !tail || hidden || context.high_water >= batch;

        let Slots {
            mut writes,
            offset,
            both_damaged,
            header_only,
            rebuilt,
        } = resolve(
            data,
            data_len,
            &hints,
            (batch, count, hint_off, data_off),
            first_entry,
            context,
        )
        .await?;
        if let Some(index) = both_damaged {
            if witnessed {
                return Err(OpenError::DoubleFault { batch, index });
            }
            // The tail batch, and nothing proves it durable: a crash cut
            // the write of its entries. Dropped whole.
            out.torn = true;
            break;
        }
        if header_only && !witnessed {
            // A payload torn under its header: the same crash.
            out.torn = true;
            break;
        }
        if tail {
            check_tail(data, data_len, &mut writes, context).await?;
        }
        // The rebuilt hints of a tail batch go back to the hint file, also
        // when an entry of the batch is damaged: a merge walks the hint file
        // to find what is live. Several batches in turn can be the tail: a
        // crash lost the hints of each. A damaged entry keeps the hint
        // record that was there: a valid record is not taken away, and an
        // empty or damaged one makes the next open read the entry again and
        // find it damaged.
        if tail && rebuilt > 0 {
            let mut bytes = encode_hints(&writes, hint_blocks, context.tag);
            for (index, write) in writes.iter().enumerate() {
                let at = usize_of(write.hint_at);
                if write.damaged
                    && let Some(was) = read.get(at..at + RECORD_SIZE)
                {
                    bytes[index * RECORD_SIZE..][..RECORD_SIZE].copy_from_slice(was);
                }
            }
            out.rewrite.push((hint_off, bytes, writes.clone()));
        }
        out.rebuilt += rebuilt;
        out.batches.push(writes);
        out.last_batch = batch;
        batch += 1;
        hint_off = next_hint_off;
        data_off = align_up(offset, BLOCK_U64);
    }
    if out.batches.is_empty() {
        out.last_batch = first_batch - 1;
    }
    out.data_end = data_off;
    out.hint_end = hint_off;
    Ok(out)
}

/// The tail batch of the last pair: read each entry whose hint record is
/// valid. Its hint proves it durable, so a damaged entry is corrupt.
///
/// The entries are read in runs ([`runs`](crate::runs)): a full batch of
/// small entries is one read, not two reads per entry.
async fn check_tail<F: LocalStorageFile>(
    data: &BlockFile<F>,
    data_len: u64,
    writes: &mut [Resolved],
    context: &Context,
) -> Result<(), OpenError> {
    let wants: Vec<Want> = writes.iter().map(Resolved::want).collect();
    for range in plan(&wants) {
        let run = read_run(data, data_len, &wants[range.clone()]).await?;
        for (write, want) in writes[range.clone()].iter_mut().zip(&wants[range]) {
            match run.checked(want, context.tag) {
                Some((header, _)) => check_stamp(&header, context)?,
                None => write.damaged = true,
            }
        }
    }
    Ok(())
}

/// An entry stamped with a later metainfo than the one that reads back
/// proves the metainfo lost an update.
fn check_stamp(header: &EntryHeader, context: &Context) -> Result<(), OpenError> {
    if stamp_is_later(header.stamp, context.stamp) {
        return Err(OpenError::MetaUpdateLost {
            seq: context.stamp,
            stamp: header.stamp,
            batch: header.ident.batch,
        });
    }
    Ok(())
}

/// The hint blocks of a batch, encoded.
pub(crate) fn encode_hints(writes: &[Resolved], blocks: u64, tag: u32) -> Vec<u8> {
    let mut bytes = vec![0; usize_of(blocks * BLOCK_U64)];
    for (index, write) in writes.iter().enumerate() {
        Hint {
            ident: write.ident,
            offset: write.offset,
            entry_crc: write.entry_crc,
        }
        .encode(tag, &mut bytes[index * RECORD_SIZE..][..RECORD_SIZE]);
    }
    bytes
}

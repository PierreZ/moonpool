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
//! where the next batch starts: the hint blocks of `count` records and the
//! batch's key area (the keys longer than a hint record holds), and the
//! entries, padded to a block.
//!
//! A key has two copies too: in the hint record (or the key area) and after
//! the entry header. A damaged one is rebuilt from the other; both damaged
//! is a double fault, as for the rest of the identity.

use std::ops::Range;

use moonpool_core::{BlockFile, LocalStorageFile};

use crate::OpenError;
use crate::format::{
    BLOCK_U64, ENTRY_HEADER, EntryHeader, Hint, Ident, RECORD_SIZE, RECORD_U64, RECORDS_PER_BLOCK,
    Slot, align_up, crc, key_area_len, slot_blocks, stamp_is_later, u64_of, usize_of,
};
use crate::io::{blocks_held, read_bytes, read_decoded};
use crate::runs::{Want, plan, read_run};

/// Where the file before a pair ends, from the pair's header.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Fence {
    pub last_batch: u64,
    pub data_end: u64,
    pub hint_end: u64,
}

/// The two files of a pair a walk reads.
pub(crate) struct Files<'a, F> {
    pub data: &'a BlockFile<F>,
    /// The data file's length.
    pub data_len: u64,
    pub hint: &'a BlockFile<F>,
}

impl<F> Clone for Files<'_, F> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<F> Copy for Files<'_, F> {}

/// One write of a batch, as the scan resolved it.
#[derive(Clone, Debug)]
pub(crate) struct Resolved {
    pub ident: Ident,
    /// Its key bytes.
    pub key: Vec<u8>,
    /// Where its entry starts in the data file.
    pub offset: u64,
    /// The CRC its entry header holds.
    pub entry_crc: u32,
    /// Where its hint record is in the hint file.
    pub hint_at: u64,
    /// Where its key is in the hint file's key area, for a long key.
    pub key_at: Option<u64>,
    /// The entry is damaged and its identity survived: corrupt.
    pub damaged: bool,
    /// The copy of its key in the key area is damaged; the key came from
    /// the entry.
    pub key_rebuilt: bool,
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

    /// Where its key ends in the key area, for a long key.
    pub(crate) fn key_area(&self) -> Option<Range<u64>> {
        self.key_at.map(|at| at..at + u64::from(self.ident.key_len))
    }
}

/// What the scan of one pair found, but for the writes, which go to the
/// caller batch by batch.
#[derive(Debug, Default)]
pub(crate) struct FileScan {
    pub last_batch: u64,
    pub data_end: u64,
    pub hint_end: u64,
    /// The tail batch was torn by a crash and dropped.
    pub torn: bool,
    /// Hint records (and key area copies of keys) rebuilt from their
    /// entries.
    pub rebuilt: u32,
    /// The hint region of each tail batch, whole, whose hints were rebuilt
    /// or whose rest was torn: the open writes them back as it fences the
    /// pair.
    pub tail: Vec<HintRegion>,
    /// The hint region of each other batch with rebuilt hints, and the
    /// blocks of it that the open writes back.
    pub repairs: Vec<HintRegion>,
}

/// The hint region of a batch (its hint blocks, then its key area), which
/// the open writes back whole or in part.
#[derive(Debug)]
pub(crate) struct HintRegion {
    /// Where it starts in the hint file.
    pub at: u64,
    /// All of its bytes, encoded again.
    pub bytes: Vec<u8>,
    /// All the writes of the batch.
    pub writes: Vec<Resolved>,
    /// The bytes of the hint file to write.
    pub parts: Vec<Range<u64>>,
    /// Whether the open rebuilt a hint record or a key in these parts.
    pub rebuilt: bool,
}

impl HintRegion {
    /// The bytes that go to `part` of the hint file.
    pub(crate) fn bytes_of(&self, part: &Range<u64>) -> &[u8] {
        &self.bytes[usize_of(part.start - self.at)..usize_of(part.end - self.at)]
    }
}

/// The facts of the open the scan judges against.
pub(crate) struct Context {
    /// The seed of every entry and hint CRC.
    pub tag: u32,
    /// The metainfo's high-water mark: a batch at or below it is durable.
    pub high_water: u64,
    /// The metainfo's stamp: no entry is stamped later.
    pub seq_stamp: u32,
}

/// An entry read whole.
pub(crate) enum EntryRead {
    /// Header, key and payload intact.
    Intact(EntryHeader, Vec<u8>),
    /// The header and the key are intact and the payload is not.
    HeaderOnly(EntryHeader, Vec<u8>),
    /// No intact header, or no intact key.
    Damaged,
}

impl EntryRead {
    pub(crate) fn header(&self) -> Option<&EntryHeader> {
        match self {
            Self::Intact(header, _) | Self::HeaderOnly(header, _) => Some(header),
            Self::Damaged => None,
        }
    }
}

/// The bytes of a range of the hint file, as a window holds them.
pub(crate) enum Held<'a> {
    /// Read, and readable.
    Bytes(&'a [u8]),
    /// Read, and the medium failed some of them.
    Unreadable,
    /// Not in the window.
    Outside,
}

/// The hint file's slots from `base` on: a window, or the whole file with
/// the highest valid batch at or after each slot.
pub(crate) struct Hints {
    /// The offset in the hint file of `bytes[0]`.
    base: u64,
    bytes: Vec<u8>,
    /// `later[slot]`: the highest batch of a valid record at `slot` or
    /// after. Empty for a window, which says nothing of what follows it.
    later: Vec<u64>,
    tag: u32,
    /// Offsets in the hint file the medium failed to read.
    unreadable: Vec<Range<u64>>,
}

impl Hints {
    /// Every hint record of the `len` bytes of `file`: what the judge of a
    /// tail needs, because what follows a batch says whether it is the last.
    async fn whole<F: LocalStorageFile>(
        file: &BlockFile<F>,
        len: u64,
        tag: u32,
    ) -> std::io::Result<Self> {
        let read = read_bytes(file, 0, usize_of(len)).await?;
        let bytes = read.to_vec();
        let slots = bytes.len() / RECORD_SIZE;
        let mut later = vec![0; slots + 1];
        for slot in (0..slots).rev() {
            let batch = match Hint::decode(&bytes[slot * RECORD_SIZE..][..RECORD_SIZE], tag) {
                Slot::Valid(hint) => hint.ident.batch,
                _ => 0,
            };
            later[slot] = later[slot + 1].max(batch);
        }
        Ok(Self {
            later,
            ..Self::window(0, bytes, tag).with_unreadable(read.unreadable())
        })
    }

    /// The hint records in `bytes`, read from offset `base` of the hint
    /// file.
    pub(crate) fn window(base: u64, bytes: Vec<u8>, tag: u32) -> Self {
        Self {
            base,
            bytes,
            later: Vec::new(),
            tag,
            unreadable: Vec::new(),
        }
    }

    /// Make this window hold `range` of the hint file `file`, or what the
    /// file holds of it before `end`: when it does not yet, read from the
    /// start of `range` on, at least `least` bytes.
    async fn cover<F: LocalStorageFile>(
        &mut self,
        file: &BlockFile<F>,
        range: Range<u64>,
        (end, least): (u64, u64),
    ) -> std::io::Result<()> {
        let to = range.end.min(end);
        if range.start >= to || (self.base <= range.start && to <= self.end()) {
            return Ok(());
        }
        let to = to.max(range.start.saturating_add(least)).min(end);
        // The old window goes before the new one comes.
        self.bytes = Vec::new();
        let read = read_bytes(file, range.start, usize_of(to - range.start)).await?;
        *self =
            Self::window(range.start, read.to_vec(), self.tag).with_unreadable(read.unreadable());
        Ok(())
    }

    /// Whether one of the `count` records at `hint_off` is a valid one of
    /// `batch`: it proves that the entries were durable before it was
    /// written.
    fn prove(&self, batch: u64, count: u16, hint_off: u64) -> bool {
        (0..u64::from(count)).any(|index| {
            matches!(self.slot(hint_off + index * RECORD_U64),
                Slot::Valid(hint) if hint.ident.batch == batch)
        })
    }

    /// The bytes that the long keys of the batch of `count` records at
    /// `hint_off` take in its key area, by its valid records.
    fn long_keys(&self, hint_off: u64, count: u16) -> u64 {
        let idents: Vec<Ident> = (0..u64::from(count))
            .filter_map(|index| match self.slot(hint_off + index * RECORD_U64) {
                Slot::Valid(hint) => Some(hint.ident),
                _ => None,
            })
            .collect();
        key_area_len(&idents)
    }

    /// Mark `ranges` (offsets in `bytes`) as bytes the medium failed to
    /// read: their slots are [`Slot::Unreadable`], never "never written".
    pub(crate) fn with_unreadable(mut self, ranges: &[Range<usize>]) -> Self {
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

    /// Whether a slot at `from` or later holds bytes that are no valid
    /// record: something was written there, and is damaged now.
    fn damaged_from(&self, from: u64) -> bool {
        (from..self.end())
            .step_by(RECORD_SIZE)
            .any(|at| matches!(self.slot(at), Slot::Damaged))
    }

    /// Whether any byte of `range` is one the medium failed to read.
    fn unreadable_in(&self, range: Range<u64>) -> bool {
        self.unreadable
            .iter()
            .any(|bad| bad.start < range.end && range.start < bad.end)
    }

    /// The bytes read at `range` of the hint file, when the window holds
    /// them all and the medium read them.
    pub(crate) fn bytes_at(&self, range: Range<u64>) -> Option<&[u8]> {
        if self.unreadable_in(range.clone()) {
            return None;
        }
        let start = usize_of(range.start.checked_sub(self.base)?);
        self.bytes
            .get(start..start + usize_of(range.end - range.start))
    }

    /// The offset in the hint file of the first slot held.
    pub(crate) fn start(&self) -> u64 {
        self.base
    }

    /// The bytes of `range` of the hint file, which the window holds; what
    /// the medium failed to read is zeros.
    pub(crate) fn span(&self, range: Range<u64>) -> &[u8] {
        &self.bytes[usize_of(range.start - self.base)..usize_of(range.end - self.base)]
    }

    /// The offset in the hint file past the last slot held.
    pub(crate) fn end(&self) -> u64 {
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

    /// The bytes of `range` of the hint file.
    pub(crate) fn held(&self, range: Range<u64>) -> Held<'_> {
        if range.start < self.base || range.end > self.end() {
            return Held::Outside;
        }
        if self.unreadable_in(range.clone()) {
            return Held::Unreadable;
        }
        let start = usize_of(range.start - self.base);
        let end = usize_of(range.end - self.base);
        Held::Bytes(&self.bytes[start..end])
    }

    /// Whether a valid record of a batch after `batch` is at `from` or
    /// later: a later batch exists, so `batch` is not the tail. For the
    /// [`whole`](Self::whole) file only.
    fn later_than(&self, from: u64, batch: u64) -> bool {
        assert!(
            !self.later.is_empty(),
            "a window does not know what follows it"
        );
        let slot = usize_of(from.saturating_sub(self.base) / RECORD_U64).min(self.later.len() - 1);
        self.later[slot] > batch
    }
}

/// Read the entry at `offset`, whole, if the file holds it. An entry that is
/// not intact is read once more, as [`read_decoded`](crate::io::read_decoded)
/// does.
pub(crate) async fn read_entry<F: LocalStorageFile>(
    data: &BlockFile<F>,
    data_len: u64,
    offset: u64,
    tag: u32,
) -> std::io::Result<EntryRead> {
    let first = read_entry_once(data, data_len, offset, tag).await?;
    if matches!(first, EntryRead::Intact(..)) {
        return Ok(first);
    }
    let again = read_entry_once(data, data_len, offset, tag).await?;
    Ok(match again {
        EntryRead::Damaged => first,
        better => better,
    })
}

/// One read of the entry at `offset`.
async fn read_entry_once<F: LocalStorageFile>(
    data: &BlockFile<F>,
    data_len: u64,
    offset: u64,
    tag: u32,
) -> std::io::Result<EntryRead> {
    let body = offset + u64_of(ENTRY_HEADER);
    if body > data_len {
        return Ok(EntryRead::Damaged);
    }
    let head = read_bytes(data, offset, ENTRY_HEADER).await?;
    let Some(header) = EntryHeader::decode(&head, tag) else {
        return Ok(EntryRead::Damaged);
    };
    let key_len = u64::from(header.ident.key_len);
    if body + key_len > data_len {
        return Ok(EntryRead::Damaged);
    }
    let end = (body + key_len + u64::from(header.ident.len)).min(data_len);
    let bytes = read_bytes(data, body, usize_of(end - body)).await?;
    let (key, payload) = bytes.split_at(usize_of(key_len));
    if crc(key) != header.ident.key_crc {
        return Ok(EntryRead::Damaged);
    }
    let key = key.to_vec();
    if u64_of(payload.len()) == u64::from(header.ident.len) && crc(payload) == header.payload_crc {
        Ok(EntryRead::Intact(header, key))
    } else {
        Ok(EntryRead::HeaderOnly(header, key))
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
/// hint block that `hints` holds.
///
/// With the whole file in `hints`, every hint record of a batch witnesses
/// it, the last of its 65 535 too: a batch whose first hint block and first
/// entry are both damaged is still found here, and the scan refuses it as a
/// double fault instead of taking it for the end of the log.
pub(crate) async fn batch_size<F: LocalStorageFile>(
    files: Files<'_, F>,
    hints: &Hints,
    (batch, hint_off, data_off): (u64, u64, u64),
    context: &Context,
) -> Result<(Option<u16>, Option<EntryRead>), OpenError> {
    let count_at = |indexes: Range<u16>| {
        indexes
            .map(|index| (index, hint_off + u64::from(index) * RECORD_U64))
            .take_while(|(_, at)| *at < hints.end())
            .find_map(|(index, at)| {
                let offset = (index == 0).then_some(data_off);
                hint_at(hints.slot(at), batch, index, None, offset).map(|hint| hint.ident.count)
            })
    };
    let first_block = u16::try_from(RECORDS_PER_BLOCK).expect("32 records to a block");
    if let Some(count) = count_at(0..first_block) {
        return Ok((Some(count), None));
    }
    let entry = read_entry(files.data, files.data_len, data_off, context.tag).await?;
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
    /// The first slot whose identity survived nowhere: its hint record and
    /// its entry are both damaged, or both copies of its key are.
    pub both_damaged: Option<u16>,
    /// Some slot's entry has an intact header over a damaged payload.
    pub header_only: bool,
    /// Hint records and key area copies rebuilt from entries: a header
    /// says it all, also over a damaged payload.
    pub rebuilt: u32,
}

/// The long key at `range` of the key area, read from the window when it
/// holds it and from the file otherwise, if it matches `key_crc`.
async fn key_from_area<F: LocalStorageFile>(
    hint: &BlockFile<F>,
    windows: &[Hints],
    range: Range<u64>,
    key_crc: u32,
) -> std::io::Result<Option<Vec<u8>>> {
    let held = windows
        .iter()
        .map(|hints| hints.held(range.clone()))
        .find(|held| !matches!(held, Held::Outside))
        .unwrap_or(Held::Outside);
    let key = match held {
        Held::Bytes(bytes) => bytes.to_vec(),
        Held::Unreadable => return Ok(None),
        Held::Outside => {
            let len = usize_of(range.end - range.start);
            let decode = |key: &[u8]| (crc(key) == key_crc).then(|| key.to_vec());
            let (read, key) = read_decoded(hint, range.start, len, decode).await?;
            return Ok(key.filter(|_| read.unreadable().is_empty()));
        }
    };
    Ok((crc(&key) == key_crc).then_some(key))
}

/// Where one write of a batch is: its hint record, and where its entry and
/// its long key would start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Place {
    pub batch: u64,
    pub index: u16,
    /// The size of the batch, when it is known.
    pub count: Option<u16>,
    pub hint_at: u64,
    pub offset: u64,
    /// Where the next long key of the batch is, from this write on. Nothing
    /// for the first write of a batch: the size of the batch says it
    /// ([`area_at`](Self::area_at)).
    pub key_at: u64,
}

impl Place {
    /// Where the hint blocks of the batch of `count` writes end, and its key
    /// area starts.
    pub(crate) fn slots_end(&self, count: u16) -> u64 {
        self.hint_at - u64::from(self.index) * RECORD_U64 + slot_blocks(count) * BLOCK_U64
    }

    /// Where the next long key of the batch of `count` writes is, from this
    /// write on.
    pub(crate) fn area_at(&self, count: u16) -> u64 {
        if self.index == 0 {
            return self.slots_end(count);
        }
        self.key_at
    }

    /// Where the key of the write `ident` here is, when it is a long one.
    fn long_at(&self, ident: &Ident) -> Option<u64> {
        ident.long_key().then(|| self.area_at(ident.count))
    }
}

/// A slot that its hint record or its entry names.
pub(crate) struct Found {
    pub write: Resolved,
    /// The header of the entry, when the hint record did not serve.
    pub header: Option<EntryHeader>,
}

/// The slot at `at` in the one of `windows` that holds it.
pub(crate) fn slot_in(windows: &[Hints], at: u64) -> Slot {
    windows
        .iter()
        .find(|hints| hints.base <= at && at + RECORD_U64 <= hints.end())
        .map_or(Slot::Zero, |hints| hints.slot(at))
}

/// The write at `place` from its hint record and, for a long key, from the key
/// area. `None` when one of them is damaged.
pub(crate) async fn named_by_hint<F: LocalStorageFile>(
    files: Files<'_, F>,
    windows: &[Hints],
    place: Place,
) -> std::io::Result<Option<Resolved>> {
    let slot = slot_in(windows, place.hint_at);
    let offset = place.offset;
    let Some(hint) = hint_at(slot, place.batch, place.index, place.count, Some(offset)) else {
        return Ok(None);
    };
    let key_at = place.long_at(&hint.ident);
    let key = match (hint.inline_key(), key_at) {
        (Some(key), _) => Some(key.to_vec()),
        (None, Some(start)) => {
            let range = start..start + u64::from(hint.ident.key_len);
            key_from_area(files.hint, windows, range, hint.ident.key_crc).await?
        }
        (None, None) => None,
    };
    Ok(key.map(|key| Resolved {
        ident: hint.ident,
        key,
        offset,
        entry_crc: hint.entry_crc,
        hint_at: place.hint_at,
        key_at,
        damaged: false,
        key_rebuilt: false,
    }))
}

/// The write at `place` from its hint record, or from its entry where the
/// record is damaged (`entry`, or read here). `None` when its identity
/// survived nowhere.
pub(crate) async fn resolve_slot<F: LocalStorageFile>(
    files: Files<'_, F>,
    windows: &[Hints],
    place: Place,
    entry: Option<EntryRead>,
    tag: u32,
) -> std::io::Result<Option<Found>> {
    if let Some(write) = named_by_hint(files, windows, place).await? {
        let header = None;
        return Ok(Some(Found { write, header }));
    }
    let Place {
        batch,
        index,
        count,
        hint_at: at,
        offset,
        ..
    } = place;
    let hint = hint_at(slot_in(windows, at), batch, index, count, Some(offset));
    let entry = match entry {
        Some(entry) => entry,
        None => read_entry(files.data, files.data_len, offset, tag).await?,
    };
    let (header, key, damaged) = match entry {
        EntryRead::Intact(header, key) => (header, key, false),
        EntryRead::HeaderOnly(header, key) => (header, key, true),
        EntryRead::Damaged => return Ok(None),
    };
    if !is_slot(&header, batch, index, count.unwrap_or(header.ident.count))
        || hint.is_some_and(|hint| hint.entry_crc != header.crc)
    {
        return Ok(None);
    }
    let long_at = place.long_at(&header.ident);
    // With the hint record damaged, the key area copy of a long key is
    // checked too, so a scrub rewrites both.
    let area_bad = match long_at {
        Some(start) if hint.is_none() => {
            let range = start..start + u64::from(header.ident.key_len);
            key_from_area(files.hint, windows, range, header.ident.key_crc)
                .await?
                .is_none()
        }
        _ => false,
    };
    Ok(Some(Found {
        write: Resolved {
            ident: header.ident,
            key,
            offset,
            entry_crc: header.crc,
            hint_at: at,
            key_at: long_at,
            damaged,
            // A valid record whose key area copy failed keeps its record:
            // only the key area is rebuilt.
            key_rebuilt: hint.is_some() || area_bad,
        },
        header: Some(header),
    }))
}

/// Resolve each slot of a batch of `count` from its hint record, or from its
/// entry where the record is damaged; stop at the first slot whose identity
/// survived nowhere.
pub(crate) async fn resolve<F: LocalStorageFile>(
    files: Files<'_, F>,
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
    // Where the next long key sits in the batch's key area.
    let mut key_at = hint_off + slot_blocks(count) * BLOCK_U64;
    for index in 0..count {
        let place = Place {
            batch,
            index,
            count: Some(count),
            hint_at: hint_off + u64::from(index) * RECORD_U64,
            offset: out.offset,
            key_at,
        };
        let entry = first_entry.take();
        let Some(Found { write, header }) = resolve_slot(
            files,
            std::slice::from_ref(hints),
            place,
            entry,
            context.tag,
        )
        .await?
        else {
            out.both_damaged = Some(index);
            break;
        };
        if let Some(header) = header {
            check_stamp(&header, context)?;
            out.header_only |= write.damaged;
            out.rebuilt += 1;
        }
        if write.key_at.is_some() {
            key_at += u64::from(write.ident.key_len);
        }
        out.offset += write.ident.footprint();
        out.writes.push(write);
    }
    Ok(out)
}

/// Make `hints` hold the records and the key area of the batch at `place`
/// (its number, then its offsets in the hint and the data file), and tell
/// its size as [`batch_size`] does. The whole file of the last pair holds
/// them already. `limits` is that of [`Hints::cover`].
async fn cover_batch<F: LocalStorageFile>(
    files: Files<'_, F>,
    hints: &mut Hints,
    place: (u64, u64, u64),
    limits: (u64, u64),
    context: &Context,
) -> Result<(Option<u16>, Option<EntryRead>), OpenError> {
    let (_, hint_off, _) = place;
    let first_block = hint_off..hint_off + BLOCK_U64;
    hints.cover(files.hint, first_block, limits).await?;
    // With no size from the first block nor from the first entry, the first
    // write is lost, so the scan of a fenced pair stops here, whatever a
    // record after the window says.
    let size = batch_size(files, hints, place, context).await?;
    if let Some(count) = size.0 {
        let slots_end = hint_off + slot_blocks(count) * BLOCK_U64;
        hints.cover(files.hint, hint_off..slots_end, limits).await?;
        // A damaged record hides the length of its long key: resolve reads
        // from the file what is then outside.
        let keys_end = slots_end + hints.long_keys(hint_off, count);
        hints.cover(files.hint, hint_off..keys_end, limits).await?;
    }
    Ok(size)
}

/// Scan one pair. `first_batch` is the pair's first batch; `fence` is where
/// the next pair's header says it ends (`None`: the last pair, whose tail a
/// crash may have torn). `take` gets the writes of each batch, in order.
///
/// The hint file of a fenced pair is read `window` bytes at a time, or a
/// batch at a time when one is larger: the fence says what the pair holds.
/// The one of the last pair is read whole, because the judge of its tail
/// asks what follows a batch.
pub(crate) async fn scan<F: LocalStorageFile>(
    (data, hint): (&BlockFile<F>, &BlockFile<F>),
    first_batch: u64,
    fence: Option<Fence>,
    window: u64,
    context: &Context,
    mut take: impl FnMut(&[Resolved]) -> Result<(), OpenError>,
) -> Result<FileScan, OpenError> {
    let data_len = blocks_held(data).await? * BLOCK_U64;
    let hint_len = match fence {
        Some(fence) => fence.hint_end.min(blocks_held(hint).await? * BLOCK_U64),
        None => blocks_held(hint).await? * BLOCK_U64,
    };
    let mut hints = match fence {
        Some(_) => Hints::window(0, Vec::new(), context.tag),
        None => Hints::whole(hint, hint_len, context.tag).await?,
    };
    let limits = (hint_len, window);
    let files = Files {
        data,
        data_len,
        hint,
    };

    let mut out = FileScan {
        last_batch: first_batch - 1,
        ..FileScan::default()
    };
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
        let place = (batch, hint_off, data_off);
        let (count, first_entry) = cover_batch(files, &mut hints, place, limits, context).await?;
        let Some(count) = count else {
            // Nothing names this batch: the end of the log, unless something
            // proves it was written.
            if fence.is_some()
                || hints.later_than(hint_off, batch)
                || hints_were_written(files, &hints, (hint_off, data_off)).await?
            {
                // A later batch exists, or the next pair's header says this
                // one is here: its first hint and its first entry are both
                // damaged. Or a hint was written here, or may have been.
                return Err(OpenError::DoubleFault { batch, index: 0 });
            }
            if context.high_water >= batch {
                return Err(OpenError::LostBatch { batch });
            }
            break;
        };
        let slots_end = hint_off + slot_blocks(count) * BLOCK_U64;
        let tail = fence.is_none() && !hints.later_than(slots_end, batch);
        let witnessed = hints.prove(batch, count, hint_off)
            || !tail
            || context.high_water >= batch
            || hints_were_written(files, &hints, (hint_off, data_off)).await?;

        let Slots {
            mut writes,
            offset,
            both_damaged,
            header_only,
            rebuilt,
        } = resolve(
            files,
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
        if tail || rebuilt > 0 {
            check_entries(data, data_len, &mut writes, context).await?;
        }
        let region = slots_end - hint_off + key_area_len(writes.iter().map(|w| &w.ident));
        if tail {
            out.tail
                .extend(tail_rewrite(&writes, hint_off, rebuilt, context.tag));
        } else if rebuilt > 0 {
            let slot_bad = bad_slots(&hints, &writes, batch, count);
            out.repairs
                .extend(hint_repair(&writes, hint_off, &slot_bad, context.tag));
        }
        out.rebuilt += rebuilt;
        take(&writes)?;
        out.last_batch = batch;
        batch += 1;
        hint_off += region;
        data_off = align_up(offset, BLOCK_U64);
    }
    out.data_end = data_off;
    out.hint_end = hint_off;
    Ok(out)
}

/// Whether the last batch, at `hint_off` and `data_off`, had its hints
/// written, or may have had, though none of them is valid.
///
/// The medium failed to read a hint here or past here: a crash leaves no
/// such thing, and the record that names this batch, or a later one, may be
/// there. Or a hint record is damaged beside an entry header that is not
/// zeros: a commit writes its hints once its
/// entries are durable, so a crash that tears the hints leaves every entry
/// whole, and an entry damaged beside them is a second fault.
///
/// The entry header tells such a batch from a crash that tore the zeros a
/// commit grows the hint file with: no entry of the batch is written then.
async fn hints_were_written<F: LocalStorageFile>(
    files: Files<'_, F>,
    hints: &Hints,
    (hint_off, data_off): (u64, u64),
) -> std::io::Result<bool> {
    if hints.unreadable_from(hint_off) {
        return Ok(true);
    }
    if !hints.damaged_from(hint_off) || data_off + u64_of(ENTRY_HEADER) > files.data_len {
        return Ok(false);
    }
    let head = read_bytes(files.data, data_off, ENTRY_HEADER).await?;
    Ok(!head.unreadable().is_empty() || head.iter().any(|byte| *byte != 0))
}

/// Read each entry of a batch that is durable, and mark the damaged ones
/// corrupt: of a tail batch, which no open read yet, and of a batch with
/// rebuilt hints, because the damaged entries say which hint blocks may be
/// written again ([`may_rewrite`]).
///
/// The entries are read in runs ([`runs`](crate::runs)): a full batch of
/// small entries is one read, not two reads per entry.
async fn check_entries<F: LocalStorageFile>(
    data: &BlockFile<F>,
    data_len: u64,
    writes: &mut [Resolved],
    context: &Context,
) -> Result<(), OpenError> {
    let wants: Vec<Want> = writes.iter().map(Resolved::want).collect();
    for range in plan(&wants) {
        let run = read_run(data, data_len, &wants[range.clone()], context.tag).await?;
        for (write, want) in writes[range.clone()].iter_mut().zip(&wants[range]) {
            match run.checked(want, context.tag) {
                Some(entry) => check_stamp(&entry.header, context)?,
                None => write.damaged = true,
            }
        }
    }
    Ok(())
}

/// An entry stamped with a later metainfo than the one that reads back
/// proves the metainfo lost an update.
fn check_stamp(header: &EntryHeader, context: &Context) -> Result<(), OpenError> {
    if stamp_is_later(header.seq_stamp, context.seq_stamp) {
        return Err(OpenError::MetaUpdateLost {
            seq: context.seq_stamp,
            stamp: header.seq_stamp,
            batch: header.ident.batch,
        });
    }
    Ok(())
}

/// The hint region of a batch, encoded: its hint blocks, then its key area.
pub(crate) fn encode_hints(writes: &[Resolved], tag: u32) -> Vec<u8> {
    let count = u16::try_from(writes.len()).expect("bounded by MAX_BATCH_RECORDS");
    let slots = usize_of(slot_blocks(count) * BLOCK_U64);
    let area = usize_of(key_area_len(writes.iter().map(|w| &w.ident)));
    let mut bytes = vec![0; slots + area];
    let mut key_at = slots;
    for (index, write) in writes.iter().enumerate() {
        Hint::new(write.ident, write.offset, write.entry_crc, &write.key)
            .encode(tag, &mut bytes[index * RECORD_SIZE..][..RECORD_SIZE]);
        if write.ident.long_key() {
            bytes[key_at..key_at + write.key.len()].copy_from_slice(&write.key);
            key_at += write.key.len();
        }
    }
    bytes
}

/// Whether each hint record of a batch of `count` writes fails to read
/// back as the record of its write.
pub(crate) fn bad_slots(hints: &Hints, writes: &[Resolved], batch: u64, count: u16) -> Vec<bool> {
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

/// The writes that block `span` of the hint region at `hint_off` names (a
/// hint block those of its records, a key area block those whose keys touch
/// it), each by its index and whether its copy in this block is damaged.
pub(crate) fn named_in(
    writes: &[Resolved],
    hint_off: u64,
    slot_bad: &[bool],
    span: &Range<u64>,
) -> Vec<(usize, bool)> {
    let count = u16::try_from(writes.len()).expect("bounded by MAX_BATCH_RECORDS");
    if span.start < hint_off + slot_blocks(count) * BLOCK_U64 {
        let start = usize_of((span.start - hint_off) / RECORD_U64);
        let end = writes.len().min(start + usize_of(RECORDS_PER_BLOCK));
        return (start..end).map(|index| (index, slot_bad[index])).collect();
    }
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
}

/// Whether a block of the hint file that names the writes `named`
/// ([`named_in`]) may be written again: a crash can tear the write, and must
/// take no identity with it. A copy that is damaged already has nothing to
/// lose. A good one may be the last copy when its entry is damaged, so its
/// block stays as it is until a merge.
pub(crate) fn may_rewrite(named: &[(usize, bool)], entry_intact: impl Fn(usize) -> bool) -> bool {
    named
        .iter()
        .all(|&(index, damaged)| damaged || entry_intact(index))
}

/// The hint region at `hint_off` of a batch that is not the tail, with the
/// blocks that the open writes back: those with a damaged record or key that
/// [may be written again](may_rewrite). A crash between the fence of a tail
/// batch and the write of its hint records leaves such blocks, and so does
/// damage. Until they are written, each of these writes has its entry alone,
/// and one more fault there loses its identity.
fn hint_repair(
    writes: &[Resolved],
    hint_off: u64,
    slot_bad: &[bool],
    tag: u32,
) -> Option<HintRegion> {
    let bytes = encode_hints(writes, tag);
    let parts: Vec<Range<u64>> = (hint_off..hint_off + u64_of(bytes.len()))
        .step_by(usize_of(BLOCK_U64))
        .map(|start| start..start + BLOCK_U64)
        .filter(|span| {
            let named = named_in(writes, hint_off, slot_bad, span);
            named.iter().any(|(_, damaged)| *damaged)
                && may_rewrite(&named, |index| !writes[index].damaged)
        })
        .collect();
    (!parts.is_empty()).then(|| HintRegion {
        at: hint_off,
        bytes,
        writes: writes.to_vec(),
        parts,
        rebuilt: true,
    })
}

/// The hint region of a tail batch at `hint_off` that the open writes back,
/// if any. The rebuilt hints of a tail batch go back to the hint file, also
/// when an entry of the batch is damaged: a merge walks the hint file to
/// find what is live. Several batches in turn can be the tail: a crash lost
/// the hints of each. A damaged entry gets its record back too: this open
/// knows what the entry was, and once more damage reaches its header, the
/// record is all that says so. When nothing was rebuilt, the region goes
/// back still when every entry of the batch is intact: a crash may have torn
/// the rest of the last hint block while every hint record survived, and no
/// read checks those bytes (a torn sector can even read as the zeros it
/// held). Next to a damaged entry it does not: a crash of this write could
/// tear the records of the intact entries, and the next open would then drop
/// the batch or refuse it.
fn tail_rewrite(writes: &[Resolved], hint_off: u64, rebuilt: u32, tag: u32) -> Option<HintRegion> {
    let intact = writes.iter().all(|write| !write.damaged);
    (rebuilt > 0 || intact).then(|| {
        let bytes = encode_hints(writes, tag);
        HintRegion {
            at: hint_off,
            parts: std::iter::once(hint_off..hint_off + u64_of(bytes.len())).collect(),
            bytes,
            writes: writes.to_vec(),
            rebuilt: rebuilt > 0,
        }
    })
}

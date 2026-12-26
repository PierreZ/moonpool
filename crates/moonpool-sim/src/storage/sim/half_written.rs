//! Records that a short write left half written.
//!
//! The disk may move only the first bytes of a write (a short transfer, the
//! last space of a full disk). The program then writes the rest. When its
//! boot ends before that, a record that it wrote in place over its earlier
//! version holds the first bytes of one and the last bytes of the other: it
//! does not read, and no sector of it is damaged.
//!
//! The keys do not show this. The new declaration of a record adopts the
//! bytes of the earlier one (rule 5 of the `record` module), so its key is on
//! the bytes that the write did not reach too. So the disk remembers those
//! bytes, until a later write covers them and is durable: a page cache that
//! goes away takes the covering write with it, and the gap is there again.
//! They count as damaged once the end
//! of the boot is decided, and the end of a boot is priced with them.

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::ops::Range;

use super::state::{FileId, FileState, PendingOpType, StorageState};
use crate::storage::faults::FileCrashReport;
use crate::storage::image::FileImage;
use crate::storage::keys::Key;

/// The bytes that a short write did not move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShortWrite {
    /// The bytes it moved.
    pub(super) moved: Range<u64>,
    /// The rest of it, less what a later write covered.
    pub(super) rest: Vec<Range<u64>>,
    /// What later writes covered of the rest, and is not durable yet.
    covered: Vec<Range<u64>>,
    /// Some of the bytes it moved are durable: a page cache that goes away
    /// does not take the whole write back.
    synced: bool,
    /// The boot that made it ended: nobody will write the rest because of
    /// it.
    pub(super) left: bool,
}

/// A short write whose program still has to write the rest. It may start
/// again before the place where the disk stopped (a journal writes whole
/// blocks), and it writes the same bytes there: they still hold the records
/// that the first write put there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unfinished {
    /// The bytes that the disk moved.
    moved: Range<u64>,
    /// Where the write was to end.
    end: u64,
}

impl Unfinished {
    /// Whether a write of `asked` goes on with it: it starts where the disk
    /// moved bytes, or just after, and ends at the same place.
    fn goes_on(&self, asked: &Range<u64>) -> bool {
        self.end == asked.end && (self.moved.start..=self.moved.end).contains(&asked.start)
    }
}

impl ShortWrite {
    /// The bytes that make a record of `image` half written: the rest of the
    /// write, where it carries the key of a location that the write reached.
    /// A record that the write did not reach is whole.
    fn half_written(&self, image: &FileImage) -> Vec<Range<u64>> {
        let reached: BTreeSet<Key> = image
            .keys()
            .overlapping(self.moved.clone())
            .map(|(_, key)| key)
            .collect();
        self.rest
            .iter()
            .flat_map(|rest| {
                image
                    .keys()
                    .overlapping(rest.clone())
                    .filter(|(_, key)| reached.contains(key))
                    .map(|(run, _)| run.start.max(rest.start)..run.end.min(rest.end))
            })
            .collect()
    }

    /// A later write put `bytes` in the page cache.
    fn cover(&mut self, bytes: &Range<u64>) {
        let covered = self
            .rest
            .iter()
            .map(|rest| rest.start.max(bytes.start)..rest.end.min(bytes.end))
            .filter(|covered| !covered.is_empty());
        self.covered.extend(covered);
        self.rest = self
            .rest
            .iter()
            .flat_map(|rest| super::records::subtract(rest, bytes))
            .collect();
    }

    /// The disk went back to its durable bytes on `sectors`. Gives back
    /// whether some of the write is still there.
    fn take_back(&mut self, sectors: &BTreeSet<u64>) -> bool {
        if !self.synced && sectors_of(&self.moved).all(|sector| sectors.contains(&sector)) {
            return false;
        }
        let covered = std::mem::take(&mut self.covered);
        for bytes in covered.iter().flat_map(split_by_sector) {
            if sectors.contains(&(bytes.start / SECTOR)) {
                self.rest.push(bytes);
            } else {
                self.covered.push(bytes);
            }
        }
        true
    }

    /// Forget what is durable in `image`. Gives back whether some of the
    /// rest is still to come, or can come back.
    fn settle(&mut self, image: &FileImage) -> bool {
        self.synced |= sectors_of(&self.moved).any(|sector| !image.is_dirty(sector));
        let covered = std::mem::take(&mut self.covered);
        self.covered = covered
            .iter()
            .flat_map(split_by_sector)
            .filter(|bytes| image.is_dirty(bytes.start / SECTOR))
            .collect();
        !self.rest.is_empty() || !self.covered.is_empty()
    }
}

/// The bytes of a sector.
const SECTOR: u64 = crate::storage::SECTOR_SIZE as u64;

/// The sectors that `bytes` touch.
pub(super) fn sectors_of(bytes: &Range<u64>) -> Range<u64> {
    bytes.start / SECTOR..bytes.end.div_ceil(SECTOR)
}

/// `bytes` in one part per sector.
pub(super) fn split_by_sector(bytes: &Range<u64>) -> impl Iterator<Item = Range<u64>> + use<> {
    let bytes = bytes.clone();
    sectors_of(&bytes)
        .map(move |sector| bytes.start.max(sector * SECTOR)..bytes.end.min((sector + 1) * SECTOR))
}

impl StorageState {
    /// The bytes of `ip`'s disk that make a record half written, by path:
    /// the ones that a boot left behind, and, when `boot_ends` or when the
    /// end of the running boot is decided, the ones that it still has to
    /// write.
    pub(super) fn half_written(&self, ip: IpAddr, boot_ends: bool) -> Vec<(String, Range<u64>)> {
        let ends = boot_ends || self.kill_decided.contains(&ip) || self.draining.contains(&ip);
        let mut found = Vec::new();
        for (path, file_id, image) in self.images_of(ip) {
            let landed = self
                .files
                .get(&file_id)
                .into_iter()
                .flat_map(|file| &file.short_writes)
                .filter(|short| short.left || ends);
            for short in landed {
                let bytes = short.half_written(image);
                found.extend(bytes.into_iter().map(|bytes| (path.to_string(), bytes)));
            }
        }
        if !ends {
            return found;
        }
        // A short write in flight may land before the boot ends.
        for op in self.pending_ops.values() {
            if op.owner_ip == ip
                && op.op_type == PendingOpType::Write
                && !op.rest.is_empty()
                && let Some(file) = self.files.get(&op.file_id)
            {
                let bytes =
                    short_write(op.offset, op.len, op.rest.clone()).half_written(&file.image);
                found.extend(bytes.into_iter().map(|bytes| (file.path.clone(), bytes)));
            }
        }
        found
    }

    /// The program writes `asked` in `file_id`, and the disk moves `len` bytes
    /// of it. Gives back the ones that an earlier short write put there, when
    /// this write goes on with it ([`Unfinished::goes_on`]).
    pub(super) fn moved_before(
        &self,
        file_id: FileId,
        asked: &Range<u64>,
        len: usize,
    ) -> Range<u64> {
        let stop = asked.start.saturating_add(len as u64);
        let earlier = self.files.get(&file_id).and_then(|file| {
            let mut unfinished = file.unfinished.iter();
            unfinished.find(|short| short.goes_on(asked))
        });
        asked.start..earlier.map_or(asked.start, |short| short.moved.end.min(stop))
    }

    /// The program wrote `asked` in `file_id`, and the disk moved `len` bytes
    /// of it: the program still has to write the rest. A write that goes on
    /// with an earlier short one takes its place, and any other write over
    /// the bytes of that one ends it. A write that failed does neither.
    pub(super) fn note_unfinished(&mut self, file_id: FileId, asked: &Range<u64>, len: usize) {
        let stop = asked.start.saturating_add(len as u64);
        let Some(file) = self.files.get_mut(&file_id) else {
            return;
        };
        if file.unfinished.is_empty() && stop == asked.end {
            return;
        }
        let mut moved = asked.start..stop;
        file.unfinished.retain(|short| {
            if short.goes_on(asked) {
                moved.end = short.moved.end.max(stop);
                return false;
            }
            short.end <= asked.start || asked.end <= short.moved.start
        });
        if stop < asked.end {
            file.unfinished.push(Unfinished {
                moved,
                end: asked.end,
            });
        }
    }

    /// A write of `len` bytes landed at `offset` of `file_id`, and the disk
    /// did not move the bytes `rest` of it.
    pub(super) fn note_landed(
        &mut self,
        file_id: FileId,
        (offset, len): (u64, usize),
        rest: Vec<Range<u64>>,
    ) {
        let Some(file) = self.files.get_mut(&file_id) else {
            return;
        };
        let short = short_write(offset, len, rest);
        let moved = short.moved.clone();
        for earlier in &mut file.short_writes {
            earlier.cover(&moved);
        }
        if !short.rest.is_empty() {
            file.short_writes.push(short);
        }
        let size = crate::storage::SECTOR_SIZE as u64;
        let covered = moved.start.div_ceil(size)..moved.end / size;
        if covered.start < covered.end {
            for (_, rewritten) in file.garbage.range_mut(covered) {
                *rewritten = true;
            }
        }
        self.unit_bytes_landed(file_id, &moved);
    }

    /// The boot of `ip` ended with its page cache: the rest of its short
    /// writes never comes.
    pub(super) fn leave_short_writes(&mut self, ip: IpAddr) {
        self.draining.remove(&ip);
        self.leave_units_of(ip);
        for file in self.files.values_mut().filter(|file| file.owner_ip == ip) {
            file.unfinished.clear();
            for short in &mut file.short_writes {
                short.left = true;
            }
        }
    }

    /// `sectors` of `file_id` hold their durable bytes again, and the other
    /// ones what they held. A short write that is on no other sector is
    /// undone, and a write there that covered the rest of one is gone.
    pub(super) fn take_back_writes(&mut self, file_id: FileId, sectors: &BTreeSet<u64>) {
        if let Some(file) = self.files.get_mut(&file_id) {
            file.short_writes
                .retain_mut(|short| short.take_back(sectors));
            for (sector, rewritten) in &mut file.garbage {
                *rewritten &= !sectors.contains(sector);
            }
            // A write past the durable end is gone, and its length may stay.
            for sector in sectors {
                if file.image.reads_fill_garbage(*sector) {
                    file.garbage.insert(*sector, false);
                }
            }
        }
        if let Some(file) = self.files.get(&file_id) {
            self.records
                .taken_back((file_id, file.image.keys()), sectors);
        }
        self.unit_bytes_taken(file_id, sectors);
        self.settle_short_writes(file_id);
    }

    /// A crash did `report` to `file_id`, whose durable end was at
    /// `durable`: keep the sectors that lost what they held, or never held
    /// anything durable, and do not read as zeros.
    pub(super) fn note_garbage(&mut self, file_id: FileId, durable: u64, report: &FileCrashReport) {
        use crate::storage::faults::CrashOutcome::{KeptNew, KeptOld};
        let end = durable.div_ceil(crate::storage::SECTOR_SIZE as u64);
        if let Some(FileState { image, garbage, .. }) =
            self.files.get_mut(&file_id).map(|file| &mut **file)
        {
            let lost = report
                .resolutions
                .iter()
                .filter(|resolution| match resolution.outcome {
                    KeptNew => false,
                    KeptOld => resolution.sector >= end,
                    _ => true,
                })
                .map(|resolution| resolution.sector);
            for sector in lost.filter(|sector| !image.reads_zeros(*sector)) {
                garbage.insert(sector, false);
            }
        }
    }

    /// What the code gave away in `file_id` and no crash can bring back now is
    /// given away for good. Call it after
    /// [`take_back_writes`](Self::take_back_writes): the sectors that the disk
    /// took back are durable too.
    pub(super) fn settle_given_away(&mut self, file_id: FileId) {
        if let Some(file) = self.files.get(&file_id) {
            let image = &file.image;
            let is_durable = |bytes: &Range<u64>| image.is_durable(bytes);
            self.records.synced((file_id, image.keys()), is_durable);
        }
    }

    /// `file_id` grew. When a truncation became durable with that, what it cut
    /// off is given away for good. Call it before the bytes of the growth take
    /// their keys: a crash can take those back.
    pub(super) fn settle_durable_cut(&mut self, file_id: FileId) {
        if let Some(file) = self.files.get_mut(&file_id)
            && let Some(cut) = file.image.take_durable_cut()
        {
            let is_cut = |bytes: &Range<u64>| bytes.start >= cut;
            self.records.synced((file_id, file.image.keys()), is_cut);
        }
    }

    /// Some sectors of `file_id` are durable now: forget each short write
    /// whose rest is durable, and the garbage that a durable write covers.
    pub(super) fn settle_short_writes(&mut self, file_id: FileId) {
        if let Some(FileState {
            image,
            short_writes,
            garbage,
            ..
        }) = self.files.get_mut(&file_id).map(|file| &mut **file)
        {
            let end = image.size().div_ceil(crate::storage::SECTOR_SIZE as u64);
            garbage.retain(|sector, rewritten| {
                (*sector < end && !*rewritten) || image.is_dirty(*sector)
            });
            short_writes.retain_mut(|short| short.settle(image));
        }
    }
}

/// The write that moved `len` bytes at `offset`, and not `rest`.
fn short_write(offset: u64, len: usize, rest: Vec<Range<u64>>) -> ShortWrite {
    ShortWrite {
        moved: offset..offset.saturating_add(len as u64),
        rest,
        covered: Vec::new(),
        synced: false,
        left: false,
    }
}

/// The sectors of one file that a crash took back to their durable bytes, or
/// lost: the write they held is not there any more.
pub(super) fn sectors_taken_back(report: &FileCrashReport) -> BTreeSet<u64> {
    report
        .resolutions
        .iter()
        .filter(|resolution| !holds_its_write(resolution))
        .map(|resolution| resolution.sector)
        .collect()
}

/// Whether the crash landed the unsynced write of the sector with its keys. A
/// latent fault there damages it; past the durable end it leaves a torn write
/// with no key.
fn holds_its_write(resolution: &crate::storage::faults::SectorResolution) -> bool {
    use crate::storage::faults::CrashOutcome::{KeptNew, LatentFault};
    resolution.outcome == KeptNew || (resolution.outcome == LatentFault && resolution.held)
}

/// The sectors whose unsynced bytes the crash of `report` left on the disk. A
/// clean crash leaves every one.
pub(super) fn sectors_kept(report: &FileCrashReport) -> BTreeSet<u64> {
    report
        .resolutions
        .iter()
        .filter(|resolution| holds_its_write(resolution))
        .map(|resolution| resolution.sector)
        .chain(report.clean_kept.iter().copied())
        .collect()
}

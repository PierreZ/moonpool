//! Observable fault vocabulary of the simulated disk.
//!
//! Coordinates are **file plus flat sector offset**. There is no region, no
//! sub-file namespace, and no database-shaped boundary in the fault model: a
//! file is one byte range, and a fault names where in that range it happened.
//! What the bytes at that offset mean — a journal record, a page, a
//! superblock — belongs to the format written on top, never here.

use std::ops::Range;

/// Sector size of the simulated disk, in bytes.
///
/// The granularity of every sector-scoped fault: corruption, a crash
/// resolution, a targeted EIO. It is the *device's* unit, not the caller's:
/// a database page or a [`BlockFile`](moonpool_core::BlockFile) block is
/// typically several sectors, and neither is a crash-atomicity unit.
pub const SECTOR_SIZE: usize = 512;

/// Which operations a targeted EIO injection applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EioTarget {
    /// Fail reads touching the sectors.
    Read,
    /// Fail writes touching the sectors.
    Write,
    /// Fail both reads and writes touching the sectors.
    ReadWrite,
}

/// Fault family of one recorded storage fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageFaultKind {
    /// A read failed with a simulated I/O error.
    EioRead,
    /// A write failed with a simulated I/O error.
    EioWrite,
    /// A read planted a latent, deterministic sector corruption.
    ReadCorruption,
    /// A write planted a latent, deterministic sector corruption.
    WriteCorruption,
    /// A sector reads wrong for some boots, and then right again.
    WrongRead,
    /// A read was served from the wrong offset.
    MisdirectedRead,
    /// A write landed at the wrong offset in the file.
    MisdirectedWrite,
    /// A write completed but its bytes never reached the disk.
    PhantomWrite,
    /// A file or directory sync failed.
    SyncFailure,
    /// A file's background writeback failed and marked its dirty sectors
    /// clean without making them durable (fsyncgate).
    WritebackError,
    /// A crash lost a write that a sync had reported durable
    /// (barrier-violation family).
    LostSyncedWrite,
    /// A crash lost an unsynced directory entry.
    DirEntryLost,
    /// A write or a `set_len` that grew a file failed with `ENOSPC`: the
    /// disk's [`DiskCapacity`](crate::DiskCapacity) had no room.
    DiskFull,
}

/// One observable fault injected by the simulated disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageFaultRecord {
    /// Path of the affected file, or the directory for a namespace fault.
    pub path: String,
    /// Fault family.
    pub kind: StorageFaultKind,
    /// Affected sector range within the file, when the fault is sector-scoped.
    pub sectors: Option<Range<u64>>,
}

/// Resolution shape of one dirty sector during a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashOutcome {
    /// The sector reverted to its last durable contents.
    KeptOld,
    /// The unsynced write survived intact.
    KeptNew,
    /// The sector reverted to never-written and reads the disk's fill pattern
    /// (zeros or garbage, chosen per file).
    Lost,
    /// The unsynced write landed, but reads return deterministically corrupted
    /// bytes (identical on retry).
    LatentFault,
    /// A sub-sector prefix/suffix mix of old and new bytes (opt-in; weakens
    /// the sector-atomicity clause).
    Shorn,
}

/// Crash resolution of one sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectorResolution {
    /// Sector index within the file.
    pub sector: u64,
    /// How the sector resolved.
    pub outcome: CrashOutcome,
    /// Whether the sector was part of a correlated rollback run.
    pub correlated: bool,
    /// Whether the sector held something durable that a tear can lose, or
    /// got a latent fault, below the file's durable end. A fresh sector (a
    /// write over durable zeros with no key, which overwrote nothing
    /// durable in place) loses only a write that was never durable: a tear
    /// there damages nothing.
    pub held: bool,
}

/// What one crash did to one file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileCrashReport {
    /// Path of the crashed file.
    pub path: String,
    /// The crash was fully clean: every unsynced write survived.
    pub clean: bool,
    /// The sectors a clean crash kept: each one dirty at crash time, now
    /// durable with its new bytes. Empty when the crash was not clean.
    pub clean_kept: Vec<u64>,
    /// Per-sector resolutions of the sectors dirty at crash time.
    pub resolutions: Vec<SectorResolution>,
    /// The durable bytes that kept their old value where the lost write had
    /// put another one, in the sectors that resolved as
    /// [`CrashOutcome::KeptOld`]. Bytes that held nothing durable are left
    /// out: a torn tail, zeros with no key, and all past the durable end.
    pub rolled_back: Vec<Range<u64>>,
    /// The sectors that resolved as [`CrashOutcome::KeptOld`], held something
    /// durable, and lost more than [`rolled_back`](Self::rolled_back) can
    /// tell: they hold no key, or the lost write changed zeros with no key
    /// after its writeback failed.
    pub rolled_back_whole: Vec<u64>,
    /// The file's unsynced length change was reverted, in whole or in part
    /// (an unsynced growth can come back at a length between the two).
    pub length_reverted: bool,
    /// Sectors a sync reported durable that the crash lost anyway — non-empty
    /// only with the barrier-violation family armed.
    pub lost_synced: Vec<u64>,
}

/// Where one process's random storage faults should land more, or less,
/// often: a weight per byte range of a file, and a background weight for
/// every other sector of that disk.
///
/// The simulator is layout-blind: a random fault family hits whatever
/// sector an operation touches, and most of a preallocated file is zeros
/// nobody reads. A harness that knows its layout — a journal's slot table,
/// its last batch, the two copies of a header — supplies the map, and the
/// simulator concentrates damage there. A focus **scales** the probability
/// of every family rolled per sector or per operation (read and write
/// corruption, read and write EIO, phantom writes, sync lies, and the
/// damaging crash outcomes): a weight of 4 makes a sector four times as
/// likely to be hit, 0 makes it immune, and a weight never creates a family
/// the configuration leaves at zero. A misdirected write or read honours
/// only the immunity (of the range it aims at and of the range it reaches),
/// and recovery mode silences every family whatever its weight.
///
/// The random draws are made whatever the weights, so installing or
/// changing a focus never shifts the random stream. A focus belongs to one
/// process's disk (set through
/// [`SimStorageProvider::focus_faults`](crate::SimStorageProvider::focus_faults)):
/// it survives that process's crash and is cleared by a wipe of its storage. Paths are compared after
/// lexical normalization (`./a//b` is `a/b`).
#[derive(Debug, Clone, PartialEq)]
pub struct FaultFocus {
    background: f64,
    /// Per normalized path: `(byte range, weight)`, in insertion order.
    spots: std::collections::BTreeMap<String, Vec<(Range<u64>, f64)>>,
}

impl Default for FaultFocus {
    fn default() -> Self {
        Self::new()
    }
}

impl FaultFocus {
    /// A focus with no spots and a background weight of 1: every sector as
    /// likely as without a focus.
    #[must_use]
    pub fn new() -> Self {
        Self {
            background: 1.0,
            spots: std::collections::BTreeMap::new(),
        }
    }

    /// Weigh every sector no spot covers by `weight` (0 makes them immune).
    /// Negative and non-finite weights count as 0.
    #[must_use]
    pub fn background(mut self, weight: f64) -> Self {
        self.background = sanitize(weight);
        self
    }

    /// Weigh the sectors holding `bytes` of the file at `path` by `weight`.
    /// Where spots overlap, the heaviest wins. Negative and non-finite
    /// weights count as 0.
    #[must_use]
    pub fn spot(mut self, path: &str, bytes: Range<u64>, weight: f64) -> Self {
        if bytes.start < bytes.end {
            self.spots
                .entry(normalize_path(path))
                .or_default()
                .push((bytes, sanitize(weight)));
        }
        self
    }

    /// The weight of `sector` of the file at `path`: the heaviest spot
    /// covering any of its bytes, or the background weight.
    #[must_use]
    pub fn weight(&self, path: &str, sector: u64) -> f64 {
        let size = SECTOR_SIZE as u64;
        let bytes = sector * size..(sector + 1) * size;
        let spots = if is_normal(path) {
            self.spots.get(path)
        } else {
            self.spots.get(&normalize_path(path))
        };
        spots
            .into_iter()
            .flatten()
            .filter(|(range, _)| range.start < bytes.end && bytes.start < range.end)
            .map(|(_, weight)| *weight)
            .reduce(f64::max)
            .unwrap_or(self.background)
    }
}

fn sanitize(weight: f64) -> f64 {
    if weight.is_finite() && weight > 0.0 {
        weight
    } else {
        0.0
    }
}

/// Whether `path` is already in [`normalize_path`]'s form — the engine's
/// resolved paths always are — so a lookup need not allocate.
fn is_normal(path: &str) -> bool {
    !path.is_empty()
        && path
            .split('/')
            .enumerate()
            .all(|(at, part)| !matches!(part, "." | "..") && (!part.is_empty() || at == 0))
        && !path.ends_with('/')
}

/// [`normalize_path`], without an allocation for a path that is in its form.
pub(crate) fn normalized(path: &str) -> std::borrow::Cow<'_, str> {
    if is_normal(path) {
        path.into()
    } else {
        normalize_path(path).into()
    }
}

/// Lexical normalization: empty and `.` components dropped, `..` folded.
pub(crate) fn normalize_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            name => parts.push(name),
        }
    }
    let joined = parts.join("/");
    if path.starts_with('/') {
        format!("/{joined}")
    } else {
        joined
    }
}

/// A probability scaled by a focus weight, still a probability.
pub(crate) fn weighted(probability: f64, weight: f64) -> f64 {
    (probability * weight).min(1.0)
}

/// The sector range one byte range touches.
#[must_use]
pub fn sector_range(offset: u64, len: usize) -> Range<u64> {
    let sector = SECTOR_SIZE as u64;
    offset / sector..(offset + len as u64).div_ceil(sector)
}

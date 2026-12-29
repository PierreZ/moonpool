//! The one authoritative image of one simulated file.
//!
//! Every access path — positioned reads and writes, block transfers,
//! syncs, truncation, crash resolution, targeted fault injection — reaches
//! these bytes. There is deliberately no second byte store for a second API.
//!
//! ## Two images, one barrier
//!
//! A file keeps a `committed` image (the bytes as of the last successful sync)
//! and a `visible` image (what reads observe). A write mutates the visible
//! image and marks its sectors *dirty*; a sync copies the sectors that were
//! dirty when it was issued (`SyncPoint`) into the committed image. On a crash
//! every dirty sector resolves **independently** to one of
//! [`CrashOutcome`]'s shapes, which is exactly the freedom a real disk
//! reserves: writes between two syncs may land in any order, torn at sector
//! granularity, and each sector may be old, new, lost, or damaged.
//!
//! The two images share the pages that they hold the same (`pages`), so a
//! file at rest is in memory one time.
//!
//! ## Failed writeback (fsyncgate)
//!
//! A failed writeback marks dirty sectors *stranded*: clean for every later
//! sync, which no longer flushes them, but still volatile, so a crash
//! resolves them. A write to a stranded sector dirties it again. A sync never
//! stamps a stranded sector, so the oracle below never claims it durable.
//!
//! ## Lost-synced-write oracle
//!
//! At every successful sync each dirty sector is stamped with a CRC of the
//! content the caller was told is durable (`FoundationDB`'s
//! `AsyncFileWriteChecker` pattern); the stamp is dropped when the sector is
//! overwritten. After a crash, a stamped sector whose committed content no
//! longer matches its stamp is a **simulator bug** (hard failure) — unless
//! the opt-in barrier-violation family is armed, in which case it is the
//! expected [`StorageFaultKind::LostSyncedWrite`] it was armed to produce.
//!
//! ## Determinism
//!
//! Faults are applied on read, never stored in the pristine bytes, and every
//! corruption is seeded from the sector it damages: a latent fault flips one
//! bit at a position inside the sector that depends only on the sector index
//! and its content when the fault strikes, and stays there. Re-reading a
//! damaged sector returns the same damaged bytes whatever the range of the
//! read, so a retry never heals and a read split in parts sees the same
//! damage as one whole read. A read that does not cover the damaged byte
//! returns clean bytes. All randomness comes from the simulation's one stream.
//!
//! ## Durable damage
//!
//! The latent-fault and damage marks have a durable copy, as the bytes do.
//! A write clears the marks of the sectors it touches, but only a sync (or a
//! crash that keeps the new bytes) makes that durable. When a crash rolls a
//! sector back to its old bytes, the old marks come back with them, unless
//! the sector's fault weight is zero then: an immune or gated sector stays
//! healed, so a rollback never brings back damage the fault engine refused.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};
use tracing::instrument;

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;

use super::damage::DamageMarks;
use super::{
    StorageConfiguration,
    faults::{CrashOutcome, EioTarget, FileCrashReport, SECTOR_SIZE, SectorResolution, weighted},
    keys::{Key, KeyMap, split_key},
    pages::Pages,
};
use crate::assert_reachable;
use crate::sim::rng::{sim_random, sim_random_bool, sim_random_range};

/// A simple bitset for tracking sector states.
///
/// Used to track which sectors are dirty, damaged, or under a targeted
/// injection. Implements a compact representation using u64 words.
#[derive(Debug, Clone)]
pub struct SectorBitSet {
    bits: Vec<u64>,
    len: usize,
}

impl SectorBitSet {
    /// Create a new bitset with capacity for the given number of sectors.
    ///
    /// All bits are initially unset (false).
    #[must_use]
    pub fn new(num_sectors: usize) -> Self {
        Self {
            bits: vec![0; num_sectors.div_ceil(64)],
            len: num_sectors,
        }
    }

    /// Set the bit for the given sector, if it is in range.
    pub fn set(&mut self, sector: usize) {
        if sector < self.len {
            self.bits[sector / 64] |= 1 << (sector % 64);
        }
    }

    /// Clear the bit for the given sector, if it is in range.
    pub fn clear(&mut self, sector: usize) {
        if sector < self.len {
            self.bits[sector / 64] &= !(1 << (sector % 64));
        }
    }

    /// Check if the bit for the given sector is set. Out-of-range sectors read
    /// as unset.
    #[must_use]
    pub fn is_set(&self, sector: usize) -> bool {
        sector < self.len && (self.bits[sector / 64] & (1 << (sector % 64))) != 0
    }

    /// Return the number of sectors this bitset can track.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Check if the bitset is empty (has zero capacity).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether any sector in the range is set. Checks whole 64-bit words.
    #[must_use]
    pub fn any_in(&self, sectors: Range<u64>) -> bool {
        let len = self.len as u64;
        let (start, end) = (sectors.start.min(len), sectors.end.min(len));
        if start >= end {
            return false;
        }
        let (start, end) = (as_index(start), as_index(end));
        let (first, last) = (start / 64, (end - 1) / 64);
        (first..=last).any(|at| {
            let mut word = self.bits[at];
            if at == first {
                word &= u64::MAX << (start % 64);
            }
            if at == last {
                word &= u64::MAX >> (63 - (end - 1) % 64);
            }
            word != 0
        })
    }

    /// The set sectors, in ascending order. Skips clear words whole.
    pub fn iter_ones(&self) -> impl Iterator<Item = u64> + '_ {
        set_bits(self.bits.iter().copied())
    }

    /// The sectors set here and clear in `other`, in ascending order.
    pub fn iter_ones_without<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = u64> + 'a {
        set_bits(
            self.bits
                .iter()
                .enumerate()
                .map(|(at, word)| word & !other.bits.get(at).copied().unwrap_or(0)),
        )
    }

    /// The number of set bits.
    #[must_use]
    pub fn count_ones(&self) -> u64 {
        self.bits
            .iter()
            .map(|word| u64::from(word.count_ones()))
            .sum()
    }

    /// Clear every bit.
    pub fn clear_all(&mut self) {
        self.bits.iter_mut().for_each(|word| *word = 0);
    }

    /// Resize in place, preserving the bits that still fit. A growth is
    /// amortized constant time, so an appended file stays linear.
    pub(super) fn resize(&mut self, new_len: usize) {
        self.bits.resize(new_len.div_ceil(64), 0);
        if !new_len.is_multiple_of(64)
            && let Some(last) = self.bits.last_mut()
        {
            // Bits past the length are always clear.
            *last &= u64::MAX >> (64 - new_len % 64);
        }
        self.len = new_len;
    }
}

/// The indices of the set bits of `words`, in ascending order.
fn set_bits(words: impl Iterator<Item = u64>) -> impl Iterator<Item = u64> {
    words.enumerate().flat_map(|(at, mut word)| {
        std::iter::from_fn(move || {
            if word == 0 {
                return None;
            }
            let bit = word.trailing_zeros();
            word &= word - 1;
            Some(at as u64 * 64 + u64::from(bit))
        })
    })
}

/// The latent read faults of one image of a file: by offset in the file, a
/// byte that reads wrong, and the bit of it that a read flips.
///
/// Both are fixed when the fault is planted. The bytes beside it can change
/// with no write to the sector (rot, a new length), and the wrong byte must
/// not move with them: it would damage another record, and nobody judged that.
#[derive(Debug, Clone, Default)]
struct LatentFaults(BTreeMap<usize, u8>);

impl LatentFaults {
    /// The bytes and the bits that read wrong in `bytes` of the file.
    fn within(&self, bytes: Range<usize>) -> impl Iterator<Item = (usize, u8)> + '_ {
        self.0
            .range(bytes.start..bytes.end.max(bytes.start))
            .map(|(at, bit)| (*at, *bit))
    }

    /// The bytes and the bits that read wrong in `sector`.
    fn on(&self, sector: u64) -> impl Iterator<Item = (usize, u8)> + '_ {
        self.within(clamp_sector(sector, usize::MAX))
    }

    fn any_on(&self, sector: u64) -> bool {
        self.on(sector).next().is_some()
    }

    fn set(&mut self, (at, bit): (usize, u8)) {
        self.0.insert(at, bit);
    }

    fn clear(&mut self, sector: u64) {
        let ended: Vec<(usize, u8)> = self.on(sector).collect();
        for (at, _) in ended {
            self.0.remove(&at);
        }
    }

    /// The file has `len` bytes now: the faults past them end.
    fn resize(&mut self, len: usize) {
        self.0.split_off(&len);
    }

    /// Hold on `sector` what `from` holds there, in an image of `len` bytes,
    /// and what this holds in `kept`, all inside `sector`.
    fn copy_around(&mut self, from: &Self, sector: u64, len: usize, kept: &[Range<usize>]) {
        let kept: Vec<(usize, u8)> = kept
            .iter()
            .flat_map(|bytes| self.within(bytes.clone()))
            .collect();
        self.clear(sector);
        self.0.extend(from.on(sector).filter(|(at, _)| *at < len));
        self.0.extend(kept);
    }
}

/// What [`FileImage::drop_cache`] took from the file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DroppedCache {
    /// The sectors that read their durable bytes again.
    pub sectors: Vec<u64>,
    /// Those of them whose dropped bytes a sync had reported durable: a lying
    /// sync, whose cost shows here and not at the next crash.
    pub lost_synced: Vec<u64>,
}

/// Deterministic fill for never-written and lost sectors: zeros or per-sector
/// garbage, chosen once per file.
///
/// The garbage is a pure function of `(seed, sector)` — a keyed generator, not
/// a randomness source — so re-reading a lost sector returns the same bytes.
/// Zeros are the dangerous real-world case (SATA `RZAT`, `NVMe` `DLFEAT`,
/// unwritten extents): code that infers "never written" from "reads as zero"
/// must be driven red, so both fills have to happen.
#[derive(Debug, Clone, Copy)]
struct FillPattern {
    garbage: bool,
    seed: u64,
}

impl FillPattern {
    fn sector(self, sector: u64) -> [u8; SECTOR_SIZE] {
        let mut bytes = [0u8; SECTOR_SIZE];
        if self.garbage {
            let mix = self.seed.wrapping_add(sector);
            ChaCha8Rng::seed_from_u64(mix).fill(&mut bytes);
        }
        bytes
    }
}

/// The state one simulated file's bytes are in.
#[derive(Debug)]
pub struct FileImage {
    /// Durable bytes as of the last successful sync.
    committed: Pages,
    /// Bytes reads observe: committed plus everything written since.
    visible: Pages,
    /// Sectors modified since the last successful sync.
    dirty: SectorBitSet,
    /// Sectors a sync lied about: reported durable, left volatile.
    lied: SectorBitSet,
    /// Dirty sectors a failed writeback marked clean without making them
    /// durable: no sync flushes them, a crash still resolves them.
    stranded: SectorBitSet,
    /// The latent read faults (deterministic corruption on read).
    faults: LatentFaults,
    /// The latent read faults of the durable image: what `faults` returns
    /// to when a crash rolls a sector back.
    durable_faults: LatentFaults,
    /// Sectors with a latent sector error: every read touching one fails
    /// with `EIO` until the sector is rewritten.
    unreadable: SectorBitSet,
    /// The latent sector errors of the durable image: what `unreadable`
    /// returns to when a crash rolls a sector back.
    durable_unreadable: SectorBitSet,
    /// Targeted EIO injections.
    eio_read: SectorBitSet,
    eio_write: SectorBitSet,
    /// What a random fault left holding the wrong bytes, until rewritten or
    /// truncated away: what the fault engine reads as a damaged copy.
    damaged: DamageMarks,
    /// The damage marks of the durable image: what `damaged` returns to when
    /// a crash rolls a sector back.
    durable_damaged: DamageMarks,
    /// What a misdirected read asked for in this boot, until rewritten: the
    /// disk holds the right bytes, and the program that read wrong ones may
    /// hold them lost. It forgets that with its boot
    /// ([`end_boot`](Self::end_boot)).
    misread: DamageMarks,
    /// The bytes that cost the program its copy in this boot
    /// ([`refuse`](Self::refuse)): a store that refused its copy on them may
    /// hold that in memory, so a right read in the same boot ends nothing.
    refused_now: DamageMarks,
    /// By offset in the file, the bytes that the disk serves wrong for some
    /// boots ([`corrupt_reads`](Self::corrupt_reads)). The marks say which of
    /// them a write or a rot took over since.
    wrong_reads: BTreeMap<u64, WrongRead>,
    /// Per-sector `(CRC, byte length)` of the content the caller believes
    /// durable. A stamp exists only for sectors a sync claimed: a write to the
    /// sector drops it, a shrink into the sector narrows it to the surviving
    /// prefix, and a grow past it leaves it untouched. The length is the
    /// *protected prefix* of the sector rather than the sector's own length:
    /// the file's last sector is partial, a sector that shrank away with a
    /// surviving truncation must not be mistaken for a damaged one, and a grow
    /// can make a stamped sector longer than what was ever claimed durable.
    oracle: BTreeMap<u64, (u32, usize)>,
    fill: FillPattern,
    /// Sectors with disk space behind them: written, or reserved by
    /// [`allocate`](Self::allocate). A sector that `set_len` added is a hole
    /// and uses no space, as an `ftruncate` growth on Linux does.
    allocated: SectorBitSet,
    /// The sectors of the durable image with disk space behind them: what
    /// comes back when a crash undoes a truncation.
    durable_allocated: SectorBitSet,
    /// The keys of the visible bytes: the record each byte holds, as the
    /// code declared it with `record!` (see [`keys`](super::keys)).
    keys: KeyMap,
    /// The keys of the durable bytes: what a crash brings back.
    durable_keys: KeyMap,
    /// The keys that the last torn write of each sector lost.
    torn_writes: BTreeMap<u64, Vec<TornWrite>>,
    /// The length of the last whole-file sync issued while the file was
    /// shorter than its durable bytes. When the file grows again, the
    /// durable image takes that shrink first, so the bytes that it cut off
    /// can never pass for the ones of the growth.
    cut: Option<usize>,
    /// Where the durable image took that shrink, until
    /// [`take_durable_cut`](Self::take_durable_cut) asks.
    durable_cut: Option<u64>,
}

/// A record in a sector that a crash tore before any of it was durable: the
/// crash took its key, and some of its bytes can still read as written.
#[derive(Debug, Clone)]
struct TornWrite {
    /// The bytes of the record, all in one sector.
    bytes: Range<u64>,
    key: Key,
    /// What the cache held there before the crash.
    held: Vec<u8>,
    /// From the first to the last byte that a fault had made wrong already: a
    /// write that never reached the disk left the old bytes there.
    wrong: Range<u64>,
}

/// One byte that the disk serves wrong for some boots.
#[derive(Debug, Clone, Copy)]
struct WrongRead {
    /// The boots that must still end before it reads right.
    boots: u32,
    /// The program read it wrong.
    seen: bool,
}

/// What a fault flips in the byte at `offset` of a file: at least two bits. A
/// latent fault flips one, and the two never make the right byte together.
fn flip_mask(offset: u64) -> u8 {
    offset.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_le_bytes()[7] | 0b11
}

/// What one sync covers, taken when it is issued
/// ([`FileImage::sync_point`]).
#[derive(Debug, Clone)]
pub struct SyncPoint {
    /// The sectors it flushes, in ascending order.
    sectors: Vec<u64>,
    /// The length of the file.
    len: usize,
    whole_file: bool,
}

impl SyncPoint {
    /// The bytes the disk writes back for it.
    #[must_use]
    pub fn flushed_bytes(&self) -> u64 {
        self.sectors.len() as u64 * SECTOR_SIZE as u64
    }
}

impl FileImage {
    /// Create an image of `size` bytes whose never-written sectors read the
    /// fill pattern chosen for this file.
    ///
    /// `garbage_fill` picks the pattern (drawn by the caller so the image
    /// itself holds no randomness policy), `seed` keys it.
    #[must_use]
    pub fn new(size: u64, seed: u64, garbage_fill: bool) -> Self {
        let fill = FillPattern {
            garbage: garbage_fill,
            seed,
        };
        let mut image = Self {
            committed: Pages::default(),
            visible: Pages::default(),
            dirty: SectorBitSet::new(0),
            lied: SectorBitSet::new(0),
            stranded: SectorBitSet::new(0),
            faults: LatentFaults::default(),
            durable_faults: LatentFaults::default(),
            unreadable: SectorBitSet::new(0),
            durable_unreadable: SectorBitSet::new(0),
            eio_read: SectorBitSet::new(0),
            eio_write: SectorBitSet::new(0),
            damaged: DamageMarks::new(),
            durable_damaged: DamageMarks::new(),
            misread: DamageMarks::new(),
            refused_now: DamageMarks::new(),
            wrong_reads: BTreeMap::new(),
            oracle: BTreeMap::new(),
            fill,
            allocated: SectorBitSet::new(0),
            durable_allocated: SectorBitSet::new(0),
            keys: KeyMap::default(),
            durable_keys: KeyMap::default(),
            torn_writes: BTreeMap::new(),
            cut: None,
            durable_cut: None,
        };
        image.resize_visible(size, true);
        // The initial image *is* the durable one.
        image.resize_durable(image.visible.len());
        image.committed = image.visible.clone();
        image.allocate(size);
        image.dirty.clear_all();
        image
    }

    /// Current (visible) size in bytes.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.visible.len() as u64
    }

    /// Size as of the last successful sync.
    #[must_use]
    pub fn durable_size(&self) -> u64 {
        self.committed.len() as u64
    }

    /// A copy of the durable image: the bytes as of the last successful sync,
    /// with no latent fault applied.
    #[must_use]
    pub fn durable_bytes(&self) -> Vec<u8> {
        self.committed.to_vec()
    }

    /// Number of sectors the visible image spans.
    #[must_use]
    pub fn sectors(&self) -> u64 {
        self.size().div_ceil(SECTOR_SIZE as u64)
    }

    /// Whether a read touching `sectors` is under a targeted EIO injection.
    #[must_use]
    pub fn read_fails(&self, sectors: Range<u64>) -> bool {
        self.eio_read.any_in(sectors)
    }

    /// Whether `sector` holds bytes written since the last sync: the page
    /// cache serves its reads.
    #[must_use]
    pub fn is_dirty(&self, sector: u64) -> bool {
        self.dirty.is_set(as_index(sector))
    }

    /// Whether each byte that `sector` shows is zero.
    pub(crate) fn reads_zeros(&self, sector: u64) -> bool {
        let bounds = self.visible_bounds(sector);
        self.visible[bounds].iter().all(|byte| *byte == 0)
    }

    /// Whether `sector` shows garbage in place of bytes that it never held:
    /// the fill pattern of the file, when it is not zeros.
    pub(crate) fn reads_fill_garbage(&self, sector: u64) -> bool {
        let bounds = self.visible_bounds(sector);
        let len = bounds.len();
        self.fill.garbage && len > 0 && self.visible[bounds] == self.fill.sector(sector)[..len]
    }

    /// Whether a read touching `sectors` meets a latent sector error.
    #[must_use]
    pub fn unreadable_in(&self, sectors: Range<u64>) -> bool {
        self.unreadable.any_in(sectors)
    }

    /// Plant a latent sector error on `sector`: every read touching it
    /// fails with `EIO` until the sector is rewritten, as a disk keeps
    /// failing an unreadable sector until a write remaps it.
    #[instrument(level = "trace", skip(self))]
    pub fn make_unreadable(&mut self, sector: u64) {
        let index = as_index(sector);
        self.unreadable.set(index);
        if !self.dirty.is_set(index) {
            self.durable_unreadable.set(index);
        }
    }

    /// Whether a write touching `sectors` is under a targeted EIO injection.
    #[must_use]
    pub fn write_fails(&self, sectors: Range<u64>) -> bool {
        self.eio_write.any_in(sectors)
    }

    /// Read `buf.len()` bytes from `offset`, applying latent corruption.
    ///
    /// # Errors
    ///
    /// Returns an error if the range runs past the end of the file.
    pub fn read(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        let end = offset.checked_add(buf.len() as u64).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "offset overflow")
        })?;
        if end > self.size() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "read past end of file: offset={offset}, len={}, size={}",
                    buf.len(),
                    self.size()
                ),
            ));
        }
        let start = as_index(offset);
        self.visible.read(start, buf);

        // The read shows a flip only when it covers that byte.
        for (at, bit) in self.faults.within(start..start + buf.len()) {
            buf[at - start] ^= 1 << bit;
        }
        Ok(())
    }

    /// Write `data` at `offset`, extending the file if needed.
    ///
    /// The bytes become visible immediately and durable only at the next
    /// successful [`sync`](Self::sync). The written sectors lose any latent
    /// fault, any lie, and any durability stamp: overwriting destroys the
    /// guarantee the previous content carried. Damaged bytes that it does not
    /// reach stay damaged. Returns whether it rewrote a sector a random fault
    /// had damaged.
    #[instrument(level = "trace", skip(self, data), fields(len = data.len()))]
    pub fn write(&mut self, offset: u64, data: &[u8]) -> bool {
        let end = offset.saturating_add(data.len() as u64);
        if end > self.size() {
            self.resize_visible(end, false);
        }
        let start = as_index(offset);
        self.visible.write(start, data);
        for sector in super::faults::sector_range(offset, data.len()) {
            self.allocated.set(as_index(sector));
        }
        let mut healed = false;
        for sector in super::faults::sector_range(offset, data.len()) {
            let index = as_index(sector);
            healed |= self.damaged.written(sector, &(offset..end));
            healed |= self.misread.written(sector, &(offset..end));
            self.dirty.set(index);
            self.faults.clear(sector);
            self.unreadable.clear(index);
            self.lied.clear(index);
            self.stranded.clear(index);
            self.oracle.remove(&sector);
        }
        healed
    }

    /// Give the bytes of `bytes` the keys of the write that the code meant
    /// to put there: `keys` (each inside `bytes`), and no key elsewhere.
    ///
    /// The engine calls it for every write, where the code meant it to
    /// land, also when the disk lost the write or put it elsewhere: the
    /// damage marks then say that the record is damaged. A sector that
    /// holds no unsynced write (the write never reached it) takes the keys
    /// durably, as a damage mark does.
    pub(crate) fn rekey(&mut self, bytes: Range<u64>, keys: &[(Range<u64>, Key)]) {
        let bytes = bytes.start..bytes.end.min(self.size());
        if bytes.is_empty() {
            return;
        }
        self.keys.clear(bytes.clone());
        for (range, key) in keys {
            let range = range.start.max(bytes.start)..range.end.min(bytes.end);
            self.keys.assign(range, *key);
        }
        for sector in super::faults::sector_range(bytes.start, as_index(bytes.end - bytes.start)) {
            if !self.dirty.is_set(as_index(sector)) {
                self.commit_keys(sector);
            }
        }
    }

    /// Give every run of `old` keys the key `new`, in the bytes that
    /// reads see and in the durable ones: a new declaration of the same
    /// record adopts them.
    pub(crate) fn adopt(&mut self, old: &[Key], new: Key) {
        for map in [&mut self.keys, &mut self.durable_keys] {
            let runs: Vec<Range<u64>> = map
                .runs()
                .filter(|(_, key)| old.contains(key))
                .map(|(run, _)| run)
                .collect();
            for run in runs {
                map.assign(run, new);
            }
            map.forget_holes(old);
        }
    }

    /// The keys that a crash took off `bytes` with a torn write, each with the
    /// parts of the write that still read as they were written and that have
    /// no other key since.
    pub(crate) fn intact_torn_keys(&self, bytes: &Range<u64>) -> Vec<(Range<u64>, Key)> {
        let mut intact = Vec::new();
        for write in self.torn_writes_on(bytes) {
            for part in self.intact_ends(write) {
                let part = part.start.max(bytes.start)..part.end.min(bytes.end);
                let mut held = KeyMap::default();
                for map in [&self.keys, &self.durable_keys] {
                    for (run, key) in map.overlapping(part.clone()) {
                        held.assign(run, key);
                    }
                }
                let free = held.gaps(part);
                intact.extend(free.into_iter().map(|part| (part, write.key)));
            }
        }
        intact
    }

    /// The keys that a crash took off `bytes` with a torn write.
    pub(crate) fn torn_keys_on(&self, bytes: &Range<u64>) -> impl Iterator<Item = Key> {
        self.torn_writes_on(bytes).map(|write| write.key)
    }

    fn torn_writes_on(&self, bytes: &Range<u64>) -> impl Iterator<Item = &TornWrite> {
        let on =
            |write: &&TornWrite| write.bytes.start < bytes.end && bytes.start < write.bytes.end;
        let sectors = bytes.start / SECTOR_SIZE as u64..bytes.end.div_ceil(SECTOR_SIZE as u64);
        (self.torn_writes.range(sectors))
            .flat_map(|(_, writes)| writes)
            .filter(on)
    }

    /// The keys that the torn writes of this file lost.
    pub(crate) fn torn_keys(&self) -> impl Iterator<Item = Key> + '_ {
        (self.torn_writes.values().flatten()).map(|write| write.key)
    }

    /// Give `key` to `bytes`, for reads and in the durable image.
    pub(crate) fn key_again(&mut self, bytes: Range<u64>, key: Key) {
        self.keys.assign(bytes.clone(), key);
        self.durable_keys.assign(bytes, key);
    }

    /// The code keeps the location `key` at `bytes`, and a crash left nothing
    /// of it.
    pub(crate) fn add_hole(&mut self, bytes: &Range<u64>, key: Key) {
        self.keys.add_hole(bytes.clone(), key);
        self.durable_keys.add_hole(bytes.clone(), key);
    }

    /// A write landed: the holes that it covered last with other records are
    /// no longer kept.
    pub(crate) fn take_covered_holes(&mut self) -> Vec<(Range<u64>, Key)> {
        self.keys.take_covered_holes()
    }

    /// The code wrote `bytes` for no record (see
    /// [`KeyMap::overwrite_holes`]).
    pub(crate) fn overwrite_holes(&mut self, bytes: &Range<u64>) -> Vec<(Range<u64>, Key)> {
        self.keys.overwrite_holes(bytes)
    }

    /// The code cut the file to `len` bytes: it keeps nothing past them.
    pub(crate) fn take_holes_past(&mut self, len: u64) -> Vec<(Range<u64>, Key)> {
        self.keys.take_holes_past(len)
    }

    /// The keys that reads see on the bytes from `len` to the end, each with
    /// its bytes.
    pub(crate) fn keys_past(&self, len: u64) -> Vec<(Range<u64>, Key)> {
        self.keys.overlapping(len..self.size().max(len)).collect()
    }

    /// The keys of the bytes that reads see.
    pub(crate) fn keys(&self) -> &KeyMap {
        &self.keys
    }

    /// The keys of the durable bytes.
    pub(crate) fn durable_keys(&self) -> &KeyMap {
        &self.durable_keys
    }

    /// A copy of the visible bytes, with no read fault applied.
    #[cfg(test)]
    pub(crate) fn visible_bytes(&self) -> Vec<u8> {
        self.visible.to_vec()
    }

    /// Whether `sector` carries a damage mark, visible or durable.
    pub(crate) fn damage_marked(&self, sector: u64) -> bool {
        self.damaged.is_marked(sector) || self.durable_damaged.is_marked(sector)
    }

    /// Whether a writeback of `sector` failed and no write or crash settled it
    /// since: the program reads its bytes, and the disk does not hold them.
    pub(crate) fn is_stranded(&self, sector: u64) -> bool {
        self.stranded.is_set(as_index(sector))
    }

    /// Resize the visible image; the new length is durable only at the next
    /// sync.
    #[instrument(level = "trace", skip(self))]
    pub fn set_len(&mut self, new_len: u64) {
        let old_len = self.size();
        let old_sectors = self.sectors();
        self.resize_visible(new_len, false);
        // Sectors that fell off the end carry nothing forward. The length
        // change itself is unsynced metadata: the crash model resolves it
        // against the durable length.
        for sector in self.sectors()..old_sectors {
            self.oracle.remove(&sector);
        }
        if new_len < old_len {
            self.narrow_tail_stamp(new_len);
        }
    }

    /// The length of a truncation that became durable when the file grew
    /// again: no crash brings back what it cut off. Answers one time.
    pub(crate) fn take_durable_cut(&mut self) -> Option<u64> {
        self.durable_cut.take()
    }

    /// What a sync issued now makes durable: the sectors it flushes and the
    /// length. `range` is `None` for the whole file, or the `(offset, len)` of
    /// a range sync (`RWF_DSYNC`), which flushes only the sectors it touches.
    /// [`sync`](Self::sync) applies it when the disk completes the operation.
    pub fn sync_point(&mut self, range: Option<(u64, usize)>) -> SyncPoint {
        if range.is_none() && self.visible.len() < self.committed.len() {
            self.cut = Some(self.visible.len());
        }
        let touched = range.map(|(offset, len)| super::faults::sector_range(offset, len));
        SyncPoint {
            sectors: self
                .dirty
                .iter_ones_without(&self.stranded)
                .filter(|sector| touched.as_ref().is_none_or(|range| range.contains(sector)))
                .collect(),
            len: self.visible.len(),
            whole_file: range.is_none(),
        }
    }

    /// Make durable what was written before `point`: the barrier.
    ///
    /// A write or a growth that completed after the sync was issued stays
    /// volatile, and a crash resolves it like any other unsynced write. One
    /// late write is durable all the same, as the barrier allows: the bytes
    /// it put inside a sector that this sync flushes, because the sector is
    /// flushed as it is now.
    ///
    /// A whole-file sync also makes the length durable. A range sync only
    /// grows the durable length to cover its sectors (the size is metadata
    /// that the data needs): a dirty sector outside the range stays volatile,
    /// and a shrink that the range does not reach stays unsynced. Bytes that
    /// the durable length gains and that no sync flushed read the fill
    /// pattern in the durable image, never zeros.
    ///
    /// Returns the sectors this sync *lied* about: reported durable while
    /// leaving them volatile (the opt-in barrier-violation family).
    #[instrument(level = "trace", skip_all)]
    pub fn sync(
        &mut self,
        point: &SyncPoint,
        config: &StorageConfiguration,
        weight: &dyn Fn(u64) -> f64,
    ) -> Vec<u64> {
        let sectors: Vec<u64> = point
            .sectors
            .iter()
            .copied()
            .filter(|sector| self.is_flushable(*sector))
            .collect();
        let size = self.visible.len();
        let len = point.len.min(size);
        let end_of = |sector: Option<&u64>, len| sector.map_or(0, |s| clamp_sector(*s, len).end);
        let covered = if point.whole_file {
            self.committed.len().max(point.len)
        } else {
            end_of(point.sectors.last(), point.len)
        };
        let durable_len = if size < covered.min(self.committed.len()) {
            // The file is shorter than what this sync covers: so is the
            // durable image from now on.
            size
        } else {
            let reached = if point.whole_file {
                len
            } else {
                end_of(sectors.last(), len)
            };
            // A sync issued later can complete first: this one keeps the
            // bytes past `len` that it made durable.
            reached.max(self.committed.len())
        };
        if durable_len != self.committed.len() {
            self.resize_durable(durable_len);
        }
        if point.whole_file && size >= point.len {
            // No sector holds a hole past the end that reads see, so the sync
            // of the length makes it durable that the code cut one off. A
            // sector before that end carries its holes when it is flushed.
            self.durable_keys.copy_holes_past(&self.keys, size as u64);
        }
        if self
            .flushable_sectors()
            .iter()
            .any(|sector| point.whole_file && point.sectors.binary_search(sector).is_err())
        {
            assert_reachable!("disk: a write issued after a sync stayed volatile");
        }
        let mut lied = Vec::new();
        for sector in sectors {
            self.flush_sector(sector, config, weight, &mut lied);
        }
        lied
    }

    /// Resize the durable image, its marks included. The bytes it gains read
    /// the fill pattern until a flush covers them.
    fn resize_durable(&mut self, len: usize) {
        let old_len = self.committed.len();
        self.committed.resize(len);
        if len < old_len {
            self.durable_keys.take_holes_past(len as u64);
        }
        fill_extension(&mut self.committed, old_len, self.fill);
        self.durable_keys.truncate(len as u64);
        self.durable_damaged.resize(len as u64);
        let sectors = len.div_ceil(SECTOR_SIZE);
        self.durable_faults.resize(len);
        self.durable_unreadable.resize(sectors);
        self.durable_allocated.resize(sectors);
    }

    /// Flush one sector to the durable image, or lie about it.
    ///
    /// Only the bytes inside the durable length are flushed. When a growth
    /// made the sector longer since, it stays dirty, with the flushed prefix
    /// stamped, as after a growth of a synced file.
    fn flush_sector(
        &mut self,
        sector: u64,
        config: &StorageConfiguration,
        weight: &dyn Fn(u64) -> f64,
        lied: &mut Vec<u64>,
    ) {
        let range = self.shared_bounds(sector);
        if range.is_empty() {
            return;
        }
        let index = as_index(sector);
        let lie_probability = config.barrier_violation_probability;
        let lie = lie_probability > 0.0
            && sim_random::<f64>() < weighted(lie_probability, weight(sector));
        self.oracle
            .insert(sector, (self.held_crc(false, range.clone()), range.len()));
        if lie {
            assert_reachable!("disk: sync lied, a synced write was left volatile");
            self.lied.set(index);
            lied.push(sector);
        } else {
            self.committed.take(&self.visible, range.clone());
            self.commit_keys(sector);
            self.heal_immune(sector, weight);
            self.commit_marks(sector, &range);
            if range == self.visible_bounds(sector) {
                self.dirty.clear(index);
            }
            self.lied.clear(index);
        }
    }

    /// Whether a sync has sectors to flush.
    #[must_use]
    pub fn has_flushable(&self) -> bool {
        self.dirty
            .iter_ones_without(&self.stranded)
            .next()
            .is_some()
    }

    /// Fail the background writeback of every sector a sync would flush
    /// (fsyncgate).
    ///
    /// The sectors become clean for every later sync but stay volatile, so a
    /// retried sync reports success for bytes a crash can still lose. With
    /// `revert` the cache also drops the new bytes and reads return the
    /// durable ones; a sector without a whole durable copy (past the durable
    /// end), one a sync lied about, or an immune one (weight 0) whose
    /// durable bytes are wrong stays volatile instead. A sector whose write
    /// left it as it was (`write_left_alone`)
    /// loses nothing: the device holds those bytes, so the write counts as
    /// landed, with its keys. It does so only when no other sector of its
    /// declarations is lost: half of a record that lands would take the keys
    /// of what it replaced. Returns the sectors that the failure touched.
    #[instrument(level = "trace", skip(self, weight))]
    pub fn fail_writeback(&mut self, revert: bool, weight: &dyn Fn(u64) -> f64) -> Vec<u64> {
        let (same, sectors) = self.lost_by_writeback();
        for sector in same {
            assert_reachable!("disk: a failed writeback of the same bytes loses nothing");
            self.commit_sector(sector);
        }
        for &sector in &sectors {
            let index = as_index(sector);
            let shared = self.shared_bounds(sector);
            let whole = !shared.is_empty() && shared == self.visible_bounds(sector);
            let revert = revert && !self.must_heal(sector, weight);
            if revert && whole && !self.lied.is_set(index) {
                self.visible.take(&self.committed, shared);
                self.revert_keys(sector);
                // The sector reads its durable bytes again, so it takes
                // their marks back: a rot the dropped write had healed, or
                // covered, is there again.
                self.roll_back_marks(sector, weight);
                self.dirty.clear(index);
            } else {
                self.stranded.set(index);
            }
        }
        sectors
    }

    /// The sectors of a writeback that fails: those that lose nothing by it
    /// (see [`fail_writeback`](Self::fail_writeback)), and the others.
    fn lost_by_writeback(&self) -> (Vec<u64>, Vec<u64>) {
        // An earlier failure took the stranded sectors: a record with a part
        // there is lost already.
        self.lost_of(
            self.flushable_sectors(),
            self.stranded.iter_ones().collect(),
        )
    }

    /// Of `sectors`, whose unsynced writes the disk drops together: those
    /// that lose nothing by it, and the others. The writes on `gone` are
    /// lost already.
    fn lost_of(&self, sectors: Vec<u64>, gone: Vec<u64>) -> (Vec<u64>, Vec<u64>) {
        let (mut same, mut lost): (Vec<u64>, Vec<u64>) = sectors
            .into_iter()
            .partition(|sector| self.write_left_alone(*sector));
        // A sector that is lost takes the ones of its declarations along,
        // and these the ones of theirs.
        let mut torn = BTreeSet::new();
        let mut next = [lost.clone(), gone].concat();
        while !next.is_empty() {
            torn.extend(next.iter().flat_map(|sector| self.declared_on(*sector)));
            (next, same) = same
                .into_iter()
                .partition(|sector| !self.declared_on(*sector).is_disjoint(&torn));
            lost.extend(&next);
        }
        lost.sort_unstable();
        (same, lost)
    }

    /// The numbers of the declarations that key bytes of `sector`.
    fn declared_on(&self, sector: u64) -> BTreeSet<u64> {
        let bytes = self.visible_bounds(sector);
        let keys = self.keys.overlapping(bytes.start as u64..bytes.end as u64);
        keys.map(|(_, key)| split_key(key).0).collect()
    }

    /// The bytes that a write of `data` at `offset`, which the disk did not
    /// do, leaves wrong: not the ones of a sector that already reads as the
    /// write meant, with no fault. A store reads those as right and never
    /// writes them again.
    pub(crate) fn missed_by(&self, offset: u64, data: &[u8]) -> Vec<Range<u64>> {
        let size = SECTOR_SIZE as u64;
        let end = offset + data.len() as u64;
        let mut missed = Vec::new();
        let mut start = offset;
        while start < end {
            let sector = start / size;
            let bytes = start..end.min((sector + 1) * size);
            let held = self.visible.get(as_index(bytes.start)..as_index(bytes.end));
            let meant = &data[as_index(start - offset)..as_index(bytes.end - offset)];
            let index = as_index(sector);
            let faulty = self.faults.any_on(sector)
                || self.unreadable.is_set(index)
                || self.damage_overlaps(bytes.clone());
            start = bytes.end;
            if faulty || held != Some(meant) {
                missed.push(bytes);
            } else {
                assert_reachable!("disk: a write that never landed changed nothing");
            }
        }
        missed
    }

    /// Drop the cache's clean copies (`posix_fadvise(DONTNEED)`): every
    /// stranded sector (a write since clears the mark) reads its durable
    /// bytes from here on, and the part of it past the durable end reads
    /// the fill pattern, as a never-written extent does. A sector a sync
    /// will flush stays. A sector whose durable bytes are the ones of its
    /// write loses nothing, as in [`fail_writeback`](Self::fail_writeback):
    /// it keeps the keys of the write.
    ///
    /// A dropped sector that a sync lied about loses what the sync reported
    /// durable, unless the device holds the same bytes. That is judged here, as
    /// at a crash: nothing holds the lost bytes any more, and the store can
    /// read the old ones at once.
    ///
    /// On an immune sector (weight 0) whose durable bytes are wrong, the write
    /// landed after all, as at a crash.
    #[instrument(level = "trace", skip(self, weight))]
    pub fn drop_cache(&mut self, weight: &dyn Fn(u64) -> f64) -> DroppedCache {
        let stranded = self.stranded.iter_ones();
        let (heals, stranded) = stranded.partition(|sector| self.must_heal(*sector, weight));
        let heals: Vec<u64> = heals;
        for sector in heals {
            self.land_stranded(sector);
            // The part past the durable end is in the cache alone.
            if self.shared_bounds(sector) != self.visible_bounds(sector) {
                self.dirty.set(as_index(sector));
            }
        }
        let (same, dropped) = self.lost_of(stranded, Vec::new());
        for sector in same {
            assert_reachable!("disk: a stranded write of the same bytes loses nothing");
            self.land_stranded(sector);
        }
        let mut lost_synced = Vec::new();
        for &sector in &dropped {
            let taken = self.rolled_back_in(sector);
            let whole = taken.is_empty() || self.loses_the_whole(sector, true);
            let shared = self.shared_bounds(sector);
            let visible = self.visible_bounds(sector);
            let fill = self.fill.sector(sector);
            self.visible.take(&self.committed, shared.clone());
            let past = visible.start + shared.len()..visible.end;
            self.visible[past].copy_from_slice(&fill[shared.len()..visible.len()]);
            self.revert_keys(sector);
            self.stranded.clear(as_index(sector));
            // The sector reads its durable bytes again, so it takes their
            // marks back: a rot the dropped write had healed is there again.
            self.roll_back_marks(sector, weight);
            // Whole on the device: nothing left to resolve. A tail past the
            // durable end stays dirty, its length still volatile.
            if shared == self.visible_bounds(sector) {
                self.dirty.clear(as_index(sector));
            }
            if self.lied.is_set(as_index(sector)) {
                self.lied.clear(as_index(sector));
                let stamp = self.oracle.get(&sector).copied();
                if stamp.is_some_and(|stamp| self.keeps_stamp(sector, stamp) == Some(false)) {
                    assert_reachable!("disk: a dropped cache lost a synced write");
                    self.oracle.remove(&sector);
                    if whole {
                        self.mark_durably(sector);
                    }
                    for bytes in taken {
                        self.damaged.mark_bytes(sector, bytes.clone());
                        self.durable_damaged.mark_bytes(sector, bytes);
                    }
                    lost_synced.push(sector);
                }
            }
        }
        DroppedCache {
            sectors: dropped,
            lost_synced,
        }
    }

    /// The device holds the bytes of the stranded `sector` after all: a sync
    /// made the length durable, and the fill there is what the write put, or
    /// the write healed a sector that gets no fault.
    fn land_stranded(&mut self, sector: u64) {
        self.commit_sector(sector);
        self.stranded.clear(as_index(sector));
    }

    /// Give one sector its durable marks again, when it reads its durable
    /// bytes: a sector's marks always describe the bytes it reads.
    fn restore_marks(&mut self, sector: u64) {
        let index = as_index(sector);
        self.faults
            .copy_around(&self.durable_faults, sector, self.visible.len(), &[]);
        copy_bit(&self.durable_unreadable, &mut self.unreadable, index);
        self.damaged.copy_sector(&self.durable_damaged, sector);
        // The durable image can be longer: a shrink not yet durable.
        self.damaged.resize(self.visible.len() as u64);
    }

    /// Resolve a crash: every sector dirty at this instant lands old, new,
    /// lost, damaged, or shorn, independently. A clean crash lands every
    /// dirty sector new, except a stranded one, whose writeback already
    /// failed: it keeps its durable bytes.
    ///
    /// # Panics
    ///
    /// Panics when a sector a sync reported durable changed across the crash
    /// while the barrier-violation family is not armed — that is a simulator
    /// bug, never legal disk behaviour.
    #[instrument(level = "trace", skip(self, config, weight))]
    pub fn crash(
        &mut self,
        path: &str,
        config: &StorageConfiguration,
        barrier_violation_armed: bool,
        weight: &dyn Fn(u64) -> f64,
    ) -> FileCrashReport {
        self.crash_with(
            path,
            config,
            (barrier_violation_armed, true),
            weight,
            &BTreeSet::new(),
        )
    }

    /// [`crash`](Self::crash), where `fresh` names the dirty sectors below
    /// the durable end whose tear loses only a write that was never
    /// durable (the fault engine decides them:
    /// `StorageState::fresh_sectors`). Such a sector is a torn tail: it
    /// keeps no key of the write it lost and no damage mark, unless it
    /// draws a latent fault, which the engine judges apart: `fresh_latent`
    /// says whether it may strike; when it may not, the sector loses its
    /// bytes instead.
    pub(crate) fn crash_with(
        &mut self,
        path: &str,
        config: &StorageConfiguration,
        (barrier_violation_armed, fresh_latent): (bool, bool),
        weight: &dyn Fn(u64) -> f64,
        fresh: &BTreeSet<u64>,
    ) -> FileCrashReport {
        let mut report = FileCrashReport {
            path: path.to_string(),
            ..FileCrashReport::default()
        };

        // Where the bytes a sync made durable end: past it, or on a
        // `fresh` sector, a crash leaves a torn write that was never
        // durable, never damage to durable bytes.
        let durable_end = self.committed.len() as u64;
        // The unsynced length change resolves first: the new length either
        // survives or the file reverts to its last durable length.
        self.resolve_length(config, weight, &mut report);

        let dirty = self.dirty_sectors();
        let lied: Vec<u64> = dirty
            .iter()
            .copied()
            .filter(|s| self.lied.is_set(as_index(*s)))
            .collect();

        if sim_random::<f64>() < config.clean_crash_probability {
            assert_reachable!("disk crash: clean crash preserved every unsynced write");
            report.clean = true;
            report.clean_kept = self.keep_unstranded(dirty.clone(), weight);
        } else {
            let window = correlated_window(&dirty, config);
            let mut correlated_fired = false;
            for &sector in &dirty {
                let in_window = window.as_ref().is_some_and(|w| w.contains(&sector));
                correlated_fired |= in_window;
                let index = as_index(sector);
                let protected = self.protected_prefix(sector) > 0;
                let (outcome, cut) = choose_outcome(
                    config,
                    sector,
                    self.lied.is_set(index),
                    in_window,
                    protected,
                    weight,
                );
                let outcome = self.keep_or_roll_back(sector, outcome, weight);
                let start = sector * SECTOR_SIZE as u64;
                let fresh = start < durable_end && fresh.contains(&sector);
                let durable = start < durable_end && !fresh;
                // A latent fault commits the write with its keys and
                // corrupts it: a store reads a record that landed whole and
                // is corrupt, not a torn tail. The engine judged it apart
                // (`fresh_latent`).
                let outcome = if outcome == CrashOutcome::LatentFault && fresh && !fresh_latent {
                    assert_reachable!("disk crash: a refused latent fault lost a fresh write");
                    CrashOutcome::Lost
                } else {
                    outcome
                };
                let written = (!durable).then(|| self.written_in(sector));
                let outcome = self.apply_outcome(sector, outcome, cut);
                let rolled_back = if outcome == CrashOutcome::KeptOld {
                    self.take_back(sector, durable, weight, &mut report)
                } else {
                    Vec::new()
                };
                let torn_tail =
                    start >= durable_end || (fresh && outcome != CrashOutcome::LatentFault);
                if torn_tail && outcome != CrashOutcome::KeptNew {
                    // No durable byte was there to damage: what the crash
                    // leaves is a torn write, with no key of the write it
                    // lost (a read may still meet a latent fault there). A
                    // sector kept new keeps its marks: an earlier fault on
                    // it stays visible.
                    self.damaged.clear(sector);
                    self.durable_damaged.clear(sector);
                    self.durable_keys.clear(start..start + SECTOR_SIZE as u64);
                    self.note_torn(sector, written.unwrap_or_default());
                } else {
                    // A growth that survived put the fill pattern past the
                    // durable end: those bytes had no old value.
                    report.rolled_back.extend(
                        rolled_back
                            .into_iter()
                            .map(|bytes| bytes.start..bytes.end.min(durable_end))
                            .filter(|bytes| !bytes.is_empty()),
                    );
                }
                note_outcome_reachable(outcome, self.fill.garbage);
                report.resolutions.push(SectorResolution {
                    sector,
                    outcome,
                    // A run's sector that kept its write is no rollback.
                    correlated: in_window && outcome != CrashOutcome::KeptNew,
                    held: durable || (fresh && outcome == CrashOutcome::LatentFault),
                });
            }
            if correlated_fired {
                assert_reachable!("disk crash: correlated rollback of a sector run");
            }
        }

        for sector in dirty {
            self.heal_immune(sector, weight);
        }

        // Converge: the surviving durable image is what the reboot sees.
        self.visible = self.committed.clone();
        self.keys.clone_from(&self.durable_keys);
        self.resize_bitsets();
        for sector in self.durable_allocated.iter_ones() {
            self.allocated.set(as_index(sector));
        }
        self.faults.clone_from(&self.durable_faults);
        self.unreadable.clone_from(&self.durable_unreadable);
        self.damaged.clone_from(&self.durable_damaged);
        self.dirty.clear_all();
        self.lied.clear_all();
        self.stranded.clear_all();
        self.cut = None;

        report.lost_synced = self.oracle_sweep(path, &lied, barrier_violation_armed);
        for sector in &report.lost_synced {
            self.mark_durably(*sector);
        }
        report
    }

    /// Land every dirty sector new, except a stranded one, whose writeback
    /// already failed: it keeps its durable bytes and their marks (but see
    /// [`must_heal`](Self::must_heal)), and the keys of the write when those
    /// bytes are the ones it put. Returns the sectors that landed new.
    fn keep_unstranded(&mut self, dirty: Vec<u64>, weight: &dyn Fn(u64) -> f64) -> Vec<u64> {
        let mut kept = Vec::new();
        let stranded = dirty.iter().copied();
        let stranded = stranded.filter(|sector| self.stranded.is_set(as_index(*sector)));
        let (same, _) = self.lost_of(stranded.collect(), Vec::new());
        for sector in same {
            assert_reachable!("disk: a stranded write of the same bytes loses nothing");
            self.land_stranded(sector);
        }
        for sector in dirty {
            if self.stranded.is_set(as_index(sector)) && !self.must_heal(sector, weight) {
                self.roll_back_marks(sector, weight);
            } else {
                self.commit_sector(sector);
                kept.push(sector);
            }
        }
        kept
    }

    /// For an unsynced growth, half of the time (one draw), a sector
    /// boundary strictly between the durable and the visible length (one
    /// more draw): the length that writeback reached. `None` for a shrink,
    /// or when no boundary lies between the two lengths.
    fn partial_growth_length(&self) -> Option<usize> {
        let durable = self.committed.len();
        let first =
            durable.div_ceil(SECTOR_SIZE) + usize::from(durable.is_multiple_of(SECTOR_SIZE));
        let last = self.visible.len().saturating_sub(1) / SECTOR_SIZE;
        if self.visible.len() <= durable || first > last || !sim_random_bool(0.5) {
            return None;
        }
        let boundary = sim_random_range(first as u64..last as u64 + 1);
        Some(as_index(boundary) * SECTOR_SIZE)
    }

    /// Resolve a kill that keeps the page cache: the machine stays up, so
    /// every dirty sector lands new and an unsynced length change survives.
    ///
    /// A stranded sector, whose writeback already failed, stays as it is:
    /// the kernel marked it clean, so no writeback lands it, and it stays in
    /// the cache, so the next process reads the bytes the device never got
    /// (fsyncgate). It stays volatile: a later [`crash`](Self::crash)
    /// resolves it (a clean crash returns it to its durable bytes), and
    /// only [`drop_cache`](Self::drop_cache) or a write ends it. A sector
    /// that a sync lied about before the writeback failed keeps its lie and
    /// its stamp, for that crash to judge. Draws nothing.
    #[instrument(level = "trace", skip(self))]
    pub fn keep_cache(&mut self, path: &str, barrier_violation_armed: bool) -> FileCrashReport {
        let mut report = FileCrashReport {
            path: path.to_string(),
            clean: true,
            ..FileCrashReport::default()
        };
        if self.visible.len() != self.committed.len() {
            self.resize_durable(self.visible.len());
        }
        self.cut = None;
        // A sector a sync lied about and a writeback then stranded keeps
        // its lie with its place in the cache.
        let lied: Vec<u64> = self.lied.iter_ones_without(&self.stranded).collect();
        // A clean sector reads its durable bytes and carries its durable
        // marks already, so only the dirty ones change.
        for sector in self.flushable_sectors() {
            self.commit_sector(sector);
            report.clean_kept.push(sector);
        }
        if self.stranded.iter_ones().next().is_some() {
            assert_reachable!("disk: a kill kept sectors that a failed writeback stranded");
        }
        report.lost_synced = self.oracle_sweep(path, &lied, barrier_violation_armed);
        for sector in &report.lost_synced {
            self.mark_durably(*sector);
        }
        report
    }

    /// Plant a latent read fault on `sectors`: reads return deterministically
    /// corrupted bytes until the sectors are rewritten. A sector that has one
    /// keeps it: another in its place would repair the byte of the first.
    #[instrument(level = "trace", skip(self))]
    pub fn corrupt(&mut self, sectors: Range<u64>) {
        for sector in sectors {
            let held = self.visible_bounds(sector);
            let new = || {
                latent_flip(sector, &self.visible[held.clone()])
                    .map(|(at, bit)| (held.start + at, bit))
            };
            if !self.faults.any_on(sector)
                && let Some(flip) = new()
            {
                self.faults.set(flip);
            }
            if !self.dirty.is_set(as_index(sector)) {
                for flip in self.faults.on(sector) {
                    self.durable_faults.set(flip);
                }
            }
        }
    }

    /// Plant a random latent fault on `sector`: [`corrupt`](Self::corrupt),
    /// with the mark of the one byte that reads wrong.
    pub(crate) fn plant_latent(&mut self, sector: u64) {
        self.corrupt(sector..sector + 1);
        for (at, _) in self.faults.on(sector) {
            self.damaged.mark_latent(at as u64);
            if !self.dirty.is_set(as_index(sector)) {
                self.durable_damaged.mark_latent(at as u64);
            }
        }
    }

    /// Mark `sectors` as damaged by a random fault (see
    /// [`damaged_sectors`](Self::damaged_sectors)).
    pub fn mark_damaged(&mut self, sectors: Range<u64>) {
        for sector in sectors {
            self.damaged.mark_whole(sector);
            if !self.dirty.is_set(as_index(sector)) {
                self.durable_damaged.mark_whole(sector);
            }
        }
    }

    /// Mark exactly `bytes` as damaged: [`damage_overlaps`](Self::damage_overlaps)
    /// does not count the other bytes of their sectors, and a write heals
    /// only the ones it covers. Durable where the sector holds no unsynced
    /// write.
    pub fn mark_damaged_bytes(&mut self, bytes: Range<u64>) {
        for (sector, within) in by_sector(bytes) {
            if !self.dirty.is_set(as_index(sector)) {
                self.durable_damaged.mark_bytes(sector, within.clone());
            }
            self.damaged.mark_bytes(sector, within);
        }
    }

    /// The disk never put `data` at `offset`: mark the bytes there that are
    /// now wrong ([`missed_by`](Self::missed_by)). The disk may hold some of
    /// them right by chance.
    pub(crate) fn mark_missed(&mut self, offset: u64, data: &[u8]) {
        for bytes in self.missed_by(offset, data) {
            self.mark_damaged_bytes(bytes);
        }
        self.compare(offset, data.iter().copied().map(Some));
    }

    /// The disk puts `data` at `landed_at`, and the store meant it for
    /// another place: the bytes that it takes there are damaged.
    pub(crate) fn write_astray(&mut self, landed_at: u64, data: &[u8]) {
        let bytes = landed_at..landed_at + data.len() as u64;
        // What the store wrote on a byte that is wrong already is not known.
        let meant: Vec<Option<u8>> = bytes
            .clone()
            .map(|at| {
                let index = as_index(at);
                let known = !self.damaged.wrong_in(&(at..at + 1));
                let held = self.visible.get(index..index + 1).filter(|_| known)?;
                held.first().copied()
            })
            .collect();
        self.write(landed_at, data);
        self.mark_damaged_bytes(bytes);
        self.compare(landed_at, meant);
    }

    /// The store wrote `meant` from `offset` on, as far as that is known: a
    /// byte that holds another value is surely wrong, and one that holds this
    /// value is not.
    ///
    /// A byte that reads wrong only for some boots and now counts as wrong for
    /// good changes what the durable sector holds, as rot does
    /// ([`corrupt_bytes`](Self::corrupt_bytes)): the sector is stamped again,
    /// or the next crash takes the change for a lost synced write.
    fn compare(&mut self, offset: u64, meant: impl IntoIterator<Item = Option<u8>>) {
        let mut touched = BTreeSet::new();
        for (at, meant) in (offset..).zip(meant) {
            let Some(meant) = meant else { continue };
            let (sector, byte) = (at / SECTOR_SIZE as u64, at..at + 1);
            let held = self.visible.get(as_index(at)..as_index(at) + 1);
            let right = held == Some(&[meant]);
            let synced = !self.dirty.is_set(as_index(sector));
            if synced {
                touched.insert(sector);
            }
            let durable = synced.then_some(&mut self.durable_damaged);
            for marks in [Some(&mut self.damaged), durable].into_iter().flatten() {
                if right {
                    marks.forget_wrong(sector, &byte);
                } else {
                    marks.mark_wrong(sector, byte.clone());
                }
            }
        }
        for sector in touched {
            self.restamp(sector);
        }
    }

    /// Mark `bytes` as read wrong by the program, on a disk that holds them
    /// right: they count as damaged until a write covers them, the program
    /// reads them right ([`read_again`](Self::read_again)), or the boot ends
    /// ([`end_boot`](Self::end_boot)).
    pub(crate) fn mark_misread(&mut self, bytes: Range<u64>) {
        for (sector, within) in by_sector(bytes) {
            self.misread.mark_bytes(sector, within);
        }
    }

    /// The program read `bytes` again and got what the file holds: what it
    /// read wrong there before is over.
    pub(crate) fn read_again(&mut self, bytes: Range<u64>) {
        let size = SECTOR_SIZE as u64;
        for sector in bytes.start / size..bytes.end.div_ceil(size) {
            self.misread.written(sector, &bytes);
        }
    }

    /// What the program read wrong in `bytes` cost it its copy
    /// ([`refuse`](Self::refuse)).
    pub(crate) fn keep_misread(&mut self, bytes: Range<u64>) {
        for (sector, within) in by_sector(bytes) {
            for wrong in self.misread.spans_in(sector, &within) {
                self.refuse(sector, wrong);
            }
        }
    }

    /// The program read `bytes` wrong, on a disk that holds them right, and
    /// that cost it its copy ([`refuse`](Self::refuse)).
    pub(crate) fn mark_refused(&mut self, bytes: Range<u64>) {
        for (sector, within) in by_sector(bytes) {
            self.refuse(sector, within);
        }
    }

    /// The program read `bytes`, all inside `sector`, wrong, and no location of
    /// a record was left to it: a store that repairs nothing may refuse its
    /// copy for good. They count as damaged until the code writes them, or
    /// until a later boot reads them right
    /// ([`end_refusals`](Self::end_refusals)). A byte that the disk holds too,
    /// beside a write not synced, counts there as well: a crash that takes the
    /// write back leaves that byte as the program read it.
    fn refuse(&mut self, sector: u64, bytes: Range<u64>) {
        for at in bytes.clone() {
            if self.is_on_disk(at) {
                self.durable_damaged.mark_refused(sector, at..at + 1);
            }
        }
        self.damaged.mark_refused(sector, bytes.clone());
        self.refused_now.mark_bytes(sector, bytes);
    }

    /// Whether the disk holds the byte at `at` as the cache does, for the same
    /// declaration. What a fault serves wrong for some boots is no difference.
    fn is_on_disk(&self, at: u64) -> bool {
        let byte = at..at + 1;
        let index = as_index(at);
        let held = |bytes: &Pages, marks: &DamageMarks| {
            let flip = if marks.passing_in(&byte) {
                flip_mask(at)
            } else {
                0
            };
            bytes.get(index..index + 1).map(|held| held[0] ^ flip)
        };
        let key = |keys: &KeyMap| keys.overlapping(byte.clone()).next().map(|(_, key)| key);
        held(&self.visible, &self.damaged) == held(&self.committed, &self.durable_damaged)
            && key(&self.keys) == key(&self.durable_keys)
    }

    /// Whether a read cost the program its copy, and nothing ended that.
    pub(crate) fn has_refusals(&self) -> bool {
        self.damaged.any_refused()
    }

    /// The program read `bytes`. Where an earlier boot read them wrong and this
    /// one did not (a wrong read of a lost copy refuses it again), the store did not refuse its copy for good: it
    /// would not read a copy that it gave up. It ended before it acted on what
    /// it read, and forgot that.
    pub(crate) fn end_refusals(&mut self, bytes: &Range<u64>) {
        let mut over = Vec::new();
        for (sector, within) in by_sector(bytes.clone()) {
            for wrong in self.damaged.refused_in(sector, &within) {
                over.extend(wrong.filter(|at| !self.refused_now.overlaps(&(*at..*at + 1))));
            }
        }
        for at in over {
            self.damaged.end_refused(at);
            self.durable_damaged.end_refused(at);
        }
    }

    /// Whether the program read any byte wrong in this boot, and nothing
    /// ended that.
    pub(crate) fn has_misread(&self) -> bool {
        self.misread.any()
    }

    /// Whether the program read a byte of `sector` wrong in this boot, and
    /// nothing ended that ([`mark_misread`](Self::mark_misread)).
    pub(crate) fn is_misread(&self, sector: u64) -> bool {
        self.misread.is_marked(sector)
    }

    /// The process that read the file is gone, and what it read wrong with it:
    /// the next boot reads the right bytes. Damage on the disk stays, but the
    /// bytes that the disk serves wrong for some boots
    /// ([`corrupt_reads`](Self::corrupt_reads)) are one boot closer to right.
    pub(crate) fn end_boot(&mut self) {
        self.misread = DamageMarks::new();
        self.misread.resize(self.visible.len() as u64);
        self.refused_now = DamageMarks::new();
        self.refused_now.resize(self.visible.len() as u64);
        let mut ended = Vec::new();
        self.wrong_reads.retain(|at, wrong| {
            wrong.boots = wrong.boots.saturating_sub(1);
            if wrong.boots == 0 {
                ended.push(*at);
            }
            wrong.boots > 0
        });
        for offset in ended {
            let at = as_index(offset);
            if self.damaged.end_passing(offset) {
                self.visible[at] ^= flip_mask(offset);
            }
            if self.durable_damaged.end_passing(offset) {
                self.committed[at] ^= flip_mask(offset);
                self.restamp(offset / SECTOR_SIZE as u64);
                assert_reachable!("disk: bytes that read wrong for some boots read right again");
            }
        }
    }

    /// Whether any byte of `bytes` is damaged: marked itself
    /// ([`mark_damaged_bytes`](Self::mark_damaged_bytes)), in a sector
    /// marked whole, the one that a latent fault makes read wrong, or read
    /// wrong in this boot. The rest of a sector with a latent fault reads
    /// right, and a store never writes again what it reads right.
    #[must_use]
    pub fn damage_overlaps(&self, bytes: Range<u64>) -> bool {
        self.damaged.overlaps(&bytes) || self.misread.overlaps(&bytes)
    }

    /// Whether a read of `bytes` surely shows damage, with no new fault: a
    /// sector of them does not read, or one of them is not what the store
    /// wrote (a fault flipped it, or a write that the disk lost or put
    /// elsewhere left another value) and nothing wrote it since.
    /// [`damage_overlaps`](Self::damage_overlaps) also counts bytes that can
    /// be right (the rest of a sector marked whole, what a misdirected read
    /// asked for, and what a lost write left right by chance), and those that a
    /// crash left.
    #[must_use]
    pub fn reads_wrong(&self, bytes: &Range<u64>) -> bool {
        if bytes.is_empty() {
            return false;
        }
        let size = SECTOR_SIZE as u64;
        let flips = &mut (self.faults).within(as_index(bytes.start)..as_index(bytes.end));
        self.unreadable_in(bytes.start / size..bytes.end.div_ceil(size))
            || self.damaged.wrong_in(bytes)
            || flips.next().is_some()
    }

    /// The damaged durable bytes that a shrink cut off and no sync made
    /// durable: a crash can bring the old length back, and these with it.
    pub(crate) fn damage_past_end(&self) -> Vec<Range<u64>> {
        self.durable_damaged.past(self.size())
    }

    /// The sectors a random fault left holding the wrong bytes (a crash's
    /// lost, torn or latent sectors, a phantom or misdirected write, planted
    /// corruption), until they are rewritten or truncated away, and the ones a
    /// misdirected read asked for in this boot.
    #[must_use]
    pub fn damaged_sectors(&self) -> Vec<u64> {
        let mut sectors = self.damaged.sectors();
        sectors.extend(self.misread.sectors());
        sectors.sort_unstable();
        sectors.dedup();
        sectors
    }

    /// The sectors that hold a latent sector error.
    pub(crate) fn unreadable_sectors(&self) -> Vec<u64> {
        self.unreadable.iter_ones().collect()
    }

    /// Whether `sector` does not read on the device, below a write that no
    /// sync covered: a crash that keeps the old sector brings that back.
    pub(crate) fn is_unreadable_below(&self, sector: u64) -> bool {
        self.durable_unreadable.is_set(as_index(sector))
    }

    /// Whether any sector holds a write not synced.
    #[must_use]
    pub fn has_dirty(&self) -> bool {
        self.dirty.any_in(0..self.dirty.len() as u64)
    }

    /// Whether any sector is [damaged](Self::damaged_sectors).
    #[must_use]
    pub fn has_damage(&self) -> bool {
        self.damaged.any() || self.misread.any()
    }

    /// Whether a sector currently carries a latent read fault.
    #[must_use]
    pub fn is_corrupt(&self, sector: u64) -> bool {
        self.faults.any_on(sector)
    }

    /// Make reads and/or writes touching `sectors` fail with an I/O error
    /// until cleared.
    #[instrument(level = "trace", skip(self))]
    pub fn fail_with_eio(&mut self, sectors: Range<u64>, target: EioTarget) {
        for sector in sectors {
            let index = as_index(sector);
            if matches!(target, EioTarget::Read | EioTarget::ReadWrite) {
                self.eio_read.set(index);
            }
            if matches!(target, EioTarget::Write | EioTarget::ReadWrite) {
                self.eio_write.set(index);
            }
        }
    }

    /// Clear targeted EIO injections.
    #[instrument(level = "trace", skip(self))]
    pub fn clear_eio(&mut self, target: EioTarget) {
        if matches!(target, EioTarget::Read | EioTarget::ReadWrite) {
            self.eio_read.clear_all();
        }
        if matches!(target, EioTarget::Write | EioTarget::ReadWrite) {
            self.eio_write.clear_all();
        }
    }

    /// Mutate a *committed* sector out of band, bypassing the crash model.
    ///
    /// A simulator bug on purpose: the next crash must fail loudly unless the
    /// barrier-violation family is armed. Exists so the oracle itself can be
    /// tested.
    #[instrument(level = "trace", skip(self))]
    pub fn corrupt_committed_out_of_band(&mut self, sector: u64) {
        let range = self.committed_bounds(sector);
        if !range.is_empty() {
            self.committed[range.start] ^= 0xFF;
        }
    }

    /// Durably mutate exactly `bytes`, re-stamping the durability oracle so
    /// the next crash does not take it for a lost synced write.
    ///
    /// Each byte is flipped by a nonzero XOR mask that depends on its offset
    /// alone, so the damage is a pure function of the range and draws no
    /// randomness. A byte that a fault flipped before, and that nothing wrote
    /// since, stays as it is: only a write repairs it. The durable image
    /// changes, and so does the visible one wherever a sector holds no
    /// unsynced write (where it does, that write still lands over the damage
    /// at the next sync; the synced part of a sector that only grew holds no
    /// such write). The damage mark follows
    /// the bytes: a sector with an unsynced write reads whole, so only its
    /// durable image is marked. A sync of that write heals it, and a crash
    /// that loses the write brings the mark back with the bytes. The range
    /// must lie within the durable image; returns `false`, changing nothing,
    /// if not.
    #[instrument(level = "trace", skip(self))]
    pub fn corrupt_bytes(&mut self, bytes: Range<u64>) -> bool {
        if bytes.end > self.committed.len() as u64 {
            return false;
        }
        for offset in bytes.clone() {
            let mask = flip_mask(offset);
            let at = as_index(offset);
            let byte = offset..offset + 1;
            if !self.durable_damaged.wrong_in(&byte) {
                self.committed[at] ^= mask;
            }
            let sector = offset / SECTOR_SIZE as u64;
            if at < self.visible.len()
                && !self.unsynced_part(sector).contains(&offset)
                && !self.damaged.wrong_in(&byte)
            {
                self.visible[at] ^= mask;
            }
        }
        if bytes.is_empty() {
            return true;
        }
        let sectors = bytes.start / SECTOR_SIZE as u64..(bytes.end - 1) / SECTOR_SIZE as u64 + 1;
        for sector in sectors {
            let start = sector * SECTOR_SIZE as u64;
            let within = bytes.start.max(start)..bytes.end.min(start + SECTOR_SIZE as u64);
            let read_end = self
                .unsynced_part(sector)
                .start
                .min(self.visible.len() as u64);
            let read = within.start..within.end.min(read_end);
            self.damaged.mark_wrong(sector, read);
            self.durable_damaged.mark_wrong(sector, within);
            self.restamp(sector);
        }
        true
    }

    /// Serve `bytes` wrong until `boots` boots of the process that owns the
    /// file end, and then right again. Until then each read of them gives the
    /// same wrong bytes, as after [`corrupt_bytes`](Self::corrupt_bytes), and
    /// they count as damaged.
    ///
    /// A write replaces them, as it does rot, and rot that strikes them makes
    /// them last. A byte that a fault flipped before, and that nothing wrote
    /// since, stays as that fault left it. Draws nothing. The range must lie
    /// within the durable image; returns `false`, changing nothing, if not, and
    /// for no boots.
    ///
    /// The image holds the wrong bytes meanwhile, so every path that copies
    /// bytes and their marks (a sync, a crash, a dropped cache) moves this
    /// fault as it moves rot. A write beside them in their sector leaves them
    /// as they are.
    #[instrument(level = "trace", skip(self))]
    pub fn corrupt_reads(&mut self, bytes: Range<u64>, boots: u32) -> bool {
        if bytes.end > self.committed.len() as u64 || boots == 0 {
            return false;
        }
        for offset in bytes {
            let at = as_index(offset);
            let byte = offset..offset + 1;
            if self.durable_damaged.wrong_in(&byte) {
                if self.durable_damaged.passing_in(&byte)
                    && let Some(wrong) = self.wrong_reads.get_mut(&offset)
                {
                    wrong.boots = wrong.boots.max(boots);
                }
                continue;
            }
            let sector = offset / SECTOR_SIZE as u64;
            self.committed[at] ^= flip_mask(offset);
            self.durable_damaged.mark_passing(offset);
            if at < self.visible.len()
                && !self.unsynced_part(sector).contains(&offset)
                && !self.damaged.wrong_in(&byte)
            {
                self.visible[at] ^= flip_mask(offset);
                self.damaged.mark_passing(offset);
            }
            self.wrong_reads
                .insert(offset, WrongRead { boots, seen: false });
            self.restamp(sector);
        }
        true
    }

    /// The program read `bytes`: it saw the ones that the disk serves wrong for
    /// some boots.
    pub(crate) fn saw_wrong_reads(&mut self, bytes: &Range<u64>) {
        for (_, wrong) in self.wrong_reads.range_mut(bytes.clone()) {
            wrong.seen = true;
        }
    }

    /// What the program read wrong in `bytes`, on a disk that will serve it
    /// right again, cost it its copy ([`refuse`](Self::refuse)).
    pub(crate) fn keep_wrong_reads(&mut self, bytes: Range<u64>) {
        let seen: Vec<u64> = self
            .wrong_reads
            .range(bytes)
            .filter(|(at, wrong)| wrong.seen && self.damaged.passing_in(&(**at..**at + 1)))
            .map(|(at, _)| *at)
            .collect();
        for at in seen {
            self.refuse(at / SECTOR_SIZE as u64, at..at + 1);
        }
    }

    /// Whether a byte of `sector` reads wrong only for some boots, in the cache
    /// or on the disk.
    pub(crate) fn is_wrong_for_boots(&self, sector: u64) -> bool {
        let start = sector * SECTOR_SIZE as u64;
        let bytes = start..start + SECTOR_SIZE as u64;
        self.damaged.passing_in(&bytes) || self.durable_damaged.passing_in(&bytes)
    }

    /// Whether the disk serves a byte wrong only for some boots.
    pub(crate) fn has_wrong_reads(&self) -> bool {
        !self.wrong_reads.is_empty()
    }

    /// What the disk holds: the [`durable_bytes`](Self::durable_bytes), with
    /// those that it serves wrong only for some boots as they are.
    pub(crate) fn held_bytes(&self) -> Vec<u8> {
        let mut bytes = self.committed.to_vec();
        for offset in self.wrong_reads.keys() {
            if self.durable_damaged.passing_in(&(*offset..offset + 1)) {
                bytes[as_index(*offset)] ^= flip_mask(*offset);
            }
        }
        bytes
    }

    /// Stamp the durable bytes of `sector` again after a fault changed them in
    /// place, so the next crash does not take that for a lost synced write.
    fn restamp(&mut self, sector: u64) {
        if self.lied.is_set(as_index(sector)) {
            // The stamp of a lying sync guards the visible bytes, which the
            // fault left alone.
            return;
        }
        if let Some((_, stamped_len)) = self.oracle.get(&sector).copied() {
            let range = self.committed_bounds(sector);
            let stamped = range.start..(range.start + stamped_len).min(range.end);
            let crc = self.held_crc(true, stamped.clone());
            self.oracle.insert(sector, (crc, stamped.len()));
        }
    }

    /// The bytes of `sector` that read as an unsynced write and not as the
    /// device: none of a clean sector, all of a written one, and of one that
    /// only a growth made dirty those past its synced prefix.
    fn unsynced_part(&self, sector: u64) -> Range<u64> {
        let start = sector * SECTOR_SIZE as u64;
        let end = start + SECTOR_SIZE as u64;
        if self.dirty.is_set(as_index(sector)) {
            start + self.protected_prefix(sector) as u64..end
        } else {
            end..end
        }
    }

    /// The sectors written since the last sync that reached them.
    pub(crate) fn dirty_sectors(&self) -> Vec<u64> {
        self.dirty.iter_ones().collect()
    }

    /// Whether no crash takes back what a read of `bytes` shows now. Past the
    /// end of a file, a crash can undo a truncation that no sync made durable.
    pub(crate) fn is_durable(&self, bytes: &Range<u64>) -> bool {
        let sector = SECTOR_SIZE as u64;
        let dirty = (self.dirty).any_in(bytes.start / sector..bytes.end.div_ceil(sector));
        !dirty && (bytes.end <= self.size() || self.durable_size() <= self.size())
    }

    /// The sectors a failed writeback stranded
    /// ([`fail_writeback`](Self::fail_writeback)): their new bytes live
    /// only in the cache, and a [`drop_cache`](Self::drop_cache) or a crash
    /// gives back their durable ones.
    pub(crate) fn stranded_sectors(&self) -> Vec<u64> {
        self.stranded.iter_ones().collect()
    }

    /// Whether a sync flushes `sector`: dirty and not stranded.
    fn is_flushable(&self, sector: u64) -> bool {
        let index = as_index(sector);
        self.dirty.is_set(index) && !self.stranded.is_set(index)
    }

    /// The sectors a sync would flush now: dirty and not stranded.
    pub(crate) fn flushable_sectors(&self) -> Vec<u64> {
        self.dirty.iter_ones_without(&self.stranded).collect()
    }

    /// Bytes at the start of `sector` that the last sync reported durable and
    /// no write has touched since: the prefix a crash must leave alone.
    ///
    /// Zero for a sector a sync lied about, since that claim is exactly the one
    /// the barrier-violation family is armed to break.
    fn protected_prefix(&self, sector: u64) -> usize {
        if self.lied.is_set(as_index(sector)) {
            return 0;
        }
        self.oracle.get(&sector).map_or(0, |(_, len)| *len)
    }

    /// Narrow the durability stamp of the sector a shrink truncated into.
    ///
    /// Truncating does not un-sync the bytes before the new end, so the stamp
    /// keeps watching them instead of being dropped: dropping it would leave a
    /// synced prefix unguarded as soon as the file grows back over it.
    fn narrow_tail_stamp(&mut self, new_len: u64) {
        let sector = new_len / SECTOR_SIZE as u64;
        let start = as_index(sector.saturating_mul(SECTOR_SIZE as u64));
        let surviving = as_index(new_len).saturating_sub(start);
        let Some((_, stamped_len)) = self.oracle.get(&sector).copied() else {
            return;
        };
        if surviving >= stamped_len {
            // The stamped prefix survived whole; the bytes past it were never
            // claimed durable in the first place.
            return;
        }
        let crc = self.held_crc(false, start..start + surviving);
        self.oracle.insert(sector, (crc, surviving));
    }

    /// Byte range of one sector inside both images: a file's last sector is
    /// partial, and the two images differ in length until a crash resolves the
    /// difference. Empty when the sector lies outside one of them.
    fn shared_bounds(&self, sector: u64) -> Range<usize> {
        clamp_sector(sector, self.visible.len().min(self.committed.len()))
    }

    /// Byte range of one sector inside the durable image alone.
    fn committed_bounds(&self, sector: u64) -> Range<usize> {
        clamp_sector(sector, self.committed.len())
    }

    /// Byte range of one sector inside the visible image alone.
    fn visible_bounds(&self, sector: u64) -> Range<usize> {
        clamp_sector(sector, self.visible.len())
    }

    /// Resize the visible image. The bytes it gains read as zeros, as POSIX
    /// requires for `ftruncate` growth and for the hole before a write past
    /// the end. Only a new image (`fill`) starts with the fill pattern: that
    /// is a device region nobody wrote. A crash can still lose the zeros of
    /// an unsynced growth to the fill pattern, like any unsynced sector.
    fn resize_visible(&mut self, new_len: u64, fill: bool) {
        let old_len = self.visible.len();
        let new_len = as_index(new_len);
        self.visible.resize(new_len);
        self.keys.truncate(new_len as u64);
        self.resize_bitsets();
        if new_len <= old_len {
            return;
        }
        if let Some(cut) = self.cut.take()
            && cut < self.committed.len()
        {
            self.resize_durable(cut);
            self.durable_cut = Some(cut as u64);
        }
        if fill {
            fill_extension(&mut self.visible, old_len, self.fill);
        }
        // Newly addressable bytes are not durable until the next sync, so they
        // resolve through the crash model like any other write. That dirties
        // the whole sector holding the old end of file, while the durability
        // stamp on its synced prefix stays: a grow endangers only the bytes it
        // added. Like a write, it dirties a stranded sector again.
        for sector in super::faults::sector_range(old_len as u64, new_len - old_len) {
            self.dirty.set(as_index(sector));
            self.stranded.clear(as_index(sector));
        }
    }

    /// Size the marks of the visible image by its length. The durable marks
    /// keep the durable length ([`resize_durable`](Self::resize_durable)): a
    /// crash may undo a truncation, and brings the marks of its bytes back.
    fn resize_bitsets(&mut self) {
        let len = self.visible.len().div_ceil(SECTOR_SIZE);
        self.dirty.resize(len);
        self.lied.resize(len);
        self.stranded.resize(len);
        self.faults.resize(self.visible.len());
        self.unreadable.resize(len);
        self.eio_read.resize(len);
        self.eio_write.resize(len);
        self.damaged.resize(self.visible.len() as u64);
        self.misread.resize(self.visible.len() as u64);
        self.refused_now.resize(self.visible.len() as u64);
        self.allocated.resize(len);
    }

    /// The bytes of `sector` inside a file of `size` bytes.
    fn sector_bytes(sector: u64, size: u64) -> u64 {
        let start = sector.saturating_mul(SECTOR_SIZE as u64);
        size.min(start.saturating_add(SECTOR_SIZE as u64))
            .saturating_sub(start)
    }

    /// The disk space the file uses: the bytes of its allocated sectors
    /// that are inside its length. A hole uses nothing.
    #[must_use]
    pub fn allocated_bytes(&self) -> u64 {
        let size = self.size();
        let mut bytes = self.allocated.count_ones() * SECTOR_SIZE as u64;
        if let Some(last) = self.sectors().checked_sub(1)
            && self.allocated.is_set(as_index(last))
        {
            bytes -= SECTOR_SIZE as u64 - Self::sector_bytes(last, size);
        }
        bytes
    }

    /// The disk space a write of `len` bytes at `offset` needs: the bytes
    /// of its holes and of its growth past the end.
    #[must_use]
    pub fn space_needed_for_write(&self, offset: u64, len: usize) -> u64 {
        let end = offset.saturating_add(len as u64);
        self.space_needed(super::faults::sector_range(offset, len), end)
    }

    /// The disk space that [`allocate`](Self::allocate) of `len` needs.
    #[must_use]
    pub fn space_needed_to_allocate(&self, len: u64) -> u64 {
        self.space_needed(0..len.div_ceil(SECTOR_SIZE as u64), len)
    }

    /// The growth of [`allocated_bytes`](Self::allocated_bytes) when the
    /// file reaches `end` bytes and `sectors` become allocated. Only those
    /// sectors and the old last sector (whose bytes inside the length grow)
    /// can change.
    fn space_needed(&self, sectors: Range<u64>, end: u64) -> u64 {
        let old_size = self.size();
        let new_size = old_size.max(end);
        let mut affected: Vec<u64> = sectors.clone().collect();
        if let Some(last) = self.sectors().checked_sub(1)
            && !sectors.contains(&last)
        {
            affected.push(last);
        }
        affected
            .into_iter()
            .map(|sector| {
                let was = self.allocated.is_set(as_index(sector));
                let will = was || sectors.contains(&sector);
                let after = if will {
                    Self::sector_bytes(sector, new_size)
                } else {
                    0
                };
                let before = if was {
                    Self::sector_bytes(sector, old_size)
                } else {
                    0
                };
                after.saturating_sub(before)
            })
            .sum()
    }

    /// Reserve disk space for `[0, len)`, growing the file to `len` first
    /// when it is shorter (`fallocate`). A later write inside the range
    /// needs no space.
    pub fn allocate(&mut self, len: u64) {
        if len > self.size() {
            self.set_len(len);
        }
        for sector in 0..len.div_ceil(SECTOR_SIZE as u64) {
            self.allocated.set(as_index(sector));
            self.durable_allocated.set(as_index(sector));
        }
    }

    /// Resolve an unsynced length change at a crash: the new length
    /// survives, survives in part, or the file reverts to its last durable
    /// length. A shrink that cut damage off an immune sector (its weight is
    /// zero) survives: the old length would bring that damage back.
    fn resolve_length(
        &mut self,
        config: &StorageConfiguration,
        weight: &dyn Fn(u64) -> f64,
        report: &mut FileCrashReport,
    ) {
        if self.visible.len() != self.committed.len() {
            let mut survives = sim_random::<f64>() < config.length_survives_crash_probability;
            let cut_off = self.damage_past_end();
            survives |=
                (cut_off.iter()).any(|bytes| weight(bytes.start / SECTOR_SIZE as u64) <= 0.0);
            if survives {
                assert_reachable!("disk crash: an unsynced length change survived");
                // Everything the file gained reads the fill pattern, the rest
                // of a partial tail sector included: the durable image must not
                // invent zeros where the visible one holds garbage.
                self.resize_durable(self.visible.len());
            } else if let Some(partial) = self.partial_growth_length() {
                // Writeback reached part of an unsynced growth: the file
                // comes back at a sector boundary between the two lengths.
                assert_reachable!("disk crash: an unsynced growth survived in part");
                self.resize_durable(partial);
                self.note_torn_past(partial);
                self.visible.truncate(partial);
                self.keys.truncate(partial as u64);
                self.resize_bitsets();
                report.length_reverted = true;
            } else {
                assert_reachable!("disk crash: an unsynced length change reverted");
                let durable = self.committed.len();
                self.note_torn_past(durable);
                self.visible.truncate(durable);
                self.keys.truncate(durable as u64);
                self.resize_bitsets();
                report.length_reverted = true;
            }
        }
    }

    /// Whether `sector` holds something durable that a torn write over it
    /// can lose: durable bytes that are not all zeros, a durable key, or a
    /// durable fault mark. A sector past the durable end holds nothing.
    pub(crate) fn holds_durable(&self, sector: u64) -> bool {
        let bytes = self.committed_bounds(sector);
        if bytes.is_empty() {
            return false;
        }
        let index = as_index(sector);
        let keyed = (bytes.start as u64)..(bytes.end as u64);
        self.committed[bytes].iter().any(|byte| *byte != 0)
            || self.durable_keys.overlapping(keyed).next().is_some()
            || self.durable_damaged.is_marked(sector)
            || self.durable_unreadable.is_set(index)
            || self.durable_faults.any_on(sector)
    }

    /// The CRC of `bytes` as the disk holds them.
    fn held_crc(&self, durable: bool, bytes: Range<usize>) -> u32 {
        let (image, marks) = if durable {
            (&self.committed, &self.durable_damaged)
        } else {
            (&self.visible, &self.damaged)
        };
        let mut wrong = (self.wrong_reads)
            .range(bytes.start as u64..bytes.end as u64)
            .map(|(at, _)| *at)
            .filter(|at| marks.passing_in(&(*at..*at + 1)))
            .peekable();
        if wrong.peek().is_none() {
            return crc32c::crc32c(&image[bytes]);
        }
        let mut held = image[bytes.clone()].to_vec();
        for at in wrong {
            held[as_index(at) - bytes.start] ^= flip_mask(at);
        }
        crc32c::crc32c(&held)
    }

    /// The byte at `at` of the durable and of the visible image, as the disk
    /// holds it where it serves it wrong only for some boots.
    fn held_at(&self, at: usize) -> (u8, u8) {
        let offset = at as u64;
        let held = |byte: u8, marks: &DamageMarks| {
            if marks.passing_in(&(offset..offset + 1)) {
                byte ^ flip_mask(offset)
            } else {
                byte
            }
        };
        if self.wrong_reads.is_empty() {
            return (self.committed[at], self.visible[at]);
        }
        (
            held(self.committed[at], &self.durable_damaged),
            held(self.visible[at], &self.damaged),
        )
    }

    /// The bytes of `sector` that differ between the unsynced write on it and
    /// the durable image: the ones that a rollback takes from the store. A
    /// durable zero with no key counts as grown space that held nothing, so
    /// losing the write there damages nothing. A real zero in a file with no
    /// keys looks the same, and only the mark of its whole sector covers it.
    pub(crate) fn rolled_back_in(&self, sector: u64) -> Vec<Range<u64>> {
        let shared = self.shared_bounds(sector);
        let keyed: Vec<Range<u64>> = self
            .durable_keys
            .overlapping(shared.start as u64..shared.end as u64)
            .map(|(bytes, _)| bytes)
            .collect();
        let mut runs: Vec<Range<u64>> = Vec::new();
        for at in shared {
            let (old, new) = self.held_at(at);
            let at = at as u64;
            if old == new || (old == 0 && !keyed.iter().any(|bytes| bytes.contains(&at))) {
                continue;
            }
            match runs.last_mut() {
                Some(run) if run.end == at => run.end += 1,
                _ => runs.push(at..at + 1),
            }
        }
        runs
    }

    /// Whether only a mark on the whole of `sector` tells what a rollback of
    /// it takes from the store. That is so with no key there: a lost zero then
    /// looks like space that held nothing. It is so too when the writeback of
    /// the write `failed` and the write changed such a zero: a later sync
    /// reports success, so the store may count on that write.
    ///
    /// In the other sectors [`rolled_back_in`](Self::rolled_back_in) names each
    /// byte that the store lost. The records beside them read as before, and a
    /// store never writes again what it reads right, so a mark on them would
    /// stay for ever.
    pub(crate) fn loses_the_whole(&self, sector: u64, failed: bool) -> bool {
        let shared = self.shared_bounds(sector);
        let bytes = shared.start as u64..shared.end as u64;
        if self.durable_damaged.passing_in(&bytes)
            && shared.clone().all(|at| {
                let (old, new) = self.held_at(at);
                old == new
            })
        {
            // The write only covered bytes that the disk serves wrong for some
            // boots: it holds the same ones without it.
            return false;
        }
        let mut keys = self.durable_keys.overlapping(bytes).peekable();
        if keys.peek().is_none() {
            return true;
        }
        if !failed {
            return false;
        }
        let keyed: Vec<Range<u64>> = keys.map(|(bytes, _)| bytes).collect();
        shared.into_iter().any(|at| {
            let (old, new) = self.held_at(at);
            old == 0 && new != 0 && !keyed.iter().any(|bytes| bytes.contains(&(at as u64)))
        })
    }

    /// Whether the unsynced write on `sector` left it as it was: the whole
    /// sector is durable, holds the same bytes in both images, and carries
    /// the same latent fault, unreadable and damage marks in both. A write
    /// that rewrote the right bytes over a rotted sector (a repair) differs
    /// by its marks: a rollback brings the rot back.
    fn write_left_alone(&self, sector: u64) -> bool {
        let shared = self.shared_bounds(sector);
        let index = as_index(sector);
        let same = |durable: &SectorBitSet, visible: &SectorBitSet| {
            durable.is_set(index) == visible.is_set(index)
        };
        !shared.is_empty()
            && shared == self.visible_bounds(sector)
            && self.committed[shared.clone()] == self.visible[shared]
            && (self.durable_faults.on(sector)).eq(self.faults.on(sector))
            && same(&self.durable_unreadable, &self.unreadable)
            && self.durable_damaged.same_on(&self.damaged, sector)
    }

    /// After a crash: where `sector` kept the bytes of a torn write (their
    /// key is one that `torn` names), the disk holds neither that write nor
    /// what it replaced. Give the bytes the keys of what they held `before`,
    /// damaged, so that what was durable there counts as lost.
    pub(crate) fn lose_replaced(
        &mut self,
        sector: u64,
        before: &KeyMap,
        torn: impl Fn(Key) -> bool,
    ) {
        let bounds = self.committed_bounds(sector);
        let replaced: Vec<(Range<u64>, Key)> = self
            .durable_keys
            .overlapping(bounds.start as u64..bounds.end as u64)
            .filter(|(_, key)| torn(*key))
            .flat_map(|(bytes, _)| before.overlapping(bytes))
            .filter(|(_, key)| !torn(*key))
            .collect();
        for (bytes, key) in replaced {
            self.keys.assign(bytes.clone(), key);
            self.durable_keys.assign(bytes.clone(), key);
            self.mark_damaged_bytes(bytes);
        }
    }

    /// Commit one dirty sector honestly: the visible bytes become durable.
    fn commit_sector(&mut self, sector: u64) {
        let range = self.shared_bounds(sector);
        self.committed.take(&self.visible, range.clone());
        self.commit_keys(sector);
        let index = as_index(sector);
        self.commit_marks(sector, &range);
        self.dirty.clear(index);
        self.lied.clear(index);
    }

    /// The keys of the sector's visible bytes become the keys of its
    /// durable bytes, as far as the durable image reaches.
    fn commit_keys(&mut self, sector: u64) {
        let range = clamp_sector(sector, self.visible.len());
        let durable = range.start as u64..range.end.min(self.committed.len()) as u64;
        if !durable.is_empty() {
            self.durable_keys.copy_from(&self.keys, durable);
        }
    }

    /// A crash cuts the file to `len` bytes: it takes what reads saw past them.
    fn note_torn_past(&mut self, len: usize) {
        for sector in
            super::faults::sector_range(len as u64, self.visible.len().saturating_sub(len))
        {
            self.note_torn(sector, self.written_in(sector));
        }
    }

    /// A crash tore `sector`, which held `writes`.
    fn note_torn(&mut self, sector: u64, writes: Vec<TornWrite>) {
        if writes.is_empty() {
            self.torn_writes.remove(&sector);
        } else {
            self.torn_writes.insert(sector, writes);
        }
    }

    /// The records that reads see in `sector`, each with what its bytes hold.
    fn written_in(&self, sector: u64) -> Vec<TornWrite> {
        let range = clamp_sector(sector, self.visible.len());
        let bytes = range.start as u64..range.end as u64;
        (self.keys.overlapping(bytes.clone()))
            .map(|(run, key)| {
                let bytes = run.start.max(bytes.start)..run.end.min(bytes.end);
                let held = self.visible[as_index(bytes.start)..as_index(bytes.end)].to_vec();
                let is_wrong = |at: &u64| self.damaged.overlaps(&(*at..at + 1));
                let wrong = if self.damaged.overlaps(&bytes) {
                    let first = bytes.clone().find(is_wrong).unwrap_or(bytes.end);
                    let last = bytes.clone().rfind(is_wrong).map_or(first, |at| at + 1);
                    first..last
                } else {
                    bytes.end..bytes.end
                };
                TornWrite {
                    bytes,
                    key,
                    held,
                    wrong,
                }
            })
            .collect()
    }

    /// The parts of the torn `write` before the first and after the last byte
    /// that a read does not give as the write held it.
    fn intact_ends(&self, write: &TornWrite) -> [Range<u64>; 2] {
        let TornWrite {
            bytes, held, wrong, ..
        } = write;
        let start = as_index(bytes.start);
        let unreadable = (self.unreadable).is_set(as_index(bytes.start / SECTOR_SIZE as u64));
        let is_wrong = |at: &usize| {
            unreadable
                || wrong.contains(&(bytes.start + *at as u64))
                || self.visible.get(start + at..start + at + 1) != held.get(*at..at + 1)
                || (self.faults.within(start + at..start + at + 1))
                    .next()
                    .is_some()
        };
        let all = 0..held.len();
        let first = all.clone().find(is_wrong).unwrap_or(all.end) as u64;
        let last = all.clone().rfind(is_wrong).map_or(all.end, |at| at + 1) as u64;
        [
            bytes.start..bytes.start + first,
            bytes.start + last..bytes.end,
        ]
    }

    /// The sector's visible bytes are its durable ones again: so are their
    /// keys. A part past the durable end reads the fill, with no key.
    fn revert_keys(&mut self, sector: u64) {
        let range = clamp_sector(sector, self.visible.len());
        let range = range.start as u64..range.end as u64;
        self.keys.copy_from(&self.durable_keys, range);
    }

    /// The bytes `copied` of the sector became durable: its latent-fault and
    /// damage marks, and whether it has disk space, become its
    /// durable ones. A durable byte outside `copied` (a shrink not yet durable, a synced prefix that lost only its tail)
    /// is what it was, so it keeps the marks of its wrong bytes. A mark on
    /// the whole sector names no byte: it ends here, as with any write.
    fn commit_marks(&mut self, sector: u64, copied: &Range<usize>) {
        let index = as_index(sector);
        copy_bit(&self.unreadable, &mut self.durable_unreadable, index);
        let durable = self.committed_bounds(sector);
        let kept = [
            durable.start..copied.start.clamp(durable.start, durable.end),
            copied.end.clamp(durable.start, durable.end)..durable.end,
        ];
        self.durable_faults
            .copy_around(&self.faults, sector, self.committed.len(), &kept);
        let kept = kept.map(|bytes| bytes.start as u64..bytes.end as u64);
        self.durable_damaged
            .copy_around(&self.damaged, sector, &kept);
        // The visible image can be longer.
        self.durable_damaged.resize(self.committed.len() as u64);
        copy_bit(&self.allocated, &mut self.durable_allocated, index);
    }

    /// What a crash that drew `outcome` for `sector` does there: it keeps the
    /// write new instead of old in two cases.
    fn keep_or_roll_back(
        &self,
        sector: u64,
        outcome: CrashOutcome,
        weight: &dyn Fn(u64) -> f64,
    ) -> CrashOutcome {
        if outcome != CrashOutcome::KeptOld {
            return outcome;
        }
        // The unsynced write put the bytes the sector already held, with the
        // same marks: kept old and kept new read the same, so the crash keeps
        // the write, with its keys. Rolled back, the sector would read as the
        // write meant and still carry the keys of the last sync, and the
        // fault engine would count it torn until the store wrote those bytes
        // again, which a store never does for bytes it reads as right (the
        // zeros of a block's padding).
        if self.write_left_alone(sector) || self.must_heal(sector, weight) {
            CrashOutcome::KeptNew
        } else {
            outcome
        }
    }

    /// A crash took the unsynced write on `sector` back: its marks return to
    /// the ones of the disk. Returns the bytes that the store lost there, and
    /// reports the sector when only a mark on the whole of it tells the loss.
    fn take_back(
        &mut self,
        sector: u64,
        durable: bool,
        weight: &dyn Fn(u64) -> f64,
        report: &mut FileCrashReport,
    ) -> Vec<Range<u64>> {
        // Before the marks go back: they say how each image reads.
        let taken = self.rolled_back_in(sector);
        if durable && self.loses_the_whole(sector, self.stranded.is_set(as_index(sector))) {
            report.rolled_back_whole.push(sector);
        }
        self.roll_back_marks(sector, weight);
        taken
    }

    /// A sector that kept its old bytes across a crash: its marks return to
    /// the durable ones, unless its weight is zero now, and then the heal
    /// that the write brought becomes durable instead. That is right for a
    /// latent fault, whose bytes are good below it; wrong durable bytes
    /// never come back on an immune sector ([`must_heal`](Self::must_heal)).
    fn roll_back_marks(&mut self, sector: u64, weight: &dyn Fn(u64) -> f64) {
        if weight(sector) > 0.0 {
            self.restore_marks(sector);
        } else {
            let all = self.committed_bounds(sector);
            self.commit_marks(sector, &all);
        }
    }

    /// An immune `sector` (its weight is zero) never gets a latent fault back:
    /// the ones of the device that a write healed, or that a shrink cut off,
    /// end here. The bytes below them are right.
    fn heal_immune(&mut self, sector: u64, weight: &dyn Fn(u64) -> f64) {
        if !self.durable_faults.any_on(sector) || weight(sector) > 0.0 {
            return;
        }
        let gone: Vec<usize> = self
            .durable_faults
            .on(sector)
            .map(|(at, _)| at)
            .filter(|at| !self.faults.0.contains_key(at))
            .collect();
        for at in gone {
            self.durable_faults.0.remove(&at);
            self.durable_damaged.end_latent_at(at as u64);
        }
    }

    /// Whether a crash must land the unsynced write on `sector`: the sector
    /// is immune (its weight is zero), and its durable bytes are wrong. A
    /// crash that kept them would bring back damage that the write healed.
    /// Old or new are both legal, so it lands new, bytes and marks together.
    fn must_heal(&self, sector: u64, weight: &dyn Fn(u64) -> f64) -> bool {
        let index = as_index(sector);
        let latent = self.durable_faults.any_on(sector) || self.durable_unreadable.is_set(index);
        let wrong = self.durable_damaged.has_spans(sector)
            || (!latent && self.durable_damaged.is_marked(sector));
        wrong && weight(sector) <= 0.0
    }

    /// Mark a sector whole on both the visible and the durable image.
    fn mark_durably(&mut self, sector: u64) {
        self.damaged.mark_whole(sector);
        self.durable_damaged.mark_whole(sector);
    }

    /// Mark the bytes of `range`, in `sector`, on both images: a crash left
    /// other bytes there, so no flip of the old ones counts.
    fn mark_bytes_durably(&mut self, sector: u64, range: &Range<usize>) {
        let bytes = range.start as u64..range.end as u64;
        for marks in [&mut self.damaged, &mut self.durable_damaged] {
            marks.forget_wrong(sector, &bytes);
            marks.mark_bytes(sector, bytes.clone());
        }
    }

    /// Materialize one sector's crash resolution into the committed image,
    /// returning the outcome actually applied.
    ///
    /// That differs from `outcome` only for a [`CrashOutcome::Shorn`] that
    /// tears nothing, and is reported as what it left. On a sector with fewer
    /// than two shared bytes it is [`CrashOutcome::KeptOld`]. When the cut
    /// leaves all the bytes that the write changed on one side, the sector
    /// holds the old or the new version whole: damage that a write repaired is
    /// back, or gone, and no other byte is damaged. A write that changed no
    /// byte has no such side, and stays a tear that damages nothing.
    fn apply_outcome(&mut self, sector: u64, outcome: CrashOutcome, cut: ShornCut) -> CrashOutcome {
        let index = as_index(sector);
        match outcome {
            CrashOutcome::KeptOld => {
                self.dirty.clear(index);
                self.lied.clear(index);
            }
            CrashOutcome::KeptNew => self.commit_sector(sector),
            CrashOutcome::LatentFault => {
                self.commit_sector(sector);
                self.plant_latent(sector);
            }
            CrashOutcome::Lost => {
                // Only the part of the sector past its protected prefix is
                // lost: bytes a sync reported durable cannot be un-written by
                // losing the unsynced tail that grew over them, since no write
                // ever touched them. `FoundationDB` clips the same way, its
                // `AsyncFileNonDurable::truncate` starting the modified range
                // at `min(old_size, new_size)`.
                let range = self.committed_bounds(sector);
                let start = (range.start + self.protected_prefix(sector)).min(range.end);
                if start < range.end {
                    let bytes = self.fill.sector(sector);
                    self.committed[start..range.end]
                        .copy_from_slice(&bytes[start - range.start..range.end - range.start]);
                }
                self.commit_keys(sector);
                self.commit_marks(sector, &(start..range.end));
                self.mark_bytes_durably(sector, &(start..range.end));
                self.dirty.clear(index);
                self.lied.clear(index);
            }
            CrashOutcome::Shorn => {
                let range = self.shared_bounds(sector);
                if range.len() <= 1 {
                    // Nothing to tear: a plain rollback.
                    return self.apply_outcome(sector, CrashOutcome::KeptOld, cut);
                }
                let split = cut.split(range.len());
                let kept = if cut.prefix_new {
                    range.start..range.start + split
                } else {
                    range.start + split..range.end
                };
                // The write changed the bytes from the first that differs to
                // the last: no version of those is whole. The others hold
                // what they held.
                let differs = |at: &usize| {
                    let (old, new) = self.held_at(*at);
                    old != new
                };
                let torn = range
                    .clone()
                    .find(differs)
                    .zip(range.clone().rfind(differs));
                if let Some((first, last)) = torn {
                    // The cut fell beside the bytes that the write changed:
                    // the sector holds one of the two versions whole.
                    if kept.contains(&first) && kept.contains(&last) {
                        return self.apply_outcome(sector, CrashOutcome::KeptNew, cut);
                    }
                    if kept.end <= first || kept.start > last {
                        return self.apply_outcome(sector, CrashOutcome::KeptOld, cut);
                    }
                }
                self.committed.take(&self.visible, kept.clone());
                self.commit_keys(sector);
                self.commit_marks(sector, &kept);
                if let Some((first, last)) = torn {
                    // Each byte is one of the two versions, with the flip
                    // that it had there: only the record is torn.
                    let bytes = first as u64..last as u64 + 1;
                    self.damaged.mark_bytes(sector, bytes.clone());
                    self.durable_damaged.mark_bytes(sector, bytes);
                }
                self.dirty.clear(index);
                self.lied.clear(index);
            }
        }
        outcome
    }

    /// Whether the durable bytes of `sector` are the ones of `stamp`. `None`
    /// when a truncation cut a part of them off.
    fn keeps_stamp(&self, sector: u64, (crc, stamped_len): (u32, usize)) -> Option<bool> {
        // The sector can be longer than its stamp: a later grow made more
        // of it addressable. Only the stamped prefix was ever claimed
        // durable, so only the stamped prefix is held to the claim.
        let range = self.committed_bounds(sector);
        let stamped = range.start..range.start + stamped_len;
        (stamped.end <= range.end).then(|| self.held_crc(true, stamped) == crc)
    }

    /// Verify that every sector a sync reported durable still holds what the
    /// caller was told, and report the ones a lying sync lost.
    ///
    /// A sector still stranded is not judged: a kill kept it in the cache,
    /// so nothing of it is lost yet, and the crash that resolves it judges
    /// it (a crash clears the mark before its sweep).
    fn oracle_sweep(&mut self, path: &str, lied: &[u64], armed: bool) -> Vec<u64> {
        let mut lost = Vec::new();
        let stamps: Vec<(u64, (u32, usize))> = self
            .oracle
            .iter()
            .filter(|(sector, _)| !self.stranded.is_set(as_index(**sector)))
            .map(|(s, stamp)| (*s, *stamp))
            .collect();
        for (sector, stamp) in stamps {
            let Some(kept) = self.keeps_stamp(sector, stamp) else {
                // The sector shrank away with a surviving truncation; the
                // length resolution accounted for it, and comparing a
                // different number of bytes would be meaningless.
                self.oracle.remove(&sector);
                continue;
            };
            if kept {
                continue;
            }
            assert!(
                armed && lied.contains(&sector),
                "moonpool sim bug: sector {sector} of '{path}' was reported durable by a sync \
                 but changed across a crash without the barrier-violation family armed"
            );
            lost.push(sector);
        }
        for sector in &lost {
            assert_reachable!("disk crash: lost a synced write (barrier violation)");
            self.oracle.remove(sector);
        }
        lost
    }
}

/// Pick a contiguous run of dirty sectors to roll back together — correlated
/// erase-block damage (Zheng, FAST'13).
fn correlated_window(dirty: &[u64], config: &StorageConfiguration) -> Option<Range<u64>> {
    if dirty.is_empty()
        || config.correlated_rollback_probability <= 0.0
        || sim_random::<f64>() >= config.correlated_rollback_probability
    {
        return None;
    }
    let anchor = dirty[sim_random_range(0..dirty.len())];
    let run = sim_random_range(1..config.correlated_rollback_max_run.max(1) + 1);
    Some(anchor..anchor.saturating_add(run))
}

/// A `u64` offset or index as a slice index.
///
/// Saturating rather than panicking: on a 64-bit target it is the identity,
/// and on a narrower one a value this large cannot address anything in the
/// image, so every use is behind a bounds check that rejects it.
pub(super) fn as_index(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

/// Fill the bytes an image just gained with the file's fill pattern, so a
/// never-written region reads the same whether it is reached through the
/// visible image or through the durable one.
fn fill_extension(image: &mut Pages, old_len: usize, fill: FillPattern) {
    if !fill.garbage {
        // The bytes gained are zeros already.
        return;
    }
    let new_len = image.len();
    for sector in (old_len / SECTOR_SIZE)..new_len.div_ceil(SECTOR_SIZE) {
        let start = (sector * SECTOR_SIZE).max(old_len);
        let end = ((sector + 1) * SECTOR_SIZE).min(new_len);
        if start >= end {
            continue;
        }
        let bytes = fill.sector(sector as u64);
        let offset_in_sector = start - sector * SECTOR_SIZE;
        image[start..end]
            .copy_from_slice(&bytes[offset_in_sector..offset_in_sector + (end - start)]);
    }
}

/// Byte range of `sector` clamped to an image of `limit` bytes; empty when the
/// sector lies past the end.
fn clamp_sector(sector: u64, limit: usize) -> Range<usize> {
    let start = as_index(sector.saturating_mul(SECTOR_SIZE as u64));
    if start >= limit {
        return 0..0;
    }
    start..(start + SECTOR_SIZE).min(limit)
}

/// Pick the resolution shape for one dirty sector.
///
/// Damaging shapes are weighted by the sector's fault weight (the
/// owner's [`FaultFocus`](super::FaultFocus) and the fault engine):
/// their bands scale with it, still within one roll, and a sector of weight
/// zero falls back to a plain rollback. Sectors a sync lied about always roll back
/// — the whole point of the lie is that the write was never durable. A
/// `protected` sector is one carrying a durability stamp over a prefix of its
/// bytes, which restricts the shapes it may take.
///
/// The cut of a shorn write is drawn with the roll whenever the shorn
/// family is on, whatever the outcome, so a weight (a focus, the storage
/// exemption, the fault engine) never changes how many draws a crash
/// makes.
fn choose_outcome(
    config: &StorageConfiguration,
    sector: u64,
    lied: bool,
    in_window: bool,
    protected: bool,
    weight: &dyn Fn(u64) -> f64,
) -> (CrashOutcome, ShornCut) {
    if in_window || lied {
        return (CrashOutcome::KeptOld, ShornCut::default());
    }
    let roll = sim_random::<f64>();
    let cut = if config.shorn_write_probability > 0.0 {
        ShornCut {
            fraction: sim_random::<f64>(),
            prefix_new: sim_random::<bool>(),
        }
    } else {
        ShornCut::default()
    };
    (pick_outcome(config, sector, roll, protected, weight), cut)
}

/// Where a shorn write tears and which side keeps the new bytes, drawn
/// before the outcome is known.
#[derive(Debug, Clone, Copy, Default)]
struct ShornCut {
    /// Where in the torn range the tear falls, in `0..1`.
    fraction: f64,
    /// The bytes before the tear are the new ones.
    prefix_new: bool,
}

impl ShornCut {
    /// The tear's offset in a range of `len` bytes (`len >= 2`): in `1..len`.
    fn split(self, len: usize) -> usize {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "a fraction in 0..1 of a byte count, floored and clamped"
        )]
        let at = (self.fraction * (len - 1) as f64) as usize;
        1 + at.min(len - 2)
    }
}

/// The crash outcome `roll` picks for one sector.
fn pick_outcome(
    config: &StorageConfiguration,
    sector: u64,
    roll: f64,
    protected: bool,
    weight: &dyn Fn(u64) -> f64,
) -> CrashOutcome {
    let damaging_total = config.crash_lost_probability
        + config.crash_latent_fault_probability
        + config.shorn_write_probability;
    // The damaging bands scale with the weight, capped so they never claim
    // more than the whole roll.
    let scale = if damaging_total > 0.0 {
        weight(sector).min(1.0 / damaging_total)
    } else {
        0.0
    };
    let lost_at = config.crash_lost_probability * scale;
    let latent_at = lost_at + config.crash_latent_fault_probability * scale;
    let shorn_at = latent_at + config.shorn_write_probability * scale;
    if roll < lost_at {
        return CrashOutcome::Lost;
    }
    if roll < latent_at {
        // A latent fault damages the *whole* sector on every read (see
        // `FileImage::read`), which would reach bytes a sync reported durable.
        // Losing the sector is the nearest shape a real disk offers: its fill
        // stops at the protected prefix.
        if protected {
            return CrashOutcome::Lost;
        }
        return CrashOutcome::LatentFault;
    }
    if roll < shorn_at {
        return CrashOutcome::Shorn;
    }
    let remaining = (1.0 - shorn_at).max(f64::EPSILON);
    if (roll - shorn_at) / remaining < 0.5 {
        CrashOutcome::KeptOld
    } else {
        CrashOutcome::KeptNew
    }
}

fn note_outcome_reachable(outcome: CrashOutcome, garbage_fill: bool) {
    match outcome {
        CrashOutcome::KeptOld => {
            assert_reachable!("disk crash: sector rolled back to its durable contents");
        }
        CrashOutcome::KeptNew => {
            assert_reachable!("disk crash: sector kept its unsynced contents");
        }
        CrashOutcome::Lost => {
            if garbage_fill {
                assert_reachable!("disk crash: sector lost to garbage fill");
            } else {
                assert_reachable!("disk crash: sector lost to zeros");
            }
        }
        CrashOutcome::LatentFault => {
            assert_reachable!("disk crash: sector left with a latent read fault");
        }
        CrashOutcome::Shorn => {
            assert_reachable!("disk crash: sector shorn sub-sector");
        }
    }
}

/// The bit a latent fault flips in `sector`, whose pristine bytes are
/// `pristine`: a byte offset inside the sector and a bit in that byte.
///
/// A pure function of the sector index and its content when the fault is
/// planted, which then keeps it ([`LatentFaults`]): every read that covers the
/// byte sees the same flip. `None` for an empty sector.
fn latent_flip(sector: u64, pristine: &[u8]) -> Option<(usize, u8)> {
    if pristine.is_empty() {
        return None;
    }
    let seed = u64::from(crc32c::crc32c(pristine)) ^ sector.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let byte = rng.random_range(0..pristine.len());
    let bit = rng.random_range(0..8u8);
    Some((byte, bit))
}

/// The part of `bytes` in each sector that they touch.
fn by_sector(bytes: Range<u64>) -> impl Iterator<Item = (u64, Range<u64>)> {
    let size = SECTOR_SIZE as u64;
    super::faults::sector_range(bytes.start, as_index(bytes.end - bytes.start)).map(move |sector| {
        let start = sector * size;
        (sector, bytes.start.max(start)..bytes.end.min(start + size))
    })
}

/// Copy bit `index` of `from` into `to`.
fn copy_bit(from: &SectorBitSet, to: &mut SectorBitSet, index: usize) {
    if from.is_set(index) {
        to.set(index);
    } else {
        to.clear(index);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{FileImage, SECTOR_SIZE, SectorBitSet, as_index};
    use crate::sim::rng::{reset_sim_rng, set_sim_seed, sim_random_bool, sim_random_range};
    use crate::storage::keys::key_of;
    use crate::storage::{CrashOutcome, EioTarget, StorageConfiguration};

    /// The word-wise operations agree with a bit-by-bit reference.
    #[test]
    fn bitset_word_operations_match_the_bit_by_bit_reference() {
        let mut set = SectorBitSet::new(200);
        let mut other = SectorBitSet::new(200);
        for sector in [0, 5, 63, 64, 127, 128, 190, 199] {
            set.set(sector);
        }
        other.set(5);
        other.set(128);
        let ones: Vec<u64> = set.iter_ones().collect();
        assert_eq!(ones, [0, 5, 63, 64, 127, 128, 190, 199]);
        let without: Vec<u64> = set.iter_ones_without(&other).collect();
        assert_eq!(without, [0, 63, 64, 127, 190, 199]);
        for start in 0..205u64 {
            for end in start..205u64 {
                let reference = (start..end).any(|s| set.is_set(super::as_index(s)));
                assert_eq!(set.any_in(start..end), reference, "{start}..{end}");
            }
        }
        set.resize(100);
        assert_eq!(set.iter_ones().collect::<Vec<_>>(), [0, 5, 63, 64]);
        set.resize(200);
        assert!(!set.any_in(100..200), "a shrink clears the bits it drops");
        assert_eq!(set.count_ones(), 4);
    }

    fn seeded(seed: u64) {
        reset_sim_rng();
        set_sim_seed(seed);
    }

    /// An image with zero fill, so assertions can talk about content.
    fn image(size: u64) -> FileImage {
        FileImage::new(size, 0, false)
    }

    /// A power loss that keeps every unsynced write the device got.
    fn clean_crash() -> StorageConfiguration {
        StorageConfiguration {
            clean_crash_probability: 1.0,
            ..StorageConfiguration::fast_local()
        }
    }

    /// A sync with nothing issued while it runs.
    fn sync_now(image: &mut FileImage, config: &StorageConfiguration) -> Vec<u64> {
        let point = image.sync_point(None);
        image.sync(&point, config, &always_eligible)
    }

    fn always_eligible(_sector: u64) -> f64 {
        1.0
    }

    /// A shorn outcome on a sector with a single shared byte has nothing to
    /// tear: it must resolve as a rollback and be *reported* as one, not
    /// recorded as `Shorn` while leaving the sector untouched (issue #258).
    #[test]
    fn a_one_byte_sector_is_never_reported_shorn() {
        use crate::storage::CrashOutcome;
        let config = StorageConfiguration {
            clean_crash_probability: 0.0,
            crash_lost_probability: 0.0,
            crash_latent_fault_probability: 0.0,
            shorn_write_probability: 1.0,
            ..StorageConfiguration::fast_local()
        };
        for seed in 0..16_u64 {
            seeded(seed);
            let mut image = image(0);
            image.write(0, b"a");
            sync_now(&mut image, &config);
            image.write(0, b"b");

            let report = image.crash("f", &config, false, &always_eligible);
            assert_eq!(report.resolutions.len(), 1, "seed {seed}");
            assert_eq!(
                report.resolutions[0].outcome,
                CrashOutcome::KeptOld,
                "seed {seed}: nothing to tear, so the report says rollback"
            );
            let mut buf = [0u8; 1];
            image.read(0, &mut buf).expect("read failed");
            assert_eq!(&buf, b"a", "seed {seed}: the sector rolled back");
        }
    }

    /// An unsynced write of the bytes a sector already holds (the zeros of
    /// a block's padding) cannot be told from the old bytes after a crash:
    /// the crash keeps it, with the keys the write gave the sector, and is
    /// reported so. A write of other bytes still rolls back on some seeds.
    #[test]
    fn a_write_of_the_same_bytes_is_kept_with_its_keys() {
        use crate::storage::CrashOutcome;
        let config = StorageConfiguration {
            clean_crash_probability: 0.0,
            crash_lost_probability: 0.0,
            crash_latent_fault_probability: 0.0,
            shorn_write_probability: 0.0,
            ..StorageConfiguration::fast_local()
        };
        let size = SECTOR_SIZE as u64;
        let mut rolled_back = 0;
        for seed in 0..16_u64 {
            for (bytes, same) in [(0u8, true), (9u8, false)] {
                seeded(seed);
                let mut image = image(size);
                image.write(0, &[0; SECTOR_SIZE]);
                sync_now(&mut image, &config);
                image.write(0, &[bytes; SECTOR_SIZE]);
                image.rekey(0..size, &[(0..size, 7)]);

                let report = image.crash("f", &config, false, &always_eligible);
                let kept = report.resolutions[0].outcome == CrashOutcome::KeptNew;
                let keyed = image.durable_keys().runs().any(|(_, key)| key == 7);
                assert_eq!(kept, keyed, "seed {seed}: the keys follow the bytes");
                if same {
                    assert!(kept, "seed {seed}: the same bytes are kept with their keys");
                } else if !kept {
                    rolled_back += 1;
                }
            }
        }
        assert!(rolled_back > 0, "other bytes roll back on some seed");
    }

    /// A failed writeback of the bytes that a sector already holds loses
    /// nothing, whether the cache keeps the new bytes or drops them: the
    /// write counts as landed, with its keys, also after a crash. The sector
    /// beside it, with other bytes, is lost. (`sim-shards`, seed
    /// 9736233045690928026: a store repaired one of the two locations of a
    /// record, wrote the other one as it was, and the record counted damaged
    /// for good.)
    #[test]
    fn a_failed_writeback_of_the_same_bytes_loses_nothing() {
        let config = StorageConfiguration::fast_local();
        let size = SECTOR_SIZE as u64;
        for (seed, revert) in [(1, false), (2, true), (3, false), (4, true)] {
            seeded(seed);
            let mut image = image(2 * size);
            image.write(0, &[1; 2 * SECTOR_SIZE]);
            sync_now(&mut image, &config);
            image.write(0, &[1; SECTOR_SIZE]);
            image.write(size, &[2; SECTOR_SIZE]);
            let (own, other) = (key_of(7, 0), key_of(8, 0));
            image.rekey(0..2 * size, &[(0..size, own), (size..2 * size, other)]);

            assert_eq!(image.fail_writeback(revert, &always_eligible), vec![1]);
            let keyed = |image: &FileImage| image.durable_keys().runs().collect::<Vec<_>>();
            assert_eq!(keyed(&image), vec![(0..size, own)], "revert {revert}");
            image.crash("f", &config, false, &always_eligible);
            assert_eq!(keyed(&image), vec![(0..size, own)], "revert {revert}");
            assert!(!image.damage_overlaps(0..size), "revert {revert}");
        }
    }

    /// One declaration over both sectors: the one with the same bytes does
    /// not land alone, or it would take the key of the record that the
    /// write replaced, and the loss would leave no trace of it.
    #[test]
    fn a_failed_writeback_lands_no_half_of_a_record() {
        let config = StorageConfiguration::fast_local();
        let size = SECTOR_SIZE as u64;
        for revert in [false, true] {
            seeded(1);
            let mut image = image(2 * size);
            let keys = |number| {
                [
                    (0..size, key_of(number, 0)),
                    (size..2 * size, key_of(number, 1)),
                ]
            };
            image.write(0, &[1; 2 * SECTOR_SIZE]);
            image.rekey(0..2 * size, &keys(7));
            sync_now(&mut image, &config);
            image.write(0, &[1; SECTOR_SIZE]);
            image.write(size, &[2; SECTOR_SIZE]);
            image.rekey(0..2 * size, &keys(8));

            assert_eq!(image.fail_writeback(revert, &always_eligible), vec![0, 1]);
            let durable: Vec<_> = image.durable_keys().runs().collect();
            assert_eq!(durable, keys(7), "revert {revert}");
        }
        // The same when the two halves fail one after the other.
        seeded(1);
        let mut image = image(2 * size);
        let old = [(0..2 * size, key_of(7, 0))];
        image.write(0, &[1; 2 * SECTOR_SIZE]);
        image.rekey(0..2 * size, &old);
        sync_now(&mut image, &config);
        for (sector, byte) in [(1, 2), (0, 1)] {
            let bytes = sector * size..(sector + 1) * size;
            image.write(bytes.start, &[byte; SECTOR_SIZE]);
            image.rekey(bytes.clone(), &[(bytes, key_of(8, 0))]);
            assert_eq!(image.fail_writeback(false, &always_eligible), vec![sector]);
        }
        assert_eq!(image.durable_keys().runs().collect::<Vec<_>>(), old);
    }

    /// A zero-filled append that the writeback failed: once a sync made its
    /// length durable, the device reads what the write put, so it keeps the
    /// write's keys when the cache is dropped and in a clean crash.
    #[test]
    fn a_stranded_append_of_the_fill_keeps_its_keys() {
        for drops in [true, false] {
            seeded(1);
            let size = SECTOR_SIZE as u64;
            let mut image = image(size);
            image.write(size, &[0; SECTOR_SIZE]);
            image.rekey(size..2 * size, &[(size..2 * size, key_of(7, 0))]);
            assert_eq!(image.fail_writeback(false, &always_eligible), vec![1]);
            sync_now(&mut image, &StorageConfiguration::fast_local());
            if drops {
                assert_eq!(image.drop_cache(&|_| 1.0), super::DroppedCache::default());
            } else {
                assert!(
                    image
                        .crash("f", &clean_crash(), false, &always_eligible)
                        .clean
                );
            }
            let durable: Vec<_> = image.durable_keys().runs().collect();
            assert_eq!(
                durable,
                vec![(size..2 * size, key_of(7, 0))],
                "drops {drops}"
            );
            assert_eq!(image.keys().runs().collect::<Vec<_>>(), durable);
        }
    }

    /// A write that never landed leaves wrong bytes only where the sector
    /// held other ones, or a fault.
    #[test]
    fn a_missed_write_of_the_same_bytes_leaves_nothing_wrong() {
        seeded(1);
        let size = SECTOR_SIZE as u64;
        let mut image = image(3 * size);
        image.write(0, &[1; 3 * SECTOR_SIZE]);
        image.mark_damaged_bytes(2 * size..2 * size + 1);
        let mut data = [1; 3 * SECTOR_SIZE];
        data[SECTOR_SIZE] = 2;
        assert_eq!(
            image.missed_by(0, &data),
            vec![size..2 * size, 2 * size..3 * size]
        );
        assert_eq!(
            image.missed_by(3 * size, &[1]),
            vec![3 * size..3 * size + 1]
        );
    }

    /// A rewrite of the right bytes over a rotted sector (a repair) that a
    /// crash rolls back brings the rot back: the marks differ, so the write
    /// did not leave the sector as it was.
    #[test]
    fn an_unsynced_repair_of_a_rotted_sector_can_roll_back() {
        let config = StorageConfiguration {
            clean_crash_probability: 0.0,
            crash_lost_probability: 0.0,
            crash_latent_fault_probability: 0.0,
            shorn_write_probability: 0.0,
            ..StorageConfiguration::fast_local()
        };
        let mut rot_back = 0;
        for seed in 0..16_u64 {
            seeded(seed);
            let mut image = image(SECTOR_SIZE as u64);
            image.write(0, &[5; SECTOR_SIZE]);
            sync_now(&mut image, &config);
            image.corrupt(0..1);
            image.mark_damaged(0..1);
            image.write(0, &[5; SECTOR_SIZE]);
            assert!(!image.has_damage(), "seed {seed}: the repair healed it");
            image.crash("f", &config, false, &always_eligible);
            assert_eq!(image.is_corrupt(0), image.has_damage(), "seed {seed}");
            if image.has_damage() {
                rot_back += 1;
            }
        }
        assert!(rot_back > 0, "the rot comes back on some seed");
    }

    /// fsyncgate: a failed writeback leaves the new bytes in the cache and
    /// a retried sync flushes nothing. Dropping the cache makes reads return
    /// what the device holds; a sector written again stays.
    #[test]
    fn a_dropped_cache_reads_stranded_sectors_from_the_device() {
        seeded(3);
        let config = StorageConfiguration::fast_local();
        let size = SECTOR_SIZE as u64;
        let mut image = image(3 * size);
        image.write(0, &[1; SECTOR_SIZE]);
        sync_now(&mut image, &config);
        image.write(0, &[2; SECTOR_SIZE]);
        image.write(size, &[3; SECTOR_SIZE]);
        assert_eq!(image.fail_writeback(false, &always_eligible), vec![0, 1]);
        sync_now(&mut image, &config);
        image.write(size, &[4; SECTOR_SIZE]);

        assert_eq!(
            image.drop_cache(&|_| 1.0).sectors,
            vec![0],
            "a sector written again stays"
        );
        let mut buf = [0u8; SECTOR_SIZE];
        image.read(0, &mut buf).expect("read");
        assert_eq!(buf, [1; SECTOR_SIZE], "the durable bytes come back");
        image.read(size, &mut buf).expect("read");
        assert_eq!(buf, [4; SECTOR_SIZE], "a dirty sector keeps its write");
        assert!(
            image.drop_cache(&|_| 1.0).sectors.is_empty(),
            "nothing is stranded now"
        );
    }

    #[test]
    fn writes_are_visible_before_they_are_durable() {
        seeded(1);
        let mut image = image(0);
        image.write(0, b"hello");

        let mut buf = vec![0u8; 5];
        image.read(0, &mut buf).expect("read failed");
        assert_eq!(&buf, b"hello");
        assert_eq!(image.size(), 5);
        assert_eq!(image.durable_size(), 0, "the length is not durable yet");
    }

    #[test]
    fn a_sync_makes_the_visible_image_durable() {
        seeded(2);
        let config = StorageConfiguration::fast_local();
        let mut image = image(0);
        image.write(0, b"durable");
        assert!(
            sync_now(&mut image, &config).is_empty(),
            "a sync with no barrier violation armed lies about no sector"
        );
        assert_eq!(image.durable_size(), 7);

        // Nothing dirty, so a crash cannot change anything.
        let report = image.crash("f", &config, false, &always_eligible);
        assert!(
            report.resolutions.is_empty(),
            "a crash with nothing dirty resolves no sector"
        );
        let mut buf = vec![0u8; 7];
        image.read(0, &mut buf).expect("read failed");
        assert_eq!(&buf, b"durable");
    }

    #[test]
    fn an_unsynced_write_never_damages_the_synced_bytes_around_it() {
        let config = StorageConfiguration::fast_local();
        for seed in 0..64_u64 {
            seeded(seed);
            let mut image = image(0);
            image.write(0, b"SYNCED|");
            sync_now(&mut image, &config);
            image.write(7, b"UNSYNCED");

            image.crash("f", &config, false, &always_eligible);

            let mut buf = vec![0u8; 7];
            image.read(0, &mut buf).expect("read failed");
            assert_eq!(
                &buf, b"SYNCED|",
                "seed {seed}: the durable prefix survived the sector's rollback"
            );
        }
    }

    #[test]
    fn corruption_is_deterministic_and_confined_to_its_sector() {
        seeded(3);
        let mut image = image(2 * SECTOR_SIZE as u64);
        let payload = vec![0xAA; 2 * SECTOR_SIZE];
        image.write(0, &payload);

        image.corrupt(0..1);
        let mut first = vec![0u8; 2 * SECTOR_SIZE];
        image.read(0, &mut first).expect("read failed");
        let mut second = vec![0u8; 2 * SECTOR_SIZE];
        image.read(0, &mut second).expect("read failed");

        assert_eq!(first, second, "a retry observes the same damage");
        assert_ne!(first[..SECTOR_SIZE], payload[..SECTOR_SIZE]);
        assert_eq!(
            first[SECTOR_SIZE..],
            payload[SECTOR_SIZE..],
            "damage stays in the sector it was planted in"
        );

        let flipped: u32 = first[..SECTOR_SIZE]
            .iter()
            .zip(&payload[..SECTOR_SIZE])
            .map(|(a, b)| (a ^ b).count_ones())
            .sum();
        assert_eq!(flipped, 1, "one bit, as a latent sector fault");
    }

    #[test]
    fn a_latent_sector_error_stays_until_the_sector_is_written() {
        seeded(5);
        let config = StorageConfiguration::fast_local();
        let mut image = image(0);
        image.write(0, &vec![0x11; 2 * SECTOR_SIZE]);
        sync_now(&mut image, &config);
        image.make_unreadable(1);
        assert!(image.unreadable_in(1..2) && image.unreadable_in(0..2));
        assert!(!image.unreadable_in(0..1), "only the planted sector fails");
        // A crash keeps it: the medium lost the sector, not the cache.
        image.crash("f", &config, false, &always_eligible);
        assert!(image.unreadable_in(1..2), "a restart reads the same error");
        // A write remaps it, and that heal is durable once synced.
        image.write(SECTOR_SIZE as u64, &vec![0x22; SECTOR_SIZE]);
        assert!(!image.unreadable_in(1..2));
        sync_now(&mut image, &config);
        image.crash("f", &config, false, &always_eligible);
        assert!(!image.unreadable_in(1..2), "the remap survives a crash");
    }

    #[test]
    fn rewriting_a_sector_heals_its_damage() {
        seeded(4);
        let mut image = image(SECTOR_SIZE as u64);
        image.write(0, &vec![0x11; SECTOR_SIZE]);
        image.corrupt(0..1);
        assert!(image.is_corrupt(0));

        image.write(0, &vec![0x22; SECTOR_SIZE]);
        assert!(!image.is_corrupt(0), "the damaged bytes are gone");
        let mut buf = vec![0u8; SECTOR_SIZE];
        image.read(0, &mut buf).expect("read failed");
        assert_eq!(buf, vec![0x22; SECTOR_SIZE]);
    }

    #[test]
    fn targeted_eio_is_scoped_and_clearable() {
        seeded(5);
        let mut image = image(2 * SECTOR_SIZE as u64);
        image.fail_with_eio(0..1, EioTarget::Read);

        assert!(image.read_fails(0..1));
        assert!(!image.read_fails(1..2));
        assert!(
            !image.write_fails(0..1),
            "a read injection does not fail writes"
        );

        image.clear_eio(EioTarget::ReadWrite);
        assert!(!image.read_fails(0..1));
    }

    #[test]
    fn never_written_sectors_read_a_deterministic_fill() {
        seeded(6);
        let garbage = FileImage::new(SECTOR_SIZE as u64, 42, true);
        let mut first = vec![0u8; SECTOR_SIZE];
        garbage.read(0, &mut first).expect("read failed");
        let mut second = vec![0u8; SECTOR_SIZE];
        garbage.read(0, &mut second).expect("read failed");
        assert_eq!(first, second, "the fill is a pure function of the sector");
        assert!(
            first.iter().any(|byte| *byte != 0),
            "a garbage-filled file does not read as zeros"
        );

        let zeros = FileImage::new(SECTOR_SIZE as u64, 42, false);
        let mut buf = vec![0u8; SECTOR_SIZE];
        zeros.read(0, &mut buf).expect("read failed");
        assert!(buf.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn reading_past_the_end_is_an_error() {
        seeded(7);
        let image = image(64);
        let mut buf = vec![0u8; 100];
        assert!(image.read(0, &mut buf).is_err());
    }

    #[test]
    fn a_bitset_tracks_ranges_and_ignores_out_of_range_sectors() {
        let mut bits = SectorBitSet::new(100);
        assert!(!bits.any_in(0..100));
        bits.set(50);
        assert!(bits.is_set(50));
        assert!(bits.any_in(40..60));
        assert!(!bits.any_in(0..50));
        // Out of range is a no-op in both directions rather than a panic:
        // a file shrinks while injections still name its old sectors.
        bits.set(1_000);
        assert!(!bits.is_set(1_000));
        bits.clear_all();
        assert!(!bits.any_in(0..100));
        assert_eq!(bits.len(), 100);
    }

    #[test]
    fn growth_reads_zeros_on_a_garbage_filled_disk() {
        let mut image = FileImage::new(0, 42, true);
        image.set_len(1_024);
        let mut grown = [1u8; 1_024];
        image.read(0, &mut grown).expect("read failed");
        assert_eq!(grown, [0u8; 1_024], "set_len growth reads zeros");
        image.write(2_000, b"tail");
        let mut hole = [1u8; 976];
        image.read(1_024, &mut hole).expect("read failed");
        assert_eq!(
            hole, [0u8; 976],
            "the hole before a write past the end reads zeros"
        );
    }

    #[test]
    fn a_hole_uses_no_space_and_a_write_into_it_does() {
        let mut image = FileImage::new(0, 42, false);
        image.set_len(2_048);
        assert_eq!(image.allocated_bytes(), 0);
        assert_eq!(image.space_needed_for_write(600, 10), 512, "a whole block");
        assert_eq!(image.space_needed_for_write(0, 1), 512);
        image.write(0, &[1; 600]);
        assert_eq!(image.allocated_bytes(), 1_024);
        assert_eq!(image.space_needed_to_allocate(2_048), 1_024);
        image.allocate(2_048);
        assert_eq!(image.allocated_bytes(), 2_048);
        assert_eq!(image.space_needed_for_write(2_048, 100), 100);
    }

    fn never_eligible(_sector: u64) -> f64 {
        0.0
    }

    /// The durable bytes of `sector`, read straight from the durable image.
    fn durable_sector(image: &FileImage, sector: u64) -> Vec<u8> {
        let start = super::as_index(sector) * SECTOR_SIZE;
        image.durable_bytes()[start..start + SECTOR_SIZE].to_vec()
    }

    /// A full sync grows the durable image with the fill pattern: a sector
    /// that the sync did not flush honestly (stranded by a failed writeback)
    /// and that keeps its durable bytes reads the fill, not zeros (#474).
    #[test]
    fn a_full_sync_grows_the_durable_image_with_the_fill_pattern() {
        seeded(8);
        let config = StorageConfiguration::fast_local();
        let size = SECTOR_SIZE as u64;
        let mut image = FileImage::new(0, 42, true);
        image.write(0, &[1; SECTOR_SIZE]);
        sync_now(&mut image, &config);
        image.write(size, &[2; SECTOR_SIZE]);
        assert_eq!(image.fail_writeback(false, &always_eligible), vec![1]);
        sync_now(&mut image, &config);
        let fill = image.fill.sector(1).to_vec();
        assert_eq!(durable_sector(&image, 1), fill, "the grown durable tail");

        image.crash("f", &clean_crash(), false, &always_eligible);
        let mut buf = vec![0u8; SECTOR_SIZE];
        image.read(size, &mut buf).expect("read failed");
        assert_eq!(buf, fill, "a stranded sector keeps the fill, not zeros");
    }

    /// A kill that keeps the page cache keeps a stranded sector in it: the
    /// next process reads the bytes the device never got, a sync still does
    /// not flush them, and the next power loss takes them (fsyncgate).
    #[test]
    fn a_kill_that_keeps_the_cache_keeps_a_stranded_sector_readable_and_volatile() {
        seeded(9);
        let config = StorageConfiguration::fast_local();
        let size = SECTOR_SIZE as u64;
        let mut image = FileImage::new(0, 42, true);
        image.write(0, &[1; 2 * SECTOR_SIZE]);
        sync_now(&mut image, &config);
        image.write(0, &[2; SECTOR_SIZE]);
        assert_eq!(image.fail_writeback(false, &always_eligible), vec![0]);
        image.write(size, &[3; SECTOR_SIZE]);

        let report = image.keep_cache("f", false);
        assert_eq!(report.clean_kept, vec![1], "the dirty sector lands");
        assert_eq!(durable_sector(&image, 1), vec![3; SECTOR_SIZE]);
        let mut buf = vec![0u8; SECTOR_SIZE];
        image.read(0, &mut buf).expect("read failed");
        assert_eq!(buf, vec![2; SECTOR_SIZE], "the cache still holds it");
        assert_eq!(durable_sector(&image, 0), vec![1; SECTOR_SIZE]);
        assert!(!image.has_flushable(), "no sync writes it");

        image.crash("f", &clean_crash(), false, &always_eligible);
        image.read(0, &mut buf).expect("read failed");
        assert_eq!(buf, vec![1; SECTOR_SIZE], "the power loss takes it");
    }

    /// A sector that a sync lied about, and that a failed writeback then
    /// stranded, is not judged by a kill that keeps the cache: its bytes are
    /// still there. The power loss after it reports the lost synced write.
    #[test]
    fn a_kill_that_keeps_the_cache_leaves_a_lied_and_stranded_sector_to_the_crash() {
        seeded(11);
        let honest = StorageConfiguration::fast_local();
        let lying = StorageConfiguration {
            barrier_violation_probability: 1.0,
            ..StorageConfiguration::fast_local()
        };
        let mut image = FileImage::new(0, 42, true);
        image.write(0, &[1; SECTOR_SIZE]);
        sync_now(&mut image, &honest);
        image.write(0, &[2; SECTOR_SIZE]);
        sync_now(&mut image, &lying);
        assert_eq!(
            image.fail_writeback(true, &always_eligible),
            vec![0],
            "a lied sector strands"
        );

        let report = image.keep_cache("f", true);
        assert!(report.lost_synced.is_empty(), "nothing is lost yet");
        let mut buf = vec![0u8; SECTOR_SIZE];
        image.read(0, &mut buf).expect("read failed");
        assert_eq!(buf, vec![2; SECTOR_SIZE], "the cache still holds it");

        let report = image.crash("f", &clean_crash(), true, &always_eligible);
        assert_eq!(report.lost_synced, vec![0], "the crash reports the lie");
    }

    /// A synced write that the sync lied about, then a failed writeback and a
    /// dropped cache: the synced bytes are lost at once. The crash after it
    /// finds nothing that the simulator got wrong (#906).
    #[test]
    fn a_dropped_cache_loses_a_lied_and_stranded_sector() {
        seeded(12);
        let honest = StorageConfiguration::fast_local();
        let lying = StorageConfiguration {
            barrier_violation_probability: 1.0,
            ..StorageConfiguration::fast_local()
        };
        let mut image = FileImage::new(0, 42, true);
        image.write(0, &[1; SECTOR_SIZE]);
        sync_now(&mut image, &honest);
        image.write(0, &[2; SECTOR_SIZE]);
        assert_eq!(sync_now(&mut image, &lying), vec![0]);
        assert_eq!(image.fail_writeback(false, &always_eligible), vec![0]);
        let dropped = image.drop_cache(&|_| 1.0);
        assert_eq!((dropped.sectors, dropped.lost_synced), (vec![0], vec![0]));
        assert_eq!(image.visible_bytes(), [1; SECTOR_SIZE], "the old bytes");
        assert!(image.damage_overlaps(0..1), "the synced write is lost");
        let report = image.crash("f", &clean_crash(), true, &always_eligible);
        assert!(report.lost_synced.is_empty(), "the drop reported it");
    }

    /// A lied and stranded sector whose durable bytes are the ones that the
    /// sync reported: the drop loses nothing, so the next crash still has to
    /// leave them alone.
    #[test]
    fn a_dropped_cache_keeps_the_stamp_of_the_same_bytes() {
        let honest = StorageConfiguration::fast_local();
        let lying = StorageConfiguration {
            barrier_violation_probability: 1.0,
            ..StorageConfiguration::fast_local()
        };
        let losing = StorageConfiguration {
            clean_crash_probability: 0.0,
            crash_lost_probability: 1.0,
            ..StorageConfiguration::fast_local()
        };
        for seed in 0..16 {
            seeded(seed);
            let mut image = FileImage::new(0, 42, true);
            image.write(0, &[1; 100]);
            sync_now(&mut image, &honest);
            image.write(0, &[1; 100]);
            assert_eq!(sync_now(&mut image, &lying), vec![0]);
            image.set_len(300);
            image.fail_writeback(false, &always_eligible);
            let dropped = image.drop_cache(&|_| 1.0);
            assert_eq!((dropped.sectors, dropped.lost_synced), (vec![0], vec![]));
            image.crash("f", &losing, true, &always_eligible);
            assert_eq!(image.visible_bytes()[..100], [1; 100], "seed {seed}");
        }
    }

    /// The drop marks the bytes that the lie cost, and not the ones beside
    /// them, which read right.
    #[test]
    fn a_dropped_cache_marks_only_the_bytes_that_the_lie_cost() {
        seeded(13);
        let lying = StorageConfiguration {
            barrier_violation_probability: 1.0,
            ..StorageConfiguration::fast_local()
        };
        let mut image = synced_sector();
        image.rekey(0..SECTOR_SIZE as u64, &[(0..100, key_of(1, 0))]);
        image.write(0, &[2; 10]);
        sync_now(&mut image, &lying);
        image.fail_writeback(false, &always_eligible);
        assert_eq!(image.drop_cache(&|_| 1.0).lost_synced, vec![0]);
        assert!(image.damage_overlaps(0..10));
        assert!(!image.damage_overlaps(10..SECTOR_SIZE as u64));
    }

    /// Only a write ends a latent fault: new lengths write nothing, so a crash
    /// that brings the old length back brings a cut fault back (#905). On an
    /// immune sector none comes back.
    #[test]
    fn a_new_length_and_a_crash_keep_a_latent_fault() {
        let config = StorageConfiguration {
            clean_crash_probability: 0.5,
            crash_lost_probability: 0.0,
            crash_latent_fault_probability: 0.0,
            shorn_write_probability: 0.0,
            ..StorageConfiguration::fast_local()
        };
        let (mut kept, mut healed) = (0, 0);
        for seed in 0..2_000 {
            seeded(seed);
            let mut image = image(0);
            let len = sim_random_range(1..SECTOR_SIZE);
            let value = sim_random_range(1_u8..200);
            image.write(0, &vec![value; len]);
            sync_now(&mut image, &StorageConfiguration::fast_local());
            image.plant_latent(0);
            let (at, _) = image.faults.on(0).next().expect("a fault");
            let rewritten = sim_random_bool(0.3);
            if rewritten {
                image.write(0, &vec![value; len]);
            }
            image.set_len(len as u64 + 100);
            let cut = sim_random_range(1..len as u64 + 1);
            image.set_len(cut);
            let weight = f64::from(u8::from(sim_random_bool(0.5)));
            image.crash("f", &config, false, &|_| weight);

            let visible = !rewritten && (at as u64) < cut;
            let back = image.size() > at as u64;
            let marked = image.damage_overlaps(at as u64..at as u64 + 1);
            assert_eq!(image.is_corrupt(0), marked, "seed {seed}");
            if weight <= 0.0 && !visible {
                healed += u32::from(back);
                assert!(!marked, "seed {seed}: byte {at} is damaged again");
            } else if !rewritten && back {
                kept += u32::from(!visible);
                assert!(marked, "seed {seed}: byte {at} reads right");
            }
        }
        assert!(kept > 0 && healed > 0, "{kept} kept, {healed} healed");
    }

    /// A sync that lies about a sector in the grown region leaves the fill
    /// pattern under it, so a rollback reads the fill (#474).
    #[test]
    fn a_lying_sync_over_a_growth_rolls_back_to_the_fill_pattern() {
        let config = StorageConfiguration {
            barrier_violation_probability: 1.0,
            clean_crash_probability: 0.0,
            ..StorageConfiguration::fast_local()
        };
        for seed in 0..8_u64 {
            seeded(seed);
            let mut image = FileImage::new(0, 42, true);
            image.write(0, &[3; SECTOR_SIZE]);
            assert_eq!(sync_now(&mut image, &config), vec![0]);
            let fill = image.fill.sector(0).to_vec();
            assert_eq!(durable_sector(&image, 0), fill, "seed {seed}");
            image.crash("f", &config, true, &always_eligible);
            let mut buf = vec![0u8; SECTOR_SIZE];
            image.read(0, &mut buf).expect("read failed");
            assert_eq!(buf, fill, "seed {seed}: a rolled-back lie reads the fill");
        }
    }

    /// A repair over a rotted sector that a failed writeback stranded, then
    /// a dropped cache: the rotted durable bytes read again, and so does
    /// their damage mark.
    #[test]
    fn dropping_a_stranded_repair_brings_back_the_damage_mark() {
        seeded(1);
        let config = StorageConfiguration::fast_local();
        let mut image = image(0);
        image.write(0, &[1; SECTOR_SIZE]);
        sync_now(&mut image, &config);
        assert!(image.corrupt_bytes(46..47));
        image.write(0, &[1; SECTOR_SIZE]);
        assert_eq!(image.fail_writeback(false, &always_eligible), vec![0]);
        assert_eq!(image.drop_cache(&|_| 1.0).sectors, vec![0]);
        let mut buf = [0u8; SECTOR_SIZE];
        image.read(0, &mut buf).expect("read");
        assert_ne!(buf, [1; SECTOR_SIZE], "the rotted durable bytes come back");
        assert!(image.damage_overlaps(46..47), "so must their damage mark");
    }

    /// Rot under an unsynced write: the file reads the write, whole, so
    /// nothing it reads is damaged. The sync of that write lands over the
    /// rot and heals it.
    #[test]
    fn a_sync_heals_the_rot_under_its_write() {
        seeded(1);
        let config = StorageConfiguration::fast_local();
        let mut image = image(0);
        image.write(0, &[1; SECTOR_SIZE]);
        sync_now(&mut image, &config);
        image.write(0, &[2; SECTOR_SIZE]);
        assert!(image.corrupt_bytes(46..47));
        assert!(!image.has_damage(), "the file reads the write, whole");
        sync_now(&mut image, &config);
        image.crash("f", &config, false, &always_eligible);
        let mut buf = [0u8; SECTOR_SIZE];
        image.read(0, &mut buf).expect("read");
        assert_eq!(buf, [2; SECTOR_SIZE]);
        assert!(!image.has_damage(), "the synced write healed the rot");
    }

    /// What [`FileImage::reads_wrong`] says of a byte is true: over random
    /// orders of writes, syncs, lost writes, rot, latent faults and dropped
    /// caches, each byte it names reads another value than the store wrote last
    /// (or than the disk kept of it), and it names every byte that rot, a lost
    /// write or a latent fault left wrong.
    #[test]
    fn a_byte_that_reads_wrong_is_not_what_the_store_wrote() {
        const LEN: usize = 2 * SECTOR_SIZE;
        // Few, so a lost write often finds its own value there. Two bits apart,
        // so the one bit that a latent fault flips never makes another one.
        const VALUES: [u8; 3] = [0, 3, 5];
        let config = StorageConfiguration::fast_local();
        let (mut wrong, mut right_but_marked) = (0, 0);
        for seed in 0..40 {
            seeded(seed);
            let mut image = image(0);
            // What the store wrote: in the cache, and as last synced.
            let mut wrote = [0u8; LEN];
            image.write(0, &wrote);
            sync_now(&mut image, &config);
            let mut synced = wrote;
            for step in 1..=30u8 {
                let at = sim_random_range(0..LEN - 1);
                let end = sim_random_range(at + 1..LEN.min(at + 700) + 1);
                match sim_random_range(0..7) {
                    6 => {
                        // The disk loses a write, on sectors that are synced.
                        sync_now(&mut image, &config);
                        wrote[at..end].fill(VALUES[usize::from(step % 3)]);
                        image.mark_missed(at as u64, &wrote[at..end]);
                        synced = wrote;
                    }
                    0 | 1 => {
                        wrote[at..end].fill(VALUES[usize::from(step % 3)]);
                        image.write(at as u64, &wrote[at..end]);
                    }
                    2 => {
                        sync_now(&mut image, &config);
                        synced = wrote;
                    }
                    3 => assert!(image.corrupt_bytes(at as u64..end as u64)),
                    4 => {
                        let sector = (at / SECTOR_SIZE) as u64;
                        image.corrupt(sector..sector + 1);
                        image.mark_damaged(sector..sector + 1);
                    }
                    _ => {
                        // Every unsynced write is lost.
                        image.fail_writeback(false, &always_eligible);
                        image.drop_cache(&|_| 1.0);
                        wrote = synced;
                    }
                }
                let mut buf = [0u8; LEN];
                image.read(0, &mut buf).expect("read");
                for (byte, (read, wrote)) in buf.iter().zip(&wrote).enumerate() {
                    let byte = byte as u64;
                    let says = image.reads_wrong(&(byte..byte + 1));
                    assert_eq!(says, read != wrote, "seed {seed} step {step} byte {byte}");
                    wrong += u32::from(says);
                    right_but_marked += u32::from(!says && image.damage_overlaps(byte..byte + 1));
                }
            }
        }
        assert!(wrong > 0 && right_but_marked > 0, "both kinds happen");
    }

    /// The disk puts a write in a wrong place: the bytes that it took and the
    /// ones that it missed read wrong, but not one that holds the right value
    /// by chance. A write of the store ends it.
    #[test]
    fn a_misdirected_write_reads_wrong_in_both_places() {
        seeded(1);
        let config = StorageConfiguration::fast_local();
        let mut image = image(0);
        let size = SECTOR_SIZE as u64;
        image.write(0, &[1; 2 * SECTOR_SIZE]);
        sync_now(&mut image, &config);
        let mut data = [2; 100];
        data[50] = 1;
        image.write_astray(size, &data);
        image.mark_missed(0, &data);
        for synced in [false, true] {
            for place in [0, size] {
                let wrong = |at: u64| image.reads_wrong(&(place + at..place + at + 1));
                assert!(wrong(0) && wrong(49) && wrong(51) && wrong(99), "{synced}");
                assert!(!wrong(50) && !wrong(100), "right by chance, and beside");
            }
            sync_now(&mut image, &config);
        }
        image.write(0, &[1; 2 * SECTOR_SIZE]);
        assert!(!image.reads_wrong(&(0..2 * size)), "the store wrote it");
    }

    /// Rot strikes bytes that rotted before, in part or whole: none of them
    /// reads right again before a write, on the device or in the file.
    #[test]
    fn a_second_rot_never_repairs_the_first() {
        seeded(1);
        let config = StorageConfiguration::fast_local();
        for second in [40..60, 0..SECTOR_SIZE as u64, 50..51] {
            let mut image = image(0);
            image.write(0, &[1; SECTOR_SIZE]);
            sync_now(&mut image, &config);
            assert!(image.corrupt_bytes(40..60));
            assert!(image.corrupt_bytes(second.clone()));
            for at in (40..60).chain(second.clone()) {
                let byte = as_index(at);
                assert_ne!(image.visible_bytes()[byte], 1, "{second:?}, byte {at}");
                assert_ne!(image.durable_bytes()[byte], 1, "{second:?}, byte {at}");
                assert!(image.reads_wrong(&(at..at + 1)));
            }
            image.write(0, &[2; SECTOR_SIZE]);
            sync_now(&mut image, &config);
            assert_eq!(image.visible_bytes(), [2; SECTOR_SIZE]);
            assert!(!image.has_damage(), "a write repairs it");
        }
    }

    /// A file with `[1; SECTOR_SIZE]` on the disk, whose bytes 40 to 60 read
    /// wrong for two boots.
    fn wrong_for_two_boots() -> FileImage {
        seeded(1);
        let mut image = image(0);
        image.write(0, &[1; SECTOR_SIZE]);
        sync_now(&mut image, &StorageConfiguration::fast_local());
        assert!(image.corrupt_reads(40..60, 2));
        image
    }

    /// The disk holds the right bytes, and each read of them is wrong in the
    /// same way until two boots end.
    #[test]
    fn wrong_reads_end_with_their_last_boot() {
        let mut image = wrong_for_two_boots();
        let read = |image: &FileImage| {
            let mut bytes = [0; SECTOR_SIZE];
            image.read(0, &mut bytes).expect("read");
            bytes
        };
        let wrong = read(&image);
        for (at, byte) in wrong.iter().enumerate() {
            assert_eq!(*byte != 1, (40..60).contains(&at), "byte {at}");
        }
        assert_eq!(read(&image), wrong, "a second read does not help");
        assert_eq!(image.held_bytes(), [1; SECTOR_SIZE], "the disk is right");
        image.end_boot();
        assert_eq!(read(&image), wrong, "one more boot");
        assert!(image.damage_overlaps(40..60) && image.reads_wrong(&(40..60)));
        // The next boots end nothing more.
        for _ in 0..3 {
            image.end_boot();
            assert_eq!(read(&image), [1; SECTOR_SIZE]);
            assert_eq!(image.durable_bytes(), [1; SECTOR_SIZE]);
            assert!(!image.has_damage());
        }
        assert!(!image.corrupt_reads(500..513, 1), "past the durable end");
        assert!(!image.corrupt_reads(0..1, 0), "no boot");
        assert!(!image.has_damage());
        // The oracle finds no lost synced write.
        image.crash(
            "f",
            &StorageConfiguration::fast_local(),
            false,
            &always_eligible,
        );
    }

    /// A write the disk never put (a phantom write) over a synced sector whose
    /// bytes read wrong for some boots makes those bytes wrong for good: what
    /// the durable sector holds changed, so its stamp follows, and the next
    /// crash finds no lost synced write. Before the fix the crash panicked
    /// (seed 11168034603498703870 of `sim-shards`).
    #[test]
    fn a_missed_write_over_wrong_reads_keeps_the_oracle_quiet() {
        let mut image = wrong_for_two_boots();
        image.mark_missed(0, &[2; SECTOR_SIZE]);
        assert!(image.damage_overlaps(40..60), "the bytes are wrong");
        image.crash(
            "f",
            &StorageConfiguration::fast_local(),
            false,
            &always_eligible,
        );
        // The end of the boots changes nothing more: they are wrong for good.
        image.end_boot();
        image.end_boot();
        image.crash(
            "f",
            &StorageConfiguration::fast_local(),
            false,
            &always_eligible,
        );
    }

    /// A write replaces the bytes, and the end of the boots gives nothing old
    /// back. A write that no sync covers does so only in the cache: a crash
    /// that loses it brings the wrong reads back, for the boots that are left.
    #[test]
    fn a_write_ends_wrong_reads_when_it_reaches_the_disk() {
        let mut image = wrong_for_two_boots();
        image.write(0, &[2; SECTOR_SIZE]);
        assert!(!image.damage_overlaps(0..512));
        // Every unsynced write is lost.
        image.fail_writeback(false, &always_eligible);
        image.drop_cache(&|_| 1.0);
        assert!(image.reads_wrong(&(40..60)), "back with the old bytes");
        image.end_boot();
        image.write(0, &[2; SECTOR_SIZE]);
        sync_now(&mut image, &StorageConfiguration::fast_local());
        image.end_boot();
        assert_eq!(image.visible_bytes(), [2; SECTOR_SIZE]);
        assert_eq!(image.durable_bytes(), [2; SECTOR_SIZE]);
        assert!(!image.has_damage());
    }

    /// The write waits in the cache while the boots end: the bytes below it
    /// are the old ones again, and right.
    #[test]
    fn wrong_reads_end_below_an_unsynced_write() {
        let mut image = wrong_for_two_boots();
        image.write(0, &[2; SECTOR_SIZE]);
        image.end_boot();
        image.end_boot();
        assert_eq!(image.visible_bytes(), [2; SECTOR_SIZE]);
        assert_eq!(image.durable_bytes(), [1; SECTOR_SIZE]);
        assert!(!image.damage_marked(0));
    }

    /// Rot takes the bytes that it strikes over, in either order: only a write
    /// repairs them. The others read right again.
    #[test]
    fn rot_makes_wrong_reads_last() {
        for rot_first in [false, true] {
            seeded(1);
            let mut image = image(0);
            image.write(0, &[1; SECTOR_SIZE]);
            sync_now(&mut image, &StorageConfiguration::fast_local());
            if rot_first {
                assert!(image.corrupt_bytes(50..55));
            }
            assert!(image.corrupt_reads(40..60, 1));
            if !rot_first {
                assert!(image.corrupt_bytes(50..55));
            }
            image.end_boot();
            for at in 0..SECTOR_SIZE as u64 {
                let rotted = (50..55).contains(&at);
                assert_eq!(image.visible_bytes()[as_index(at)] != 1, rotted, "{at}");
                assert_eq!(image.damage_overlaps(at..at + 1), rotted, "{at}");
            }
        }
    }

    /// The disk lost a write of these bytes: they read right again later, but
    /// not as the store wrote them last, so that mark stays.
    #[test]
    fn a_lost_write_stays_lost_when_wrong_reads_end() {
        let mut image = wrong_for_two_boots();
        image.mark_damaged_bytes(45..50);
        image.end_boot();
        image.end_boot();
        assert!(!image.reads_wrong(&(0..512)));
        assert!(image.damage_overlaps(45..50));
        assert!(!image.damage_overlaps(40..45) && !image.damage_overlaps(50..60));
    }

    /// Rot meets a latent fault in one sector: the byte that the latent fault
    /// damaged reads wrong until a write, wherever the rot strikes, and also
    /// when a second latent fault strikes the sector after it.
    #[test]
    fn rot_never_repairs_a_latent_fault() {
        let read = |image: &FileImage| {
            let mut buf = [0u8; SECTOR_SIZE];
            image.read(0, &mut buf).expect("read");
            buf
        };
        // The content chooses the bit that the fault flips.
        for content in 0..4096_u16 {
            let mut wrote = [1; SECTOR_SIZE];
            wrote[..2].copy_from_slice(&content.to_le_bytes());
            let mut image = image(0);
            image.write(0, &wrote);
            sync_now(&mut image, &StorageConfiguration::fast_local());
            image.corrupt(0..1);
            let struck = (0..SECTOR_SIZE)
                .find(|at| read(&image)[*at] != wrote[*at])
                .expect("a latent fault flips a bit");
            for rot in [0..1, 511..512, struck as u64..struck as u64 + 1] {
                assert!(image.corrupt_bytes(rot));
                let now = read(&image)[struck];
                assert_ne!(now, wrote[struck], "content {content}, byte {struck}");
                image.corrupt(0..1);
                let now = read(&image)[struck];
                assert_ne!(
                    now, wrote[struck],
                    "twice, content {content}, byte {struck}"
                );
            }
        }
    }

    /// Rot under an unsynced write that never reaches the device: the
    /// rotted durable bytes read again, and so does their damage mark.
    #[test]
    fn a_lost_write_uncovers_the_rot_under_it() {
        seeded(1);
        let config = StorageConfiguration::fast_local();
        let mut image = image(0);
        image.write(0, &[1; SECTOR_SIZE]);
        sync_now(&mut image, &config);
        image.write(0, &[2; SECTOR_SIZE]);
        assert!(image.corrupt_bytes(46..47));
        assert_eq!(image.fail_writeback(false, &always_eligible), vec![0]);
        assert_eq!(image.drop_cache(&|_| 1.0).sectors, vec![0]);
        let mut buf = [0u8; SECTOR_SIZE];
        image.read(0, &mut buf).expect("read");
        assert_ne!(buf, [1; SECTOR_SIZE], "the rotted bytes come back");
        assert!(image.damage_overlaps(46..47), "so must their damage mark");
        assert!(!image.damage_overlaps(47..SECTOR_SIZE as u64));
    }

    /// A file of one synced sector of `1`.
    fn synced_sector() -> FileImage {
        seeded(1);
        let mut image = image(0);
        image.write(0, &[1; SECTOR_SIZE]);
        sync_now(&mut image, &StorageConfiguration::fast_local());
        image
    }

    /// The file reads byte `at` rotted (not `sound`), and its mark says so.
    fn assert_rotted(image: &FileImage, at: usize, sound: u8) {
        assert_ne!(image.visible_bytes()[at], sound, "the rot reads again");
        assert!(image.damage_overlaps(at as u64..at as u64 + 1), "marked");
    }

    /// A failed writeback that reverts the cache reads the rotted durable
    /// bytes, when the rot came before the write and when it came after. A
    /// later write beside the rot leaves it marked.
    #[test]
    fn a_reverted_writeback_uncovers_the_rot_under_it() {
        for rot_first in [false, true] {
            let mut image = synced_sector();
            if rot_first {
                assert!(image.corrupt_bytes(46..47));
            }
            image.write(0, &[2; SECTOR_SIZE]);
            if !rot_first {
                assert!(image.corrupt_bytes(46..47));
            }
            assert_eq!(image.fail_writeback(true, &always_eligible), vec![0]);
            assert_rotted(&image, 46, 1);
            image.write(0, &[3; 10]);
            assert_rotted(&image, 46, 1);
        }
    }

    /// An immune sector never gets a fault back from a crash: where the
    /// durable bytes are rotted, the unsynced write lands, bytes and marks.
    #[test]
    fn a_crash_heals_the_rot_under_an_immune_sector() {
        for (clean, stranded) in [(1.0, true), (0.0, true), (0.0, false)] {
            for seed in 0..16 {
                let mut image = synced_sector();
                image.write(0, &[2; SECTOR_SIZE]);
                assert!(image.corrupt_bytes(46..47));
                if stranded {
                    image.fail_writeback(false, &always_eligible);
                }
                seeded(seed);
                let config = StorageConfiguration {
                    clean_crash_probability: clean,
                    ..StorageConfiguration::fast_local()
                };
                image.crash("f", &config, false, &|_| 0.0);
                assert_eq!(image.visible_bytes(), [2; SECTOR_SIZE], "seed {seed}");
                assert!(!image.has_damage(), "seed {seed}");
            }
        }
    }

    /// Rot past an unsynced shrink: the crash that brings the length back
    /// brings the rotted byte back, marked. A shrink that lands takes the
    /// byte and its mark away.
    #[test]
    fn a_reverted_shrink_uncovers_the_rot_past_it() {
        let config = StorageConfiguration {
            clean_crash_probability: 1.0,
            length_survives_crash_probability: 0.0,
            ..StorageConfiguration::fast_local()
        };
        let mut image = synced_sector();
        image.write(0, &[1; 100]);
        assert!(image.corrupt_bytes(200..201));
        image.set_len(150);
        image.crash("f", &config, false, &always_eligible);
        assert_eq!(image.size(), SECTOR_SIZE as u64);
        assert_rotted(&image, 200, 1);

        let mut image = synced_sector();
        image.write(0, &[1; 100]);
        assert!(image.corrupt_bytes(200..201));
        image.set_len(150);
        sync_now(&mut image, &config);
        image.set_len(SECTOR_SIZE as u64);
        sync_now(&mut image, &config);
        image.crash("f", &config, false, &always_eligible);
        assert!(!image.has_damage(), "the byte is gone, and so is its mark");
    }

    /// Both images hold an odd byte exactly where they say that a fault flipped
    /// one, and a mark where a byte reads wrong: exactly there when no crash of
    /// the run `tears`. A latent fault in `torn` has no mark. Returns the
    /// number of odd bytes.
    fn rotted_bytes(
        image: &FileImage,
        torn: &super::BTreeSet<usize>,
        tears: bool,
        why: &str,
    ) -> u64 {
        let mut rotted = 0;
        for (name, bytes, marks, faults) in [
            ("file", &image.visible, &image.damaged, &image.faults),
            (
                "device",
                &image.committed,
                &image.durable_damaged,
                &image.durable_faults,
            ),
        ] {
            for (at, byte) in bytes.to_vec().into_iter().enumerate() {
                let here = at as u64..at as u64 + 1;
                let odd = byte % 2 == 1;
                let latent = faults.0.contains_key(&at) && !torn.contains(&at);
                let marked = marks.overlaps(&here);
                let right = odd == marks.wrong_in(&here)
                    && (marked || !(odd || latent))
                    && (tears || marked == (odd || latent));
                assert!(right, "{name}, byte {at}, {why}");
                rotted += u64::from(odd);
            }
        }
        rotted
    }

    /// Random runs in which rot is the only fault that makes new bytes: both
    /// images hold a rotted byte exactly where they say that a fault flipped
    /// one, and with no torn or lost sector, exactly where a mark is. Every
    /// write is even and rot flips the lowest bit, so a rotted byte is odd.
    /// Latent faults strike too: with no torn or lost sector, each has its
    /// mark, and the device loses one only by a write to its sector or by its
    /// length.
    ///
    /// Eight tests of 250 seeds each call it, so they run side by side and
    /// each one stays well inside the test time limit on a slow runner.
    fn a_mark_follows_the_rot(first: u64) {
        const SECTORS: u64 = 3;
        let size = SECTORS * SECTOR_SIZE as u64;
        let (mut rotted, mut rotted_again, mut passed) = (0, 0, 0);
        for seed in first..first + 250 {
            seeded(seed);
            let mut image = image(0);
            let mut steps = Vec::new();
            let tears = seed % 2 == 1;
            // The latent faults that nothing may have ended on the device.
            let mut planted = super::BTreeSet::new();
            // The latent faults that a crash left past the durable end: that
            // write was never durable, so it keeps no mark.
            let mut torn = super::BTreeSet::new();
            for _ in 0..sim_random_range(3_u64..16) {
                let at = sim_random_range(0..size);
                let len = sim_random_range(1..(size - at).min(700) + 1);
                let step = sim_random_range(0_u32..15);
                steps.push((step, at, len));
                let grown_to = match step {
                    0..3 => at + len,
                    8 => at,
                    _ => 0,
                };
                if grown_to > image.size() {
                    // The new bytes are zeros, also where a shrink cut a fault.
                    planted.retain(|at| (*at as u64) < image.size());
                }
                let mut immune = false;
                match step {
                    0..3 => {
                        let written = super::super::faults::sector_range(at, as_index(len));
                        planted.retain(|at| !written.contains(&((at / SECTOR_SIZE) as u64)));
                        let value = sim_random_range(1_u8..100) * 2;
                        image.write(at, &vec![value; as_index(len)]);
                    }
                    3 => {
                        sync_now(&mut image, &StorageConfiguration::fast_local());
                    }
                    4 | 5 => {
                        // Often over bytes that rotted before.
                        let end = (at + len).min(image.durable_size());
                        rotted_again +=
                            u64::from(at < end && image.durable_damaged.wrong_in(&(at..end)));
                        image.corrupt_bytes(at..end.max(at));
                    }
                    6 => {
                        let weight = f64::from(u8::from(sim_random_bool(0.7)));
                        immune = weight <= 0.0;
                        image.fail_writeback(sim_random_bool(0.5), &|_| weight);
                    }
                    7 => {
                        image.drop_cache(&|_| 1.0);
                    }
                    8 => image.set_len(at),
                    12 | 13 => {
                        // Wrong for some boots: a byte is odd until they end.
                        let end = (at + len).min(image.durable_size()).max(at);
                        passed += u64::from(end > at);
                        image.corrupt_reads(at..end, sim_random_range(1_u32..4));
                    }
                    14 => image.end_boot(),
                    9 => {
                        let sector = at / SECTOR_SIZE as u64;
                        image.plant_latent(sector);
                        planted.extend(image.durable_faults.on(sector).map(|(at, _)| at));
                    }
                    _ => {
                        let config = StorageConfiguration {
                            clean_crash_probability: 0.3,
                            crash_lost_probability: if tears { 0.2 } else { 0.0 },
                            crash_latent_fault_probability: 0.0,
                            shorn_write_probability: if tears { 0.4 } else { 0.0 },
                            ..StorageConfiguration::fast_local()
                        };
                        let weight = f64::from(u8::from(sim_random_bool(0.7)));
                        immune = weight <= 0.0;
                        let end = as_index(image.durable_size());
                        image.crash("f", &config, false, &|_| weight);
                        torn.extend(
                            (image.faults.0.range(end..).map(|(at, _)| *at))
                                .filter(|at| !image.damage_overlaps(*at as u64..*at as u64 + 1)),
                        );
                    }
                }
                torn.retain(|at| {
                    image.faults.0.contains_key(at) || image.durable_faults.0.contains_key(at)
                });
                // An immune sector heals, and a tear can lose the bytes.
                planted.retain(|at| !immune && !tears && *at < image.committed.len());
                for at in &planted {
                    let held = image.durable_faults.0.contains_key(at);
                    assert!(held, "seed {seed}, latent byte {at}: {steps:?}");
                }
                let why = format!("seed {seed}: {steps:?}");
                rotted += rotted_bytes(&image, &torn, tears, &why);
            }
        }
        assert!(rotted > 0 && rotted_again > 0 && passed > 0);
    }

    #[test]
    fn a_mark_follows_the_rot_seeds_0_to_249() {
        a_mark_follows_the_rot(0);
    }

    #[test]
    fn a_mark_follows_the_rot_seeds_250_to_499() {
        a_mark_follows_the_rot(250);
    }

    #[test]
    fn a_mark_follows_the_rot_seeds_500_to_749() {
        a_mark_follows_the_rot(500);
    }

    #[test]
    fn a_mark_follows_the_rot_seeds_750_to_999() {
        a_mark_follows_the_rot(750);
    }

    #[test]
    fn a_mark_follows_the_rot_seeds_1000_to_1249() {
        a_mark_follows_the_rot(1000);
    }

    #[test]
    fn a_mark_follows_the_rot_seeds_1250_to_1499() {
        a_mark_follows_the_rot(1250);
    }

    #[test]
    fn a_mark_follows_the_rot_seeds_1500_to_1749() {
        a_mark_follows_the_rot(1500);
    }

    #[test]
    fn a_mark_follows_the_rot_seeds_1750_to_1999() {
        a_mark_follows_the_rot(1750);
    }

    /// Rot past an unsynced shrink, then a writeback that reverts the cache:
    /// the durable mark past the end is not a mark of what the file reads,
    /// so a growth after it reads whole zeros.
    #[test]
    fn a_reverted_writeback_marks_no_byte_past_the_end() {
        let mut image = synced_sector();
        assert!(image.corrupt_bytes(200..201));
        image.set_len(100);
        image.set_len(150);
        assert_eq!(image.fail_writeback(true, &always_eligible), vec![0]);
        image.set_len(SECTOR_SIZE as u64);
        assert_eq!(image.visible_bytes()[200], 0);
        assert!(!image.has_damage());
    }

    /// A config whose crash gives each dirty sector one outcome: a tear with
    /// `shorn`, and the old or the new version without it.
    fn one_outcome(shorn: f64) -> StorageConfiguration {
        StorageConfiguration {
            clean_crash_probability: 0.0,
            crash_lost_probability: 0.0,
            crash_latent_fault_probability: 0.0,
            shorn_write_probability: shorn,
            ..StorageConfiguration::fast_local()
        }
    }

    /// A writeback that fails over a zero with no record: the whole sector tells
    /// the loss, also while the disk serves that zero wrong.
    #[test]
    fn a_lost_write_over_a_zero_that_reads_wrong_is_told() {
        for wrong in [false, true] {
            seeded(1);
            let mut image = image(0);
            let mut old = [0u8; SECTOR_SIZE];
            old[..100].fill(9);
            image.write(0, &old);
            image.rekey(0..512, &[(0..100, key_of(1, 0))]);
            sync_now(&mut image, &StorageConfiguration::fast_local());
            if wrong {
                assert!(image.corrupt_reads(300..301, 1));
            }
            image.write(300, &[7]);
            image.fail_writeback(false, &always_eligible);
            let told = image.loses_the_whole(0, true) || !image.rolled_back_in(0).is_empty();
            assert!(
                told,
                "wrong: {wrong}: nothing says that the write at 300 is lost"
            );
        }
    }

    /// A lying sync claims what the disk holds, not what it serves for some
    /// boots: the end of the fault makes no synced write look lost.
    #[test]
    fn the_claim_of_a_lying_sync_outlives_wrong_reads() {
        seeded(1);
        let config = StorageConfiguration {
            barrier_violation_probability: 1.0,
            ..StorageConfiguration::fast_local()
        };
        let mut image = image(0);
        image.write(0, &[1; SECTOR_SIZE]);
        sync_now(&mut image, &StorageConfiguration::fast_local());
        assert!(image.corrupt_reads(40..60, 1));
        image.write(0, &[1; 10]);
        sync_now(&mut image, &config);
        assert!(image.corrupt_reads(100..101, 1));
        image.fail_writeback(false, &always_eligible);
        image.keep_cache("f", true);
        image.end_boot();
        image.drop_cache(&|_| 1.0);
        image.crash("f", &config, true, &always_eligible);
    }

    /// A lying sync of the bytes that the disk holds loses nothing at a crash.
    #[test]
    fn a_lying_sync_of_the_same_bytes_loses_nothing_under_wrong_reads() {
        for wrong in [false, true] {
            seeded(1);
            let config = StorageConfiguration {
                barrier_violation_probability: 1.0,
                clean_crash_probability: 0.0,
                ..StorageConfiguration::fast_local()
            };
            let mut image = image(0);
            image.write(0, &[1; SECTOR_SIZE]);
            sync_now(&mut image, &StorageConfiguration::fast_local());
            if wrong {
                assert!(image.corrupt_reads(40..60, 1));
            }
            image.write(0, &[1; SECTOR_SIZE]);
            sync_now(&mut image, &config);
            image.crash("f", &config, true, &always_eligible);
            image.end_boot();
            assert_eq!(image.visible_bytes(), [1; SECTOR_SIZE]);
            assert!(
                !image.has_damage(),
                "wrong {wrong}: the disk holds what the sync said"
            );
        }
    }

    /// The store writes bytes again that it read wrong, and a crash takes that
    /// write back, or tears it. The disk held the same bytes all along, so once
    /// the boots of the fault end nothing there is damaged.
    #[test]
    fn a_crash_over_a_repair_of_wrong_reads_leaves_no_damage() {
        let mut rolled_back = 0;
        for (seed, shorn) in (0..64).map(|seed| (seed, [0.0, 1.0][as_index(seed % 2)])) {
            let mut image = synced_sector();
            let right = image.visible_bytes();
            assert!(image.corrupt_reads(100..101, 1));
            image.write(0, &right);
            seeded(seed);
            let report = image.crash("f", &one_outcome(shorn), false, &always_eligible);
            for bytes in &report.rolled_back {
                image.mark_damaged_bytes(bytes.clone());
            }
            assert!(report.rolled_back_whole.is_empty(), "seed {seed}");
            rolled_back += u32::from(report.resolutions[0].outcome != CrashOutcome::KeptNew);
            image.end_boot();
            assert_eq!(image.visible_bytes(), right, "seed {seed}");
            assert!(!image.has_damage(), "seed {seed}");
        }
        assert!(rolled_back > 0);
    }

    /// Rot of one byte, a repair of it, and a crash that tears the repair: the
    /// byte is old or new, and only the old one is damaged.
    #[test]
    fn a_tear_beside_the_repaired_byte_leaves_one_version() {
        let mut outcomes = BTreeSet::new();
        for seed in 0..64 {
            let mut image = synced_sector();
            let right = image.visible_bytes();
            assert!(image.corrupt_bytes(100..101));
            image.write(0, &right);
            seeded(seed);
            let report = image.crash("f", &one_outcome(1.0), false, &always_eligible);
            let outcome = report.resolutions[0].outcome;
            assert_ne!(outcome, CrashOutcome::Shorn, "seed {seed}");
            assert_eq!(
                image.has_damage(),
                image.visible_bytes() != right,
                "seed {seed}"
            );
            outcomes.insert(outcome == CrashOutcome::KeptNew);
        }
        assert_eq!(outcomes.len(), 2, "both versions came back");
    }

    /// A torn write ends a mark on the whole sector, as a landed one does:
    /// only the bytes that the tear mixed are damaged.
    #[test]
    fn a_torn_write_ends_a_whole_mark() {
        let config = one_outcome(1.0);
        let mut torn = 0;
        for seed in 0..32 {
            let mut image = synced_sector();
            image.mark_damaged(0..1);
            image.write(0, &[3; 400]);
            seeded(seed);
            let report = image.crash("f", &config, false, &always_eligible);
            if report.resolutions[0].outcome == CrashOutcome::Shorn {
                torn += 1;
                assert!(
                    !image.damage_overlaps(400..SECTOR_SIZE as u64),
                    "seed {seed}"
                );
            }
        }
        assert!(torn > 0);
    }

    /// A reverted writeback gives an immune sector no latent fault back.
    #[test]
    fn a_reverted_writeback_heals_an_immune_sector() {
        for (weight, faulted) in [(1.0, true), (0.0, false)] {
            let mut image = synced_sector();
            image.corrupt(0..1);
            image.mark_damaged(0..1);
            image.write(0, &[2; SECTOR_SIZE]);
            image.fail_writeback(true, &|_| weight);
            assert_eq!(image.visible_bytes(), [1; SECTOR_SIZE]);
            assert_eq!(image.is_corrupt(0), faulted, "weight {weight}");
            assert_eq!(image.has_damage(), faulted, "weight {weight}");
        }
    }

    /// Rot in the synced part of a sector that only a growth made dirty: no
    /// write covers it, so the file reads it at once, and no crash takes it
    /// for a lost synced write.
    #[test]
    fn rot_before_an_unsynced_growth_reads_at_once() {
        for lost in [0.0, 1.0] {
            for clean in [0.0, 1.0] {
                seeded(1);
                let config = StorageConfiguration::fast_local();
                let mut image = image(0);
                image.write(0, &[1; 100]);
                sync_now(&mut image, &config);
                image.set_len(SECTOR_SIZE as u64);
                assert!(image.corrupt_bytes(46..47));
                assert_rotted(&image, 46, 1);
                let config = StorageConfiguration {
                    clean_crash_probability: clean,
                    crash_lost_probability: lost,
                    ..config
                };
                image.crash("f", &config, false, &always_eligible);
                assert_rotted(&image, 46, 1);
            }
        }
    }

    /// A crash that keeps an unsynced growth's length but loses its new
    /// sector leaves a torn tail: no damage mark, and no key of the write it
    /// lost, so the declaration of that key reads as never landed.
    #[test]
    fn a_lost_torn_tail_keeps_no_key() {
        let config = StorageConfiguration {
            clean_crash_probability: 0.0,
            correlated_rollback_probability: 0.0,
            crash_lost_probability: 1.0,
            crash_latent_fault_probability: 0.0,
            shorn_write_probability: 0.0,
            length_survives_crash_probability: 1.0,
            ..StorageConfiguration::fast_local()
        };
        let sector = SECTOR_SIZE as u64;
        for seed in 0..8_u64 {
            seeded(seed);
            let mut image = FileImage::new(0, 42, true);
            image.write(0, &[3; SECTOR_SIZE]);
            sync_now(&mut image, &config);
            image.write(sector, &[4; SECTOR_SIZE]);
            image.rekey(sector..2 * sector, &[(sector..2 * sector, 7)]);
            image.crash("f", &config, false, &always_eligible);
            assert_eq!(image.size(), 2 * sector, "seed {seed}: the length survives");
            assert_eq!(
                image.keys().runs().count(),
                0,
                "seed {seed}: no key is left"
            );
            assert!(
                !image.damage_overlaps(sector..2 * sector),
                "seed {seed}: a torn tail is not damage"
            );
        }
    }

    /// The damage of a latent fault is a property of the sector, not of the
    /// read: one whole read and the same sector read in parts see the same
    /// bytes (#470).
    #[test]
    fn latent_damage_does_not_depend_on_the_read_range() {
        seeded(9);
        let mut image = image(2 * SECTOR_SIZE as u64);
        let payload: Vec<u8> = (0..=255u8).cycle().take(2 * SECTOR_SIZE).collect();
        image.write(0, &payload);
        image.corrupt(0..2);

        let mut whole = vec![0u8; 2 * SECTOR_SIZE];
        image.read(0, &mut whole).expect("read failed");
        for part in [1, 7, 128, 300, SECTOR_SIZE] {
            let mut split = vec![0u8; 2 * SECTOR_SIZE];
            for (at, chunk) in split.chunks_mut(part).enumerate() {
                image.read((at * part) as u64, chunk).expect("read failed");
            }
            assert_eq!(split, whole, "reads of {part} bytes");
        }
        let flipped: u32 = whole
            .iter()
            .zip(&payload)
            .map(|(a, b)| (a ^ b).count_ones())
            .sum();
        assert_eq!(flipped, 2, "one bit in each faulted sector");
    }

    /// A latent fault that an unsynced overwrite cleared comes back when a
    /// crash rolls the sector back to its old bytes (#470). An immune sector
    /// stays healed.
    #[test]
    fn a_rollback_brings_back_the_old_latent_fault() {
        let config = StorageConfiguration {
            clean_crash_probability: 1.0,
            ..StorageConfiguration::fast_local()
        };
        for (weight, faulted) in [
            (always_eligible as fn(u64) -> f64, true),
            (never_eligible as fn(u64) -> f64, false),
        ] {
            seeded(10);
            let mut image = image(SECTOR_SIZE as u64);
            image.write(0, &[5; SECTOR_SIZE]);
            sync_now(&mut image, &config);
            image.corrupt(0..1);
            image.mark_damaged(0..1);
            image.write(0, &[6; SECTOR_SIZE]);
            assert!(!image.is_corrupt(0), "the write cleared the fault");
            // The writeback fails: the sector keeps its old bytes on disk.
            image.fail_writeback(false, &always_eligible);
            image.crash("f", &config, false, &weight);

            assert_eq!(image.is_corrupt(0), faulted, "weight {}", weight(0));
            assert_eq!(image.has_damage(), faulted, "weight {}", weight(0));
            let mut buf = vec![0u8; SECTOR_SIZE];
            image.read(0, &mut buf).expect("read failed");
            let flipped: u32 = buf.iter().map(|byte| (byte ^ 5).count_ones()).sum();
            assert_eq!(flipped, u32::from(faulted), "weight {}", weight(0));
        }
    }

    /// A latent fault planted after a write and made durable by a sync stays
    /// across a crash; the same fault on a rolled-back write does not.
    #[test]
    fn a_synced_fault_survives_a_crash() {
        seeded(11);
        let config = StorageConfiguration::fast_local();
        let mut image = image(SECTOR_SIZE as u64);
        image.write(0, &[7; SECTOR_SIZE]);
        image.corrupt(0..1);
        sync_now(&mut image, &config);
        image.crash("f", &config, false, &always_eligible);
        assert!(image.is_corrupt(0), "the fault is on the durable bytes");
    }

    /// Damage to part of a sector covers only those bytes; any other damage
    /// to the sector covers it whole, and a rewrite heals it.
    #[test]
    fn a_partial_damage_span_covers_only_its_bytes() {
        let size = SECTOR_SIZE as u64;
        let mut image = image(2 * size);
        image.mark_damaged_bytes(100..108);
        assert!(image.damage_overlaps(104..200));
        assert!(!image.damage_overlaps(0..100), "the bytes before the span");
        assert!(
            !image.damage_overlaps(108..size),
            "the bytes after the span"
        );
        assert!(!image.damage_overlaps(size..2 * size), "the next sector");
        // A second span stays apart from the first: the bytes between them
        // were never damaged (the fault engine priced only these bytes).
        image.mark_damaged_bytes(300..310);
        assert!(image.damage_overlaps(305..306), "the second span");
        assert!(!image.damage_overlaps(108..300), "the bytes between spans");
        assert!(!image.damage_overlaps(310..size));
        // A span that touches both joins them.
        image.mark_damaged_bytes(108..300);
        assert!(image.damage_overlaps(200..201), "the joined span");
        assert!(!image.damage_overlaps(310..size));
        // A whole-sector fault ends the span.
        image.mark_damaged(0..1);
        assert!(image.damage_overlaps(0..1));
        // A range across two sectors damages each in part.
        let mut image = super::tests::image(2 * size);
        image.mark_damaged_bytes(size - 4..size + 4);
        assert!(image.damage_overlaps(size - 1..size));
        assert!(image.damage_overlaps(size..size + 1));
        assert!(!image.damage_overlaps(0..size - 4));
        assert!(!image.damage_overlaps(size + 4..2 * size));
        // A rewrite heals the sector, and a later span starts fresh.
        image.write(0, &[1; SECTOR_SIZE]);
        assert!(!image.damage_overlaps(0..size));
        image.mark_damaged_bytes(0..2);
        assert!(
            !image.damage_overlaps(size - 4..size),
            "the old span is gone"
        );
    }

    /// A write to a part of a damaged sector heals only that part, and a
    /// crash that rolls the write back brings the damage of the part back.
    #[test]
    fn a_write_heals_only_the_damaged_bytes_it_covers() {
        let config = StorageConfiguration {
            clean_crash_probability: 0.0,
            ..StorageConfiguration::fast_local()
        };
        let sector = SECTOR_SIZE as u64;
        let mut rolled_back = 0;
        for seed in 0..32 {
            seeded(seed);
            let mut image = image(sector);
            image.mark_damaged_bytes(100..300);
            assert!(image.write(200, &[3; 200]));
            assert!(image.damage_overlaps(100..200), "not written");
            assert!(!image.damage_overlaps(200..sector), "written");
            let report = image.crash("f", &config, false, &always_eligible);
            assert!(image.damage_overlaps(100..200), "seed {seed}");
            if report.resolutions[0].outcome == CrashOutcome::KeptOld {
                rolled_back += 1;
                assert!(image.damage_overlaps(200..300), "seed {seed}");
                assert!(!image.damage_overlaps(300..sector), "seed {seed}");
            }
        }
        assert!(rolled_back > 0);
        let mut image = image(sector);
        image.mark_damaged_bytes(100..300);
        image.write(200, &[3; 200]);
        sync_now(&mut image, &config);
        image.crash("f", &config, false, &always_eligible);
        assert!(image.damage_overlaps(100..200), "synced, not written");
        assert!(!image.damage_overlaps(200..sector), "synced and written");
    }

    /// A sector torn by a crash is damaged where its two versions differ:
    /// a record beside them, the same in both, is whole.
    #[test]
    fn a_torn_sector_is_damaged_only_where_its_versions_differ() {
        let config = StorageConfiguration {
            clean_crash_probability: 0.0,
            shorn_write_probability: 1.0,
            ..StorageConfiguration::fast_local()
        };
        let mut torn = 0;
        for seed in 0..64 {
            seeded(seed);
            let mut image = image(SECTOR_SIZE as u64);
            image.write(0, &[1; 100]);
            sync_now(&mut image, &config);
            image.write(100, &[2; 100]);
            let report = image.crash("f", &config, false, &always_eligible);
            if report.resolutions[0].outcome == CrashOutcome::Shorn {
                torn += 1;
                assert!(!image.damage_overlaps(0..100), "seed {seed}");
                assert!(image.damage_overlaps(100..200), "seed {seed}");
            }
        }
        assert!(torn > 0);
    }

    /// Syncs that overlap writes, length changes and each other keep the
    /// barrier: once a sync completed, every byte it covers holds, in the
    /// durable image, a value that reads saw when the sync was issued or
    /// later, and so does the length.
    #[test]
    fn overlapping_syncs_keep_the_barrier() {
        const MAX_LEN: usize = 6 * SECTOR_SIZE;
        let config = StorageConfiguration::fast_local();
        for seed in 0..200_u64 {
            let mut rng = <rand_chacha::ChaCha8Rng as rand::SeedableRng>::seed_from_u64(seed);
            let mut draw = |bound: usize| rand::RngExt::random_range(&mut rng, 0..bound);
            let mut image = FileImage::new(0, seed, false);
            // What reads saw after each step, and the syncs in flight with
            // the step and the bytes each one covers.
            let mut seen: Vec<Vec<u8>> = vec![Vec::new()];
            let mut syncs = Vec::new();
            // For each byte, and for the length, the newest step that a
            // completed sync covers.
            let mut floor = vec![0_usize; MAX_LEN];
            let mut length_floor = 0;
            for step in 1..=200_usize {
                let now = seen.len() - 1;
                let visible = image.visible_bytes().len();
                match draw(10) {
                    0..=3 => {
                        let start = draw(MAX_LEN);
                        let len = 1 + draw((MAX_LEN - start).min(900));
                        let value = u8::try_from(step).expect("a small step");
                        image.write(start as u64, &vec![value; len]);
                    }
                    4 => {
                        image.set_len(draw(MAX_LEN + 1) as u64);
                    }
                    5 | 6 => syncs.push((now, 0..visible, true, image.sync_point(None))),
                    7 if visible > 0 => {
                        let start = draw(visible);
                        let len = 1 + draw(visible - start);
                        let point = image.sync_point(Some((start as u64, len)));
                        syncs.push((now, start..start + len, false, point));
                    }
                    _ if !syncs.is_empty() => {
                        let (issued, bytes, whole, point) = syncs.remove(draw(syncs.len()));
                        image.sync(&point, &config, &always_eligible);
                        for at in &mut floor[bytes] {
                            *at = issued.max(*at);
                        }
                        if whole {
                            length_floor = issued.max(length_floor);
                        }
                    }
                    _ => {}
                }
                seen.push(image.visible_bytes());

                let durable = image.durable_bytes();
                let lengths = seen[length_floor..].iter().map(Vec::len);
                assert!(
                    lengths.clone().min() <= Some(durable.len())
                        && Some(durable.len()) <= lengths.max(),
                    "seed {seed} step {step}: a durable length of {}",
                    durable.len()
                );
                for (at, since) in floor.iter().enumerate().step_by(61) {
                    let since = (*since).max(length_floor);
                    let held = durable.get(at);
                    assert!(
                        seen[since..].iter().any(|then| then.get(at) == held)
                            // A hole that no sync flushed reads the fill.
                            || held == Some(&0)
                                && seen[since..].iter().any(|then| at >= then.len()),
                        "seed {seed} step {step}: byte {at} is durably {held:?}, not since {since}"
                    );
                }
            }
        }
    }

    /// The bytes and the length that arrive while a sync runs stay volatile.
    #[test]
    fn a_sync_leaves_later_writes_volatile() {
        reset_sim_rng();
        let config = StorageConfiguration::fast_local();
        let mut image = FileImage::new(0, 7, false);
        image.write(0, &[1; 700]);
        let point = image.sync_point(None);
        assert_eq!(point.flushed_bytes(), 1024);
        image.write(700, &[2; 1000]);
        assert_eq!(
            image.sync(&point, &config, &always_eligible),
            Vec::<u64>::new()
        );
        assert_eq!(image.durable_bytes(), [1; 700]);
        assert_eq!(image.dirty_sectors(), [1, 2, 3], "sector 1 grew");
        // The late write is lost in the crash; the synced bytes are not.
        let lossy = StorageConfiguration {
            clean_crash_probability: 0.0,
            crash_lost_probability: 1.0,
            length_survives_crash_probability: 0.0,
            ..config
        };
        let report = image.crash("f", &lossy, false, &always_eligible);
        assert_eq!(report.lost_synced, Vec::<u64>::new());
        assert_eq!(image.visible_bytes()[..700], [1; 700]);
        assert!(!image.visible_bytes().contains(&2));
    }
}

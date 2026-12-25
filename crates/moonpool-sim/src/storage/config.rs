//! # Storage Simulation Configuration
//!
//! This module provides configuration for storage simulation, following
//! FoundationDB's battle-tested simulation approach and TigerBeetle's deterministic
//! testing patterns.
//!
//! ## Performance Parameters
//!
//! | Parameter | Config Field | Default | Description |
//! |-----------|--------------|---------|-------------|
//! | IOPS | `iops` | 25,000 | I/O operations per second limit |
//! | Bandwidth | `bandwidth` | 150 MB/s | Maximum throughput in bytes/sec |
//! | Read latency | `read_latency` | 50-200µs | Time for read operations |
//! | Write latency | `write_latency` | 100-500µs | Time for write operations |
//! | Sync latency | `sync_latency` | 1-5ms | Time for sync operations |
//! | Namespace latency | `namespace_latency` | 0.2-1.2ms | Time for open, delete, rename, `create_dir_all`, `sync_dir` |
//!
//! Every operation also waits in its disk's queue: the disk serves one
//! operation at a time, each for `1/iops` plus its bytes over `bandwidth`
//! (a sync pays for the bytes it flushes), so parallel operations finish
//! one after the other and a slow disk builds a backlog.
//!
//! ## Fault Injection
//!
//! | Fault | Config Field | Default | Real-World Scenario |
//! |-------|--------------|---------|---------------------|
//! | Read EIO | `read_eio_probability` | 0% | A latent sector error: its 4 KiB page stays unreadable until written |
//! | Write EIO | `write_eio_probability` | 0% | The device refusing a write |
//! | Read corruption | `read_corruption_probability` | 0% | ECC failures, DRAM bit flips, media degradation |
//! | Write corruption | `write_corruption_probability` | 0% | Bad sectors, controller bugs |
//! | Crash damage | `crash_lost_probability` / `crash_latent_fault_probability` | 0% | Power loss damaging an unsynced sector |
//! | Misdirected write | `misdirect_write_probability` | 0% | Write lands at wrong location |
//! | Misdirected read | `misdirect_read_probability` | 0% | Read returns wrong data |
//! | Wrong reads | `wrong_read_probability` | 0% | A sector reads wrong for one to three boots, then right again |
//! | Phantom write | `phantom_write_probability` | 0% | Write appears to succeed but doesn't persist |
//! | Sync failure | `sync_failure_probability` | 0% | fsync fails, the dirty pages stay dirty |
//! | Writeback error | `writeback_error_probability` | 0% | fsyncgate: writeback fails, the pages are marked clean, a retried fsync succeeds |
//!
//! ## Writeback Errors (fsyncgate)
//!
//! A writeback error is the failure the PostgreSQL "fsyncgate" thread found:
//! the kernel fails to write a dirty page back, marks it clean anyway, and
//! reports the error once. A retried sync then returns success for bytes that
//! never reached the device, and a crash can still lose them.
//! `writeback_error_revert_probability` also drops the new bytes from the
//! cache, so reads return the durable ones (the per-filesystem variant
//! Rebello et al., ATC '20, measured). `writeback_error_reporting` picks which
//! open handles see the error ([`WritebackErrorReporting`]).
//!
//! ## Dynamic Disk Degradation Episodes
//!
//! Real disks degrade *episodically* rather than at a fixed steady-state rate.
//! These knobs are off by default (probabilities 0, no-op multipliers); when
//! enabled they make a file enter a stall or throttle episode for a duration,
//! surfacing timeout cascades and backpressure collapse. FDB ref:
//! `DiskFailureInjector` / `getDiskDelay()`.
//!
//! | Episode | Config Field | Default | Effect while active |
//! |---------|--------------|---------|---------------------|
//! | Stall | `disk_stall_probability` / `disk_stall_duration` | 0% | Disk frozen until expiry; I/O waits out the window |
//! | Throttle | `disk_throttle_probability` / `disk_throttle_duration` | 0% | Effective IOPS/bandwidth divided by the multipliers |
//! | Throttle factor | `disk_throttle_iops_multiplier` / `disk_throttle_bandwidth_multiplier` | 1.0 | Divisor applied to IOPS / bandwidth |
//!
//! ## Disk Failure
//!
//! A disk that *fails* is not slow, it is gone: every I/O issued to it after
//! the failure is accepted and never completes. FDB ref: `failedDisk` /
//! `waitUntilDiskReady()` returning `Never()`. Off by default.
//!
//! | Fault | Config Field | Default | Effect while active |
//! |-------|--------------|---------|---------------------|
//! | Disk failure | `disk_failure_probability` | 0% | Every later read/write/sync/`set_len` on that process's disk stays pending forever |
//!
//! ## Dropped Mutations
//!
//! A write, positioned write, sync, or `set_len` whose future is dropped
//! before it completes still lands, as it does on every real backend: the
//! effect reaches the file at its scheduled time, through the same fault
//! rolls as an awaited operation, and nobody is woken. One knob models the
//! operation that never reached the device:
//!
//! | Fault | Config Field | Default | Effect |
//! |-------|--------------|---------|--------|
//! | Dropped mutation discarded | `dropped_mutation_discard_probability` | 0% | A dropped mutation is discarded whole instead of landing |
//!
//! ## Configuration Examples
//!
//! ### Fast Local Testing (No Chaos)
//! ```rust
//! use moonpool_sim::storage::StorageConfiguration;
//!
//! let config = StorageConfiguration::fast_local();
//! // All faults disabled, minimal latencies
//! ```
//!
//! ### Full Chaos Testing
//! ```rust
//! use moonpool_sim::storage::StorageConfiguration;
//!
//! let config = StorageConfiguration::random_for_seed();
//! // Randomized fault parameters for comprehensive testing
//! ```
//!
//! ## FDB/TigerBeetle References
//!
//! - Simulated file operations: FDB sim2.actor.cpp
//! - Storage faults: TigerBeetle storage simulation
//! - Crash consistency: FDB AsyncFileKAIO, TigerBeetle deterministic testing

use crate::network::config::{LatencyDistribution, random_latency_for_seed};
use crate::sim::rng::{sim_random_bool, sim_random_range};
use std::time::Duration;

/// A storage fault family that can be retained or suppressed by a
/// [`StorageFaultMask`].
///
/// The mask only suppresses faults a storage chaos profile selected; it never
/// enables a family whose sampled probability is already zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageFault {
    /// Read and write corruption (`read_corruption_probability`,
    /// `write_corruption_probability`).
    Corruption,
    /// Read `EIO` (`read_eio_probability`): a latent sector error, which
    /// stays until the sector is written and so destroys durable bytes:
    /// every read of the 4 KiB page that holds it fails.
    ReadEio,
    /// Write `EIO` (`write_eio_probability`): the write fails and nothing
    /// lands; no durable byte changes.
    WriteEio,
    /// Misdirected reads and writes.
    Misdirect,
    /// Writes that report success and never persist.
    PhantomWrite,
    /// Failed `sync_all` / `sync_data`.
    SyncFailure,
    /// Short reads and writes.
    ShortTransfer,
    /// Unsynced directory-entry loss at a crash.
    DirEntryLoss,
    /// Crash damage to unsynced sectors (`crash_lost_probability`,
    /// `crash_latent_fault_probability`, `shorn_write_probability`).
    CrashDamage,
    /// Disk stall and throttle episodes.
    Degradation,
    /// A disk that fails for good: every later operation stays pending
    /// forever.
    DiskFailure,
    /// A dropped write, sync, or `set_len` that never reached the device
    /// (`dropped_mutation_discard_probability`). Removing it makes every
    /// dropped mutation land.
    DroppedMutationDiscard,
    /// A failed writeback that marks the dirty pages clean
    /// (`writeback_error_probability`, the fsyncgate family).
    WritebackError,
    /// Durable bytes that read wrong for some boots, and then right again
    /// (`wrong_read_probability`).
    WrongReads,
}

/// Which open handles of a file see a writeback error on their next sync.
///
/// Each variant is the behaviour of a real kernel. Whatever the variant, the
/// pages the failed writeback marked clean are not durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WritebackErrorReporting {
    /// Linux 4.16 and later (`errseq_t`): every handle sees each error once.
    /// A handle opened after the error sees it only when no handle saw it
    /// before.
    #[default]
    Errseq,
    /// Linux 4.13 to 4.15: only the handles open before the error see it, once
    /// each. A handle opened after the error never sees it.
    OpenedBefore,
    /// Linux before 4.13 (`AS_EIO`): the first sync on any handle sees the
    /// error and clears it, so the other handles never see it.
    FirstCaller,
    /// No handle ever sees the error (some BSD releases): the sync lies. Never
    /// drawn by [`StorageConfiguration::random_for_seed`]; opt in.
    Silent,
}

impl WritebackErrorReporting {
    /// The variants [`StorageConfiguration::random_for_seed`] draws from: the
    /// ones that report the error to at least one handle.
    const REPORTING: [Self; 3] = [Self::Errseq, Self::OpenedBefore, Self::FirstCaller];
}

impl StorageFault {
    /// Every storage fault family, in mask order.
    pub const ALL: [Self; 14] = [
        Self::Corruption,
        Self::ReadEio,
        Self::Misdirect,
        Self::PhantomWrite,
        Self::SyncFailure,
        Self::ShortTransfer,
        Self::DirEntryLoss,
        Self::CrashDamage,
        Self::Degradation,
        Self::DiskFailure,
        Self::DroppedMutationDiscard,
        Self::WritebackError,
        Self::WriteEio,
        Self::WrongReads,
    ];

    /// The family's name in `snake_case`, as the `chaos_families` fault
    /// event writes it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Corruption => "corruption",
            Self::ReadEio => "read_eio",
            Self::WriteEio => "write_eio",
            Self::Misdirect => "misdirect",
            Self::PhantomWrite => "phantom_write",
            Self::SyncFailure => "sync_failure",
            Self::ShortTransfer => "short_transfer",
            Self::DirEntryLoss => "dir_entry_loss",
            Self::CrashDamage => "crash_damage",
            Self::Degradation => "degradation",
            Self::DiskFailure => "disk_failure",
            Self::DroppedMutationDiscard => "dropped_mutation_discard",
            Self::WritebackError => "writeback_error",
            Self::WrongReads => "wrong_reads",
        }
    }

    const fn bit(self) -> u16 {
        match self {
            Self::Corruption => 1 << 0,
            Self::ReadEio => 1 << 1,
            Self::Misdirect => 1 << 2,
            Self::PhantomWrite => 1 << 3,
            Self::SyncFailure => 1 << 4,
            Self::ShortTransfer => 1 << 5,
            Self::DirEntryLoss => 1 << 6,
            Self::CrashDamage => 1 << 7,
            Self::Degradation => 1 << 8,
            Self::DiskFailure => 1 << 9,
            Self::DroppedMutationDiscard => 1 << 10,
            Self::WritebackError => 1 << 11,
            Self::WriteEio => 1 << 12,
            Self::WrongReads => 1 << 13,
        }
    }
}

/// A deterministic allow-mask for per-seed storage fault profiles, the
/// storage twin of [`NetworkFaultMask`](crate::NetworkFaultMask).
///
/// [`StorageFaultMask::all`] is the default. Removing a family makes it inert
/// after the builder has sampled its Random or Swarm profile, without
/// consuming any randomness, so exploration recipes and replay are
/// unchanged. A harness that cannot observe a family's effect — a disk that
/// fails silently, say — removes it here rather than judging a run it cannot
/// explain.
///
/// # Example
///
/// ```
/// use moonpool_sim::{StorageFault, StorageFaultMask};
///
/// let mask = StorageFaultMask::all().without(StorageFault::DiskFailure);
/// assert!(!mask.contains(StorageFault::DiskFailure));
/// assert!(mask.contains(StorageFault::Corruption));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageFaultMask(u16);

impl Default for StorageFaultMask {
    fn default() -> Self {
        Self::all()
    }
}

impl StorageFaultMask {
    const ALL: u16 = (1 << 14) - 1;

    /// Retain every selected storage fault family.
    #[must_use]
    pub const fn all() -> Self {
        Self(Self::ALL)
    }

    /// Suppress every storage fault family.
    #[must_use]
    pub const fn none() -> Self {
        Self(0)
    }

    /// Return a mask that also retains `fault`.
    #[must_use]
    pub const fn with(self, fault: StorageFault) -> Self {
        Self(self.0 | fault.bit())
    }

    /// Return a mask that suppresses `fault`.
    #[must_use]
    pub const fn without(self, fault: StorageFault) -> Self {
        Self(self.0 & !fault.bit())
    }

    /// Return whether `fault` is retained by this mask.
    #[must_use]
    pub const fn contains(self, fault: StorageFault) -> bool {
        self.0 & fault.bit() != 0
    }

    /// The families that a sampled configuration has on: the inverse of
    /// applying a mask.
    #[must_use]
    pub fn of(config: &StorageConfiguration) -> Self {
        let on = [
            (
                StorageFault::Corruption,
                config.read_corruption_probability > 0.0
                    || config.write_corruption_probability > 0.0,
            ),
            (StorageFault::ReadEio, config.read_eio_probability > 0.0),
            (StorageFault::WriteEio, config.write_eio_probability > 0.0),
            (
                StorageFault::Misdirect,
                config.misdirect_read_probability > 0.0 || config.misdirect_write_probability > 0.0,
            ),
            (
                StorageFault::PhantomWrite,
                config.phantom_write_probability > 0.0,
            ),
            (
                StorageFault::SyncFailure,
                config.sync_failure_probability > 0.0,
            ),
            (
                StorageFault::ShortTransfer,
                config.short_transfer_probability > 0.0,
            ),
            (
                StorageFault::DirEntryLoss,
                config.unsynced_dir_entry_loss_probability > 0.0,
            ),
            (
                StorageFault::CrashDamage,
                config.crash_lost_probability > 0.0
                    || config.crash_latent_fault_probability > 0.0
                    || config.shorn_write_probability > 0.0,
            ),
            (
                StorageFault::Degradation,
                config.disk_stall_probability > 0.0 || config.disk_throttle_probability > 0.0,
            ),
            (
                StorageFault::DiskFailure,
                config.disk_failure_probability > 0.0,
            ),
            (
                StorageFault::DroppedMutationDiscard,
                config.dropped_mutation_discard_probability > 0.0,
            ),
            (
                StorageFault::WritebackError,
                config.writeback_error_probability > 0.0,
            ),
            (
                StorageFault::WrongReads,
                config.wrong_read_probability > 0.0,
            ),
        ];
        on.into_iter()
            .filter(|(_, on)| *on)
            .fold(Self::none(), |mask, (fault, _)| mask.with(fault))
    }

    /// The names of the families this mask retains, comma separated, in mask
    /// order.
    #[must_use]
    pub fn names(self) -> String {
        StorageFault::ALL
            .into_iter()
            .filter(|f| self.contains(*f))
            .map(StorageFault::name)
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Zero every suppressed family's probabilities in `config`.
    pub(crate) fn apply_to(self, config: &mut StorageConfiguration) {
        if !self.contains(StorageFault::Corruption) {
            config.read_corruption_probability = 0.0;
            config.write_corruption_probability = 0.0;
        }
        if !self.contains(StorageFault::WrongReads) {
            config.wrong_read_probability = 0.0;
        }
        if !self.contains(StorageFault::ReadEio) {
            config.read_eio_probability = 0.0;
        }
        if !self.contains(StorageFault::WriteEio) {
            config.write_eio_probability = 0.0;
        }
        if !self.contains(StorageFault::Misdirect) {
            config.misdirect_read_probability = 0.0;
            config.misdirect_write_probability = 0.0;
        }
        if !self.contains(StorageFault::PhantomWrite) {
            config.phantom_write_probability = 0.0;
        }
        if !self.contains(StorageFault::SyncFailure) {
            config.sync_failure_probability = 0.0;
        }
        if !self.contains(StorageFault::ShortTransfer) {
            config.short_transfer_probability = 0.0;
        }
        if !self.contains(StorageFault::DirEntryLoss) {
            config.unsynced_dir_entry_loss_probability = 0.0;
        }
        if !self.contains(StorageFault::CrashDamage) {
            config.crash_lost_probability = 0.0;
            config.crash_latent_fault_probability = 0.0;
            config.shorn_write_probability = 0.0;
        }
        if !self.contains(StorageFault::Degradation) {
            config.disk_stall_probability = 0.0;
            config.disk_throttle_probability = 0.0;
        }
        if !self.contains(StorageFault::DiskFailure) {
            config.disk_failure_probability = 0.0;
        }
        if !self.contains(StorageFault::DroppedMutationDiscard) {
            config.dropped_mutation_discard_probability = 0.0;
        }
        if !self.contains(StorageFault::WritebackError) {
            config.writeback_error_probability = 0.0;
        }
    }
}

/// Configuration for storage simulation parameters.
///
/// This struct contains all settings related to storage simulation including
/// performance characteristics and fault injection probabilities.
#[derive(Debug, Clone)]
pub struct StorageConfiguration {
    // =========================================================================
    // Performance Parameters
    // =========================================================================
    /// I/O operations per second limit.
    ///
    /// Typical values:
    /// - `NVMe` SSD: 100,000-500,000 IOPS
    /// - SATA SSD: 25,000-100,000 IOPS
    /// - HDD: 100-200 IOPS
    pub iops: u64,

    /// Maximum bandwidth in bytes per second.
    ///
    /// Typical values:
    /// - `NVMe` SSD: 3,000-7,000 MB/s
    /// - SATA SSD: 500-600 MB/s
    /// - HDD: 100-200 MB/s
    pub bandwidth: u64,

    /// Latency distribution for read operations.
    ///
    /// Typical values:
    /// - `NVMe` SSD: 20-100µs
    /// - SATA SSD: 50-200µs
    /// - HDD: 2-10ms
    pub read_latency: LatencyDistribution,

    /// Latency distribution for write operations.
    ///
    /// Typical values:
    /// - `NVMe` SSD: 20-100µs
    /// - SATA SSD: 100-500µs
    /// - HDD: 2-10ms
    pub write_latency: LatencyDistribution,

    /// Latency distribution for sync/flush operations.
    ///
    /// Sync operations ensure data durability and typically take
    /// longer than regular read/write operations.
    pub sync_latency: LatencyDistribution,

    /// Latency distribution for namespace operations: `open`, `delete`,
    /// `rename`, `create_dir_all` and `sync_dir`.
    ///
    /// Each one is a delayed operation that takes effect when it completes,
    /// so a crash can land between a `rename` and its `sync_dir`, and a
    /// failed disk hangs it. `exists` and `list_dir` read the cached
    /// namespace and take no time. The `FoundationDB` simulator opens a file in
    /// 0.2 ms to 1.2 ms (`MIN_OPEN_TIME`, `MAX_OPEN_TIME`).
    pub namespace_latency: LatencyDistribution,

    // =========================================================================
    // Fault Injection Probabilities
    // =========================================================================
    /// Per-sector probability that a read plants a *latent corruption*
    /// (0.0 - 1.0).
    ///
    /// # Real-World Scenario
    /// ECC failures, DRAM bit flips, and media degradation: the read succeeds
    /// and returns bytes that are not the ones written. The damage is latent —
    /// it stays on the sector, identically, until the sector is rewritten — so
    /// a retry never heals it.
    pub read_corruption_probability: f64,

    /// Per-sector probability that a write plants a *latent corruption*
    /// (0.0 - 1.0).
    ///
    /// # Real-World Scenario
    /// Bad sectors and controller bugs: the write is acknowledged, but what
    /// lands is not what was sent. Caught only by an end-to-end checksum.
    pub write_corruption_probability: f64,

    /// Probability that a read meets a *latent sector error* and fails with
    /// an I/O error (0.0 - 1.0).
    ///
    /// # Real-World Scenario
    /// A read error is a different thing from a read that succeeds and
    /// returns corrupt bytes. Code has to handle both, and conflating them
    /// hides half the bugs, so they are separate families here: this one
    /// errors, `read_corruption_probability` damages.
    ///
    /// The error is sticky. Before an `EIO` reaches the program, the drive
    /// has retried the sector for seconds and the kernel has retried its
    /// own transport errors; what is left is a sector the medium cannot
    /// read (Bairavasundaram et al., *An Analysis of Latent Sector Errors in
    /// Disk Drives*, SIGMETRICS'07). One sector of the read is planted
    /// unreadable: every later read that touches it fails too, across
    /// retries, restarts and crashes, until a write lands on it (the drive
    /// remaps it). The sector counts as damaged durable bytes, so the fault
    /// engine prices it like rot.
    pub read_eio_probability: f64,

    /// Probability that a write fails outright with an I/O error (0.0 - 1.0).
    ///
    /// The write half of [`read_eio_probability`](Self::read_eio_probability):
    /// the bytes never reach the disk and the caller is told so, as opposed to
    /// a phantom write, which lies.
    pub write_eio_probability: f64,

    // =========================================================================
    // Crash Model
    // =========================================================================
    // What a crash *does* to the writes a sync had not yet made durable. These
    // are not "should a crash happen" knobs — the harness decides that — but
    // the physics a crash resolves with once one does. Every sector written
    // since the last sync resolves independently: kept old, kept new, lost,
    // damaged, or (opt-in) shorn.
    /// Probability that a crash is fully clean: every unsynced write survives
    /// intact. `FoundationDB`'s `AsyncFileNonDurable` uses `p = 0.1`.
    pub clean_crash_probability: f64,

    /// Probability that a (non-clean) crash rolls back a contiguous run of
    /// sectors together — correlated erase-block damage (Zheng, FAST'13).
    pub correlated_rollback_probability: f64,

    /// Maximum sector-run length for a correlated rollback.
    pub correlated_rollback_max_run: u64,

    /// Per-sector probability that an unsynced sector resolves as *lost* on
    /// crash: it reverts to never-written and reads the file's fill pattern.
    pub crash_lost_probability: f64,

    /// Per-sector probability that an unsynced sector resolves with a *latent
    /// read fault* on crash: the new contents land, but reads return
    /// deterministically corrupted bytes.
    pub crash_latent_fault_probability: f64,

    /// Per-sector probability that an unsynced sector is *shorn* on crash: a
    /// sub-sector prefix/suffix mix of old and new bytes.
    ///
    /// **Off by default**: enabling it deliberately weakens sector atomicity
    /// to model pre-`AWUPF` drives and RAID-split shorn writes (Zheng,
    /// FAST'13).
    pub shorn_write_probability: f64,

    /// Probability that an unsynced length change (a write past the end, a
    /// `set_len`) survives a crash. Otherwise the file reverts to its last
    /// durable length.
    pub length_survives_crash_probability: f64,

    /// Probability that a file's never-written and lost sectors read
    /// deterministic garbage rather than zeros, drawn once per file.
    ///
    /// Zeros are the dangerous real-world case (SATA `RZAT`, `NVMe` `DLFEAT`,
    /// unwritten extents): code that infers "never written" from "reads as
    /// zero" is wrong, and only a fill that is sometimes zero and sometimes
    /// garbage catches it.
    pub garbage_fill_probability: f64,

    /// Per-sector probability that a sync *lies*: it reports a sector durable
    /// while leaving it volatile, so a later crash loses or reorders a synced
    /// write (the fsyncgate class; Zheng's unserializable writes).
    ///
    /// **Off by default**, and it changes what the simulator considers a bug:
    /// with the family armed, a sector that changed across a crash after being
    /// reported durable is reported as a
    /// [`StorageFaultKind::LostSyncedWrite`](crate::storage::StorageFaultKind::LostSyncedWrite)
    /// instead of failing the run as a simulator bug.
    pub barrier_violation_probability: f64,

    /// Probability of write landing at wrong location (0.0 - 1.0).
    ///
    /// # Real-World Scenario
    /// Simulates misdirected writes where data is written to a different
    /// block than intended. Tests checksum validation and corruption detection.
    /// `TigerBeetle` ref: storage fault injection
    pub misdirect_write_probability: f64,

    /// Probability of read returning data from wrong location (0.0 - 1.0).
    ///
    /// # Real-World Scenario
    /// Simulates misdirected reads where data is read from a different
    /// block than intended. Tests checksum validation. A read is never
    /// misdirected when the sectors it aims at, or the sectors it would be
    /// served from, have a fault weight of zero (the focus, the fault engine).
    /// `TigerBeetle` ref: storage fault injection
    pub misdirect_read_probability: f64,

    /// Probability that a read finds a sector which reads wrong for some boots,
    /// and then right again (0.0 - 1.0): one draw per read.
    ///
    /// # Real-World Scenario
    /// A bad cable, a weak head or a controller that serves an old block: the
    /// medium holds the right bytes, but each read of them is wrong, until the
    /// process restarts one to three times. A write of the sector ends it at
    /// once. A read again in the same boot gives the same wrong bytes.
    ///
    /// It drives a store that found a record damaged and went on without it
    /// into the boot in which the old record is readable again. The fault
    /// engine prices it as rot for as long as it lasts.
    pub wrong_read_probability: f64,

    /// Probability of write appearing to succeed but not persisting (0.0 - 1.0).
    ///
    /// # Real-World Scenario
    /// Simulates phantom writes where the write reports success but data
    /// is lost before reaching stable storage. Tests durability guarantees.
    pub phantom_write_probability: f64,

    /// Probability of sync/flush operation failing (0.0 - 1.0).
    ///
    /// # Real-World Scenario
    /// Simulates fsync failures which can indicate serious storage issues.
    /// Tests error handling in durability-critical code paths.
    pub sync_failure_probability: f64,

    /// Probability that the background writeback after a write fails
    /// (0.0 - 1.0): the fsyncgate family. Rolled once per write, over every
    /// dirty sector of the file.
    ///
    /// # Real-World Scenario
    /// The kernel marks the pages clean although they never reached the
    /// device. The error reaches the handles that
    /// [`writeback_error_reporting`](Self::writeback_error_reporting) names,
    /// and a retried sync returns success while a crash can still lose the
    /// bytes. Tests that the caller treats a sync error as data loss, not as
    /// something a retry fixes.
    pub writeback_error_probability: f64,

    /// Probability that a failed writeback also drops the new bytes from the
    /// cache, so reads return the durable ones (0.0 - 1.0). Otherwise reads
    /// still return the new bytes until a crash.
    pub writeback_error_revert_probability: f64,

    /// Which open handles see a writeback error.
    pub writeback_error_reporting: WritebackErrorReporting,

    // =========================================================================
    // Device Geometry
    // =========================================================================
    /// Alignment a direct-I/O file on this disk demands of offsets, transfer
    /// lengths, and buffer addresses.
    ///
    /// Reported to callers through
    /// [`StorageFile::constraints`](moonpool_core::StorageFile::constraints)
    /// and enforced on every transfer, so code that would earn `EINVAL` from a
    /// real `O_DIRECT` file earns it here. Must be a power of two. This is a
    /// *device* property: it is not the caller's block or page size, and it
    /// says nothing about crash atomicity.
    pub direct_io_alignment: usize,

    /// Whether this disk can provide direct I/O at all.
    ///
    /// `false` models a filesystem that refuses `O_DIRECT` (tmpfs, several
    /// network filesystems): a
    /// [`DirectIo::Optional`](moonpool_core::DirectIo::Optional) open falls
    /// back to buffered I/O and a
    /// [`DirectIo::Required`](moonpool_core::DirectIo::Required) open fails.
    pub direct_io_supported: bool,

    /// Probability that one unsynced directory entry does not survive a crash
    /// (0.0 - 1.0).
    ///
    /// # Real-World Scenario
    /// A create, delete, or rename changes the directory immediately but is
    /// only durable once the directory itself is synced
    /// ([`StorageProvider::sync_dir`](moonpool_core::StorageProvider::sync_dir)).
    /// A crash before that may leave a freshly created file nameless, or bring
    /// a deleted one back, however thoroughly the file's *contents* were
    /// synced. This is the fault that catches an engine which fsyncs its
    /// journal and forgets the directory holding it.
    ///
    /// The coin is drawn once per unit of divergence between the visible
    /// namespace and the durable one, at crash time. The names that reach one
    /// file form one unit, so a rename survives whole or is lost whole, as a
    /// journaling filesystem logs it; and a `sync_dir` of either directory of
    /// a rename makes both of its names durable.
    ///
    /// A filesystem also commits its metadata when no one asks (ext4 does
    /// every five seconds). So a file deleted before any directory sync may
    /// have had a durable name: one coin of two, drawn at the delete, lets a
    /// crash bring it back too, with what its own syncs covered.
    ///
    /// While `0.0` (the default) no coin is drawn and the whole visible
    /// namespace survives.
    pub unsynced_dir_entry_loss_probability: f64,

    /// Per-operation probability that a read or write moves *fewer* bytes than
    /// asked for (0.0 - 1.0).
    ///
    /// # Real-World Scenario
    /// `read(2)` and `write(2)` are allowed to transfer a prefix and return
    /// the count; so are their positioned forms. Callers that treat a
    /// `read_at`/`write_at` return value as "all of it" are wrong on real
    /// systems, and this knob makes them wrong here too, deterministically.
    ///
    /// A transfer is shortened to a non-empty prefix, never to zero: zero
    /// bytes means end of file for a read, and the caller would be right to
    /// stop. While `0.0` (the default) no operation draws from the RNG stream.
    pub short_transfer_probability: f64,

    // =========================================================================
    // Dynamic Disk Degradation Episodes
    // =========================================================================
    // Real disks degrade *episodically* rather than at a fixed steady-state rate:
    // brief full stalls (GC/thermal/firmware pauses) and longer throttle periods
    // (reduced IOPS/bandwidth). These surface timeout cascades and backpressure
    // collapse that steady-state timing never produces. Off by default (all 0).
    // FDB ref: `DiskFailureInjector` / `getDiskDelay()`.
    /// Per-operation probability of entering a *stall* episode (0.0 - 1.0).
    ///
    /// During a stall the disk is frozen until the episode expires; any I/O
    /// scheduled in that window waits out the remaining time before completing.
    pub disk_stall_probability: f64,

    /// How long a stall episode freezes the disk once entered.
    pub disk_stall_duration: Duration,

    /// Per-operation probability of entering a *throttle* episode (0.0 - 1.0).
    ///
    /// During a throttle the effective IOPS/bandwidth are divided by the
    /// configured multipliers for the duration of the episode. An operation
    /// that the disk still serves when it ends does the rest at the
    /// machine's own speed, so an episode costs an operation no more than
    /// what is left of the episode when the disk starts it.
    pub disk_throttle_probability: f64,

    /// How long a throttle episode reduces throughput once entered.
    pub disk_throttle_duration: Duration,

    /// Divisor applied to effective IOPS during a throttle episode (>= 1.0).
    ///
    /// E.g. `10.0` makes the disk handle one tenth its normal IOPS.
    pub disk_throttle_iops_multiplier: f64,

    /// Divisor applied to effective bandwidth during a throttle episode (>= 1.0).
    pub disk_throttle_bandwidth_multiplier: f64,

    // =========================================================================
    // Disk Failure
    // =========================================================================
    /// Per-operation probability that the owning process's disk *fails*
    /// (0.0 - 1.0).
    ///
    /// A failed disk answers nothing: the operation that failed it and every
    /// read, write, sync, or `set_len` issued to that process's files afterwards
    /// is accepted and never completes — the future stays `Pending` for the
    /// rest of the run. Nothing errors, nothing times out on the disk's behalf;
    /// only the caller's own timeout (or the process being killed) unblocks it.
    /// This is `FoundationDB`'s `failedDisk`, where `waitUntilDiskReady()`
    /// returns `Never()`.
    ///
    /// Scope and floor: the failure is keyed by the owning process IP, like a
    /// degradation episode, and **at most one disk is failed at a time** across
    /// the whole simulation, so a quorum system never loses more than one
    /// member to a hung disk. A crash or wipe of the owning process clears it
    /// (the reboot is the disk replacement) and fails the parked operations
    /// with `OperationInterrupted`; the next process to draw the coin may then
    /// fail its own disk. Recovery mode stops new failures but keeps one
    /// already in force.
    ///
    /// While `0.0` (the default) no operation draws from the RNG stream.
    pub disk_failure_probability: f64,

    // =========================================================================
    // Dropped Mutations
    // =========================================================================
    /// Probability that a write, positioned write, sync, or `set_len` whose
    /// future is dropped before it completes is discarded instead of landing
    /// (0.0 - 1.0).
    ///
    /// # Real-World Scenario
    /// Dropping an I/O future does not undo the I/O. On Tokio the
    /// `spawn_blocking` task keeps running; on `io_uring` the kernel owns the
    /// operation and the runtime holds its buffer until it completes. Code
    /// that wraps a write in a timeout or a `select!` and assumes "dropped
    /// means not written" corrupts data in production. So a dropped mutation
    /// keeps its scheduled completion: it lands at that time, through the
    /// same fault rolls as an awaited operation (torn, misdirected, phantom,
    /// failed sync, crash rules), and nobody is woken.
    ///
    /// This knob is the other outcome: the operation never reached the
    /// device (dropped before the runtime submitted it). The coin is drawn
    /// once, when the future is dropped, and a discarded mutation leaves no
    /// trace. A dropped mutation is only ever discarded whole or landed
    /// whole-or-faulted, never half-applied. A dropped read has no
    /// observable effect and is always cancelled; a mutation parked on a
    /// failed disk never completes either way.
    ///
    /// While `0.0` (the default) every dropped mutation lands and no drop
    /// draws from the RNG stream.
    pub dropped_mutation_discard_probability: f64,
}

impl Default for StorageConfiguration {
    fn default() -> Self {
        Self {
            // Performance parameters matching a typical SATA SSD
            iops: 25_000,
            bandwidth: 150_000_000, // 150 MB/s
            read_latency: LatencyDistribution::Uniform {
                start: Duration::from_micros(50),
                end: Duration::from_micros(200),
            },
            write_latency: LatencyDistribution::Uniform {
                start: Duration::from_micros(100),
                end: Duration::from_micros(500),
            },
            sync_latency: LatencyDistribution::Uniform {
                start: Duration::from_millis(1),
                end: Duration::from_millis(5),
            },
            namespace_latency: LatencyDistribution::Uniform {
                start: Duration::from_micros(200),
                end: Duration::from_micros(1200),
            },

            // Fault probabilities - disabled by default for predictable behavior
            read_corruption_probability: 0.0,
            write_corruption_probability: 0.0,
            misdirect_write_probability: 0.0,
            misdirect_read_probability: 0.0,
            wrong_read_probability: 0.0,
            phantom_write_probability: 0.0,
            sync_failure_probability: 0.0,
            writeback_error_probability: 0.0,
            writeback_error_revert_probability: 0.0,
            writeback_error_reporting: WritebackErrorReporting::Errseq,
            unsynced_dir_entry_loss_probability: 0.0,
            direct_io_alignment: 4096,
            direct_io_supported: true,
            short_transfer_probability: 0.0,
            read_eio_probability: 0.0,
            write_eio_probability: 0.0,
            clean_crash_probability: 0.1,
            correlated_rollback_probability: 0.25,
            correlated_rollback_max_run: 8,
            crash_lost_probability: 0.0,
            crash_latent_fault_probability: 0.0,
            shorn_write_probability: 0.0,
            length_survives_crash_probability: 0.5,
            garbage_fill_probability: 1.0,
            barrier_violation_probability: 0.0,

            // Dynamic disk degradation - disabled by default (no-op multipliers)
            disk_stall_probability: 0.0,
            disk_stall_duration: Duration::ZERO,
            disk_throttle_probability: 0.0,
            disk_throttle_duration: Duration::ZERO,
            disk_throttle_iops_multiplier: 1.0,
            disk_throttle_bandwidth_multiplier: 1.0,

            // Disk failure - disabled by default
            disk_failure_probability: 0.0,

            // Every dropped mutation lands
            dropped_mutation_discard_probability: 0.0,
        }
    }
}

impl StorageConfiguration {
    /// Create a new storage configuration with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a randomized storage configuration for chaos testing.
    ///
    /// Uses deterministic random values based on the simulation seed
    /// to create varied configurations across test runs.
    #[must_use]
    pub fn random_for_seed() -> Self {
        Self {
            // Randomize IOPS between 10,000 and 100,000
            iops: sim_random_range(10_000..100_000),

            // Randomize bandwidth between 50 MB/s and 500 MB/s
            bandwidth: sim_random_range(50_000_000..500_000_000),

            // Randomize latencies, mixing distribution shapes per field
            read_latency: random_latency_for_seed(
                Duration::from_micros(sim_random_range(20..100))
                    ..Duration::from_micros(sim_random_range(100..500)),
            ),
            write_latency: random_latency_for_seed(
                Duration::from_micros(sim_random_range(50..200))
                    ..Duration::from_micros(sim_random_range(200..1000)),
            ),
            sync_latency: random_latency_for_seed(
                Duration::from_micros(sim_random_range(500..2000))
                    ..Duration::from_micros(sim_random_range(2000..10000)),
            ),

            // Low fault probabilities for chaos testing (0.001% to 0.1%)
            read_corruption_probability: f64::from(sim_random_range(0..100)) / 100_000.0,
            write_corruption_probability: f64::from(sim_random_range(0..100)) / 100_000.0,
            read_eio_probability: f64::from(sim_random_range(0..100)) / 100_000.0,
            write_eio_probability: f64::from(sim_random_range(0..100)) / 100_000.0,
            clean_crash_probability: 0.1,
            correlated_rollback_probability: 0.25,
            correlated_rollback_max_run: 8,
            crash_lost_probability: f64::from(sim_random_range(0..1000)) / 10_000.0,
            crash_latent_fault_probability: f64::from(sim_random_range(0..500)) / 10_000.0,
            shorn_write_probability: 0.0,
            length_survives_crash_probability: 0.5,
            garbage_fill_probability: 0.5,
            barrier_violation_probability: 0.0,
            misdirect_write_probability: f64::from(sim_random_range(0..10)) / 100_000.0,
            misdirect_read_probability: f64::from(sim_random_range(0..10)) / 100_000.0,
            phantom_write_probability: f64::from(sim_random_range(0..20)) / 100_000.0,
            sync_failure_probability: f64::from(sim_random_range(0..50)) / 100_000.0,
            // A missing `sync_dir` is caught only when a crash loses the
            // entry often: 30% to 70% per unsynced entry (one coin per
            // rename unit), like an unsynced sector's rollback.
            unsynced_dir_entry_loss_probability: f64::from(sim_random_range(30..70)) / 100.0,
            direct_io_alignment: 4096,
            direct_io_supported: true,
            short_transfer_probability: f64::from(sim_random_range(0..200)) / 100_000.0,

            // Low-rate disk-degradation episodes (drawn after the faults so the
            // existing per-field RNG sub-sequence is unchanged).
            disk_stall_probability: f64::from(sim_random_range(0..100)) / 100_000.0,
            disk_stall_duration: Duration::from_millis(sim_random_range(50..500)),
            disk_throttle_probability: f64::from(sim_random_range(0..100)) / 100_000.0,
            disk_throttle_duration: Duration::from_millis(sim_random_range(500..5000)),
            disk_throttle_iops_multiplier: f64::from(sim_random_range(2..20)),
            disk_throttle_bandwidth_multiplier: f64::from(sim_random_range(2..20)),

            // Disk failure: 0 to 0.01% per operation, drawn last so every field
            // above keeps its per-seed value.
            disk_failure_probability: f64::from(sim_random_range(0..10)) / 100_000.0,

            // A dropped mutation never reaches the device 0% to 50% of the
            // time: a rate per drop, not per operation, so it is high enough
            // for both outcomes to show up in a run. Drawn last.
            dropped_mutation_discard_probability: f64::from(sim_random_range(0..50)) / 100.0,

            // fsyncgate: 0% to 0.05% per write, drawn last so every field above
            // keeps its per-seed value. The silent variant stays opt-in.
            writeback_error_probability: f64::from(sim_random_range(0..50)) / 100_000.0,
            writeback_error_revert_probability: f64::from(sim_random_range(0..101)) / 100.0,
            writeback_error_reporting: WritebackErrorReporting::REPORTING
                [sim_random_range(0..WritebackErrorReporting::REPORTING.len())],

            // Namespace latency, drawn last so every field above keeps its
            // per-seed value.
            namespace_latency: random_latency_for_seed(
                Duration::from_micros(sim_random_range(100..500))
                    ..Duration::from_micros(sim_random_range(500..3000)),
            ),

            // 0% to 0.1% per read, drawn last so every field above keeps its
            // per-seed value.
            wrong_read_probability: f64::from(sim_random_range(0..100)) / 100_000.0,
        }
    }

    /// Create a swarm-testing storage configuration for seed-based testing.
    ///
    /// Starts from [`random_for_seed`](Self::random_for_seed), then disables each
    /// fault family with ~50% probability (drawn from the simulation stream).
    /// This implements *swarm testing* (Groce et al., ISSTA 2012): each
    /// seed exercises a random *subset* of storage fault families — including the
    /// all-off subset — instead of every family being slightly on at once (which
    /// lets families crowd each other out, the passive-suppression anti-pattern).
    #[must_use]
    pub fn swarm_for_seed() -> Self {
        let mut config = Self::random_for_seed();
        config.apply_swarm_mask();
        config
    }

    /// Disable each fault family with ~50% probability using the simulation
    /// stream (see [`swarm_for_seed`](Self::swarm_for_seed)).
    ///
    /// Draws exactly seventeen `sim_random_bool` values, one per family, so the
    /// call sequence is fixed and reproducible per seed. Performance
    /// parameters (IOPS, bandwidth, latencies) stay as sampled — only the fault
    /// families are masked.
    fn apply_swarm_mask(&mut self) {
        if !sim_random_bool(0.5) {
            self.read_corruption_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.write_corruption_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.crash_lost_probability = 0.0;
            self.crash_latent_fault_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.misdirect_read_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.misdirect_write_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.phantom_write_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.sync_failure_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.disk_stall_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.disk_throttle_probability = 0.0;
        }
        // Appended last: keeps the nine draws above stable across seeds.
        if !sim_random_bool(0.5) {
            self.disk_failure_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.short_transfer_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.unsynced_dir_entry_loss_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.read_eio_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.write_eio_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.dropped_mutation_discard_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.writeback_error_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.wrong_read_probability = 0.0;
        }
    }

    /// Spike selected disk knob *magnitudes* under buggify (FDB's
    /// `if (randomize && BUGGIFY) KNOB = random(lo, hi)`).
    ///
    /// Composes on top of [`random_for_seed`](Self::random_for_seed) /
    /// [`swarm_for_seed`](Self::swarm_for_seed): each knob keeps its sampled value
    /// unless its own [`buggify_knob!`](crate::buggify_knob) call site fires for the
    /// seed. Demonstrates both throttling *down* (IOPS/bandwidth → extreme-slow
    /// disk) and spiking a fault rate *up*. A representative subset — extend by
    /// adding more `buggify_knob!` lines.
    pub fn apply_buggify_knobs(&mut self) {
        self.iops = crate::buggify_knob!(self.iops, 100..5_000);
        self.bandwidth = crate::buggify_knob!(self.bandwidth, 1_000_000..20_000_000);
        self.sync_failure_probability =
            crate::buggify_knob!(self.sync_failure_probability, 0.05..0.2);
        // The Linux writeback error, where a retried fsync reports success
        // for lost data, is spiked too, so the sweep does not reward "retry
        // fsync on error". It stays off when the swarm turned it off.
        if self.writeback_error_probability > 0.0 {
            self.writeback_error_probability =
                crate::buggify_knob!(self.writeback_error_probability, 0.01..0.05);
        }
        self.disk_stall_probability = crate::buggify_knob!(self.disk_stall_probability, 0.1..0.5);
        self.disk_stall_duration = crate::buggify_knob!(
            self.disk_stall_duration,
            Duration::from_millis(100)..Duration::from_millis(500)
        );
        self.disk_throttle_probability =
            crate::buggify_knob!(self.disk_throttle_probability, 0.1..0.5);
        self.disk_throttle_duration = crate::buggify_knob!(
            self.disk_throttle_duration,
            Duration::from_secs(1)..Duration::from_secs(5)
        );
        // A failed disk is bounded by count (one at a time), not by rate, so a
        // spiked rate only moves the failure earlier in the run.
        self.disk_failure_probability =
            crate::buggify_knob!(self.disk_failure_probability, 0.001..0.01);
    }

    /// Turn every storage fault family off, leaving disk performance alone.
    ///
    /// This is the storage half of the recovery-mode transition
    /// ([`SimWorld::enter_recovery_mode`](crate::SimWorld::enter_recovery_mode)):
    /// after this call no operation samples a read/write/sync/crash fault, no
    /// write is misdirected or turned into a phantom, no new disk stall or
    /// throttle episode is entered, and no disk fails. It consumes no
    /// randomness.
    ///
    /// It only stops *new* faults. Sectors already corrupted stay corrupted,
    /// bytes already lost stay lost, misdirected and phantom writes already
    /// applied are not undone, an episode already in force runs to its
    /// expiry, and a disk that already failed stays failed until its process
    /// is crashed or wiped.
    ///
    /// IOPS, bandwidth, and the read/write/sync latency distributions are
    /// untouched — they are the disk's normal characteristics. So are the
    /// throttle multipliers, which an episode still ticking down needs in order
    /// to keep behaving the way it did before the cutoff.
    ///
    /// A dropped mutation always lands after this call: discarding one is a
    /// fault, landing it is what the device does.
    pub fn disable_fault_injection(&mut self) {
        self.read_corruption_probability = 0.0;
        self.write_corruption_probability = 0.0;
        self.barrier_violation_probability = 0.0;
        self.read_eio_probability = 0.0;
        self.write_eio_probability = 0.0;
        self.misdirect_write_probability = 0.0;
        self.misdirect_read_probability = 0.0;
        self.wrong_read_probability = 0.0;
        self.phantom_write_probability = 0.0;
        self.sync_failure_probability = 0.0;
        self.writeback_error_probability = 0.0;
        self.short_transfer_probability = 0.0;
        self.unsynced_dir_entry_loss_probability = 0.0;
        self.disk_stall_probability = 0.0;
        self.disk_throttle_probability = 0.0;
        self.disk_failure_probability = 0.0;
        self.dropped_mutation_discard_probability = 0.0;
    }

    /// Take back from `from` every fault probability that
    /// [`disable_fault_injection`](Self::disable_fault_injection) turns off,
    /// and nothing else: the performance knobs stay this configuration's.
    /// The two lists are the same fields.
    pub(crate) fn restore_fault_injection(&mut self, from: &Self) {
        self.read_corruption_probability = from.read_corruption_probability;
        self.write_corruption_probability = from.write_corruption_probability;
        self.barrier_violation_probability = from.barrier_violation_probability;
        self.read_eio_probability = from.read_eio_probability;
        self.write_eio_probability = from.write_eio_probability;
        self.misdirect_write_probability = from.misdirect_write_probability;
        self.misdirect_read_probability = from.misdirect_read_probability;
        self.wrong_read_probability = from.wrong_read_probability;
        self.phantom_write_probability = from.phantom_write_probability;
        self.sync_failure_probability = from.sync_failure_probability;
        self.writeback_error_probability = from.writeback_error_probability;
        self.short_transfer_probability = from.short_transfer_probability;
        self.unsynced_dir_entry_loss_probability = from.unsynced_dir_entry_loss_probability;
        self.disk_stall_probability = from.disk_stall_probability;
        self.disk_throttle_probability = from.disk_throttle_probability;
        self.disk_failure_probability = from.disk_failure_probability;
        self.dropped_mutation_discard_probability = from.dropped_mutation_discard_probability;
    }

    /// Create a configuration optimized for fast local testing.
    ///
    /// Minimal latencies and no fault injection for predictable,
    /// fast test execution.
    #[must_use]
    pub fn fast_local() -> Self {
        let one_us = Duration::from_micros(1);
        let uniform = LatencyDistribution::Uniform {
            start: one_us,
            end: one_us,
        };
        Self {
            iops: 1_000_000,          // Very high IOPS
            bandwidth: 1_000_000_000, // 1 GB/s
            read_latency: uniform.clone(),
            write_latency: uniform.clone(),
            sync_latency: uniform.clone(),
            namespace_latency: uniform,

            // All faults disabled
            read_corruption_probability: 0.0,
            write_corruption_probability: 0.0,
            misdirect_write_probability: 0.0,
            misdirect_read_probability: 0.0,
            wrong_read_probability: 0.0,
            phantom_write_probability: 0.0,
            sync_failure_probability: 0.0,
            writeback_error_probability: 0.0,
            writeback_error_revert_probability: 0.0,
            writeback_error_reporting: WritebackErrorReporting::Errseq,
            unsynced_dir_entry_loss_probability: 0.0,
            direct_io_alignment: 4096,
            direct_io_supported: true,
            short_transfer_probability: 0.0,
            read_eio_probability: 0.0,
            write_eio_probability: 0.0,

            // Crashes still resolve unsynced writes, but never damage a
            // sector: it lands old or new and nothing else.
            clean_crash_probability: 0.1,
            correlated_rollback_probability: 0.25,
            correlated_rollback_max_run: 8,
            crash_lost_probability: 0.0,
            crash_latent_fault_probability: 0.0,
            shorn_write_probability: 0.0,
            length_survives_crash_probability: 0.5,
            garbage_fill_probability: 1.0,
            barrier_violation_probability: 0.0,

            // Disk degradation disabled (no-op multipliers)
            disk_stall_probability: 0.0,
            disk_stall_duration: Duration::ZERO,
            disk_throttle_probability: 0.0,
            disk_throttle_duration: Duration::ZERO,
            disk_throttle_iops_multiplier: 1.0,
            disk_throttle_bandwidth_multiplier: 1.0,

            // Disk failure disabled
            disk_failure_probability: 0.0,

            // Every dropped mutation lands
            dropped_mutation_discard_probability: 0.0,
        }
    }
}

#[cfg(test)]
mod swarm_tests {
    use super::{StorageConfiguration, StorageFault, StorageFaultMask};
    use crate::sim::rng::{reset_sim_rng, set_sim_seed};

    /// The on/off state of each swarmed fault family, in mask order.
    fn enabled_families(config: &StorageConfiguration) -> [bool; FAMILY_COUNT as usize] {
        [
            config.read_corruption_probability > 0.0,
            config.write_corruption_probability > 0.0,
            config.crash_lost_probability > 0.0 || config.crash_latent_fault_probability > 0.0,
            config.misdirect_read_probability > 0.0,
            config.misdirect_write_probability > 0.0,
            config.phantom_write_probability > 0.0,
            config.sync_failure_probability > 0.0,
            config.disk_stall_probability > 0.0,
            config.disk_throttle_probability > 0.0,
            config.disk_failure_probability > 0.0,
            config.short_transfer_probability > 0.0,
            config.unsynced_dir_entry_loss_probability > 0.0,
            config.read_eio_probability > 0.0,
            config.write_eio_probability > 0.0,
            config.dropped_mutation_discard_probability > 0.0,
            config.writeback_error_probability > 0.0,
            config.wrong_read_probability > 0.0,
        ]
    }

    /// How many seeds the reachability tests scan.
    ///
    /// The all-off subset needs every family's coin to come up off at once, so
    /// the seeds needed grow as `2^families`. Scale the scan with the family
    /// count rather than pinning a number that silently stops covering the
    /// case as families are added.
    const REACHABILITY_SEEDS: u64 = 1 << (FAMILY_COUNT + 3);

    /// Number of fault families the swarm mask covers.
    const FAMILY_COUNT: u32 = 17;

    /// Build a swarm config the way the runner does: the stream seeded per iteration.
    fn swarm_for(seed: u64) -> StorageConfiguration {
        reset_sim_rng();
        set_sim_seed(seed);
        StorageConfiguration::swarm_for_seed()
    }

    #[test]
    fn swarm_subset_is_deterministic_per_seed() {
        for seed in [0_u64, 1, 42, 12_345] {
            let first = enabled_families(&swarm_for(seed));
            let second = enabled_families(&swarm_for(seed));
            assert_eq!(
                first, second,
                "swarm subset must be reproducible for seed {seed}"
            );
        }
    }

    #[test]
    fn swarm_reaches_all_off_and_mixed_subsets() {
        let mut saw_all_off = false;
        let mut saw_mixed = false;

        for seed in 0..REACHABILITY_SEEDS {
            let families = enabled_families(&swarm_for(seed));
            let on = families.iter().filter(|&&e| e).count();
            if on == 0 {
                saw_all_off = true;
            }
            if on > 0 && on < families.len() {
                saw_mixed = true;
            }
            if saw_all_off && saw_mixed {
                break;
            }
        }

        assert!(
            saw_all_off,
            "no seed below {REACHABILITY_SEEDS} produced the all-off subset"
        );
        assert!(
            saw_mixed,
            "no seed below {REACHABILITY_SEEDS} produced a mixed subset"
        );
    }

    #[test]
    fn swarm_all_off_seed_has_zero_fault_probabilities() {
        // Find a seed whose subset is entirely off, then assert every family is inert.
        let seed = (0..REACHABILITY_SEEDS)
            .find(|&s| enabled_families(&swarm_for(s)).iter().all(|&e| !e))
            .expect("expected an all-off seed within the scanned range");

        let config = swarm_for(seed);
        assert_zero(config.read_corruption_probability);
        assert_zero(config.write_corruption_probability);
        assert_zero(config.crash_lost_probability);
        assert_zero(config.crash_latent_fault_probability);
        assert_zero(config.misdirect_read_probability);
        assert_zero(config.wrong_read_probability);
        assert_zero(config.misdirect_write_probability);
        assert_zero(config.phantom_write_probability);
        assert_zero(config.sync_failure_probability);
        assert_zero(config.disk_stall_probability);
        assert_zero(config.disk_throttle_probability);
        assert_zero(config.disk_failure_probability);
        assert_zero(config.short_transfer_probability);
        assert_zero(config.unsynced_dir_entry_loss_probability);
        assert_zero(config.read_eio_probability);
        assert_zero(config.write_eio_probability);
        assert_zero(config.dropped_mutation_discard_probability);
    }

    #[test]
    fn a_storage_fault_mask_zeroes_only_the_families_it_removes() {
        let mut config = StorageConfiguration {
            disk_failure_probability: 1.0,
            write_corruption_probability: 0.5,
            sync_failure_probability: 0.25,
            ..StorageConfiguration::fast_local()
        };
        StorageFaultMask::all()
            .without(StorageFault::DiskFailure)
            .apply_to(&mut config);
        assert_zero(config.disk_failure_probability);
        assert_eq!(
            config.write_corruption_probability.to_bits(),
            0.5_f64.to_bits()
        );
        assert_eq!(
            config.sync_failure_probability.to_bits(),
            0.25_f64.to_bits()
        );
        config.dropped_mutation_discard_probability = 0.5;
        StorageFaultMask::all()
            .without(StorageFault::DroppedMutationDiscard)
            .apply_to(&mut config);
        assert_zero(config.dropped_mutation_discard_probability);
        StorageFaultMask::none().apply_to(&mut config);
        assert_zero(config.write_corruption_probability);
        assert_zero(config.sync_failure_probability);
        assert!(
            StorageFaultMask::none()
                .with(StorageFault::ReadEio)
                .contains(StorageFault::ReadEio)
        );
        // The two EIO halves are separate families: masking one keeps the
        // other.
        let mut config = StorageConfiguration {
            read_eio_probability: 0.5,
            write_eio_probability: 0.5,
            ..StorageConfiguration::fast_local()
        };
        StorageFaultMask::all()
            .without(StorageFault::ReadEio)
            .apply_to(&mut config);
        assert_zero(config.read_eio_probability);
        assert_eq!(config.write_eio_probability.to_bits(), 0.5_f64.to_bits());
        assert!(!StorageFaultMask::of(&config).names().contains("read_eio"));
        assert!(StorageFaultMask::of(&config).contains(StorageFault::WriteEio));
    }

    #[test]
    fn restore_fault_injection_gives_back_every_family_that_disable_turns_off() {
        let mut faulty = StorageConfiguration::fast_local();
        faulty.read_corruption_probability = 0.5;
        faulty.write_corruption_probability = 0.5;
        faulty.barrier_violation_probability = 0.5;
        faulty.read_eio_probability = 0.5;
        faulty.write_eio_probability = 0.5;
        faulty.misdirect_write_probability = 0.5;
        faulty.misdirect_read_probability = 0.5;
        faulty.wrong_read_probability = 0.5;
        faulty.phantom_write_probability = 0.5;
        faulty.sync_failure_probability = 0.5;
        faulty.writeback_error_probability = 0.5;
        faulty.short_transfer_probability = 0.5;
        faulty.unsynced_dir_entry_loss_probability = 0.5;
        faulty.disk_stall_probability = 0.5;
        faulty.disk_throttle_probability = 0.5;
        faulty.disk_failure_probability = 0.5;
        faulty.dropped_mutation_discard_probability = 0.5;
        let mut quiet = faulty.clone();
        quiet.disable_fault_injection();
        quiet.iops = 7;
        quiet.restore_fault_injection(&faulty);
        assert!(
            (quiet.read_corruption_probability - 0.5).abs() < f64::EPSILON,
            "read_corruption_probability"
        );
        assert!(
            (quiet.write_corruption_probability - 0.5).abs() < f64::EPSILON,
            "write_corruption_probability"
        );
        assert!(
            (quiet.barrier_violation_probability - 0.5).abs() < f64::EPSILON,
            "barrier_violation_probability"
        );
        assert!(
            (quiet.read_eio_probability - 0.5).abs() < f64::EPSILON,
            "read_eio_probability"
        );
        assert!(
            (quiet.write_eio_probability - 0.5).abs() < f64::EPSILON,
            "write_eio_probability"
        );
        assert!(
            (quiet.misdirect_write_probability - 0.5).abs() < f64::EPSILON,
            "misdirect_write_probability"
        );
        assert!(
            (quiet.misdirect_read_probability - 0.5).abs() < f64::EPSILON,
            "misdirect_read_probability"
        );
        assert!(
            (quiet.wrong_read_probability - 0.5).abs() < f64::EPSILON,
            "wrong_read_probability"
        );
        assert!(
            (quiet.phantom_write_probability - 0.5).abs() < f64::EPSILON,
            "phantom_write_probability"
        );
        assert!(
            (quiet.sync_failure_probability - 0.5).abs() < f64::EPSILON,
            "sync_failure_probability"
        );
        assert!(
            (quiet.writeback_error_probability - 0.5).abs() < f64::EPSILON,
            "writeback_error_probability"
        );
        assert!(
            (quiet.short_transfer_probability - 0.5).abs() < f64::EPSILON,
            "short_transfer_probability"
        );
        assert!(
            (quiet.unsynced_dir_entry_loss_probability - 0.5).abs() < f64::EPSILON,
            "unsynced_dir_entry_loss_probability"
        );
        assert!(
            (quiet.disk_stall_probability - 0.5).abs() < f64::EPSILON,
            "disk_stall_probability"
        );
        assert!(
            (quiet.disk_throttle_probability - 0.5).abs() < f64::EPSILON,
            "disk_throttle_probability"
        );
        assert!(
            (quiet.disk_failure_probability - 0.5).abs() < f64::EPSILON,
            "disk_failure_probability"
        );
        assert!(
            (quiet.dropped_mutation_discard_probability - 0.5).abs() < f64::EPSILON,
            "dropped_mutation_discard_probability"
        );
        assert_eq!(quiet.iops, 7, "a performance knob stays");
    }

    #[test]
    fn disable_fault_injection_turns_off_the_disk_failure_family() {
        let mut config = StorageConfiguration {
            disk_failure_probability: 1.0,
            ..StorageConfiguration::fast_local()
        };
        config.disable_fault_injection();
        assert_zero(config.disk_failure_probability);
    }

    /// Assert an f64 is exactly `+0.0` (bit-exact, avoiding the float-cmp lint).
    fn assert_zero(value: f64) {
        assert_eq!(
            value.to_bits(),
            0.0_f64.to_bits(),
            "expected 0.0, got {value}"
        );
    }

    /// The families of a sampled profile after a mask are within the mask.
    #[test]
    fn the_families_of_a_masked_profile_stay_within_the_mask() {
        for seed in 0..64 {
            let mut config = swarm_for(seed);
            let mask = StorageFaultMask::all().without(StorageFault::CrashDamage);
            mask.apply_to(&mut config);
            let on = StorageFaultMask::of(&config);
            assert!(!on.contains(StorageFault::CrashDamage));
            assert!(!on.names().contains("crash_damage"));
        }
        assert_eq!(
            StorageFaultMask::none()
                .with(StorageFault::ReadEio)
                .with(StorageFault::WriteEio)
                .names(),
            "read_eio,write_eio"
        );
    }
}

#[cfg(test)]
mod buggify_knob_tests {
    use super::StorageConfiguration;
    use crate::chaos::{buggify_init, buggify_reset};
    use crate::sim::rng::{reset_sim_rng, set_sim_seed};

    /// Sample the buggify-spiked knobs the way the runner does: seed the
    /// stream and enable buggify before perturbing. Returns the spiked knobs
    /// (f64/`Duration` knobs as bits/nanos for exact comparison).
    fn buggified_knobs(seed: u64) -> [u64; 5] {
        reset_sim_rng();
        set_sim_seed(seed);
        buggify_init(0.8);
        let mut config = StorageConfiguration::swarm_for_seed();
        config.apply_buggify_knobs();
        buggify_reset();
        [
            config.iops,
            config.bandwidth,
            config.sync_failure_probability.to_bits(),
            config.disk_stall_probability.to_bits(),
            u64::try_from(config.disk_throttle_duration.as_nanos()).unwrap_or(u64::MAX),
        ]
    }

    #[test]
    fn buggify_knobs_deterministic_per_seed() {
        for seed in [0_u64, 1, 42, 12_345] {
            assert_eq!(
                buggified_knobs(seed),
                buggified_knobs(seed),
                "buggify knob spikes must be reproducible for seed {seed}"
            );
        }
    }

    #[test]
    fn buggify_knobs_vary_across_seeds() {
        let distinct: std::collections::BTreeSet<_> = (0..50_u64).map(buggified_knobs).collect();
        assert!(
            distinct.len() > 1,
            "buggify knob spikes should vary across seeds"
        );
    }
}

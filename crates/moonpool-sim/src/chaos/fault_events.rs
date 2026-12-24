//! Simulator-emitted fault events for the timeline.
//!
//! When faults are injected (network partitions, process reboots, storage corruption, etc.),
//! the simulation engine records [`SimFaultEvent`]s and the runner drains them into the
//! captured timeline under the [`SIM_FAULT_EVENT_NAME`] event name, with a `kind` field
//! identifying the fault variant and the payload flattened into fields.
//! Invariants can read these to correlate application behavior with infrastructure faults.
//!
//! # Usage
//!
//! ```rust
//! use std::cell::Cell;
//! use moonpool_sim::{Invariant, SIM_FAULT_EVENT_NAME, SimulationBuilder, TraceQuery};
//!
//! /// Counts force kills, to correlate them with application events.
//! #[derive(Default)]
//! struct KillCounter {
//!     cursor: Cell<usize>,
//!     kills: Cell<u64>,
//! }
//!
//! impl Invariant for KillCounter {
//!     fn name(&self) -> &str {
//!         "kill_counter"
//!     }
//!     fn observe(&self, q: &dyn TraceQuery, _sim_time_ms: u64) {
//!         for e in q.since(SIM_FAULT_EVENT_NAME, &self.cursor) {
//!             if e.str("kind") == Some("process_force_kill") {
//!                 self.kills.set(self.kills.get() + 1);
//!             }
//!         }
//!     }
//!     fn reset(&mut self) {
//!         *self = Self::default();
//!     }
//! }
//!
//! let _builder = SimulationBuilder::new().invariant(KillCounter::default());
//! ```

use std::collections::BTreeMap;

use serde::Serialize;

use crate::observability::FieldValue;
use crate::sim::ProcessKillKind;

/// Well-known event name for simulator-emitted fault events.
pub const SIM_FAULT_EVENT_NAME: &str = "sim_fault";

/// The `write_kind` of a [`SimFaultEvent::StorageWriteFault`] that found the
/// disk full (`ENOSPC`).
pub const WRITE_FULL: &str = "full";

/// Fault events automatically recorded by the simulator.
///
/// Invariants read these from the timeline via [`crate::TraceQuery`]:
/// `q.since(SIM_FAULT_EVENT_NAME, &cursor)`, matching on the `kind` field
/// (see [`SimFaultEvent::kind`]).
#[derive(Debug, Clone, Serialize)]
pub enum SimFaultEvent {
    // -- Process lifecycle --
    /// Process graceful shutdown initiated.
    ProcessGracefulShutdown {
        /// IP address of the process.
        ip: String,
        /// Grace period before force-kill, in milliseconds.
        grace_period_ms: u64,
    },
    /// Process task force-killed (grace period expired, or a crash reboot).
    ProcessForceKill {
        /// IP address of the process.
        ip: String,
        /// Why the process was killed.
        cause: ProcessKillKind,
    },
    /// A process paused: none of its tasks runs for `duration_ms`, and it
    /// keeps its memory and disk.
    ProcessPause {
        /// IP address of the process.
        ip: String,
        /// How long the pause lasts, in milliseconds.
        duration_ms: u64,
    },
    /// The wall clock of a machine was stepped (NTP, an operator): its
    /// `wall_clock()` jumps by `delta_ms`, forward or back. Its monotonic
    /// clocks do not move.
    WallClockStep {
        /// IP address of the machine.
        ip: String,
        /// The step, in milliseconds: positive forward, negative back.
        delta_ms: i64,
        /// Whether the step sets the clock right again (recovery mode).
        correction: bool,
    },
    /// Process restarted after recovery delay.
    ProcessRestart {
        /// IP address of the process.
        ip: String,
    },
    /// A process spawned mid-run booted.
    ProcessSpawn {
        /// IP address of the process.
        ip: String,
        /// Its process group.
        group: String,
    },
    /// A process's `run` returned (or panicked) by itself: its boot ended
    /// with no kill. Not a fault; the fault census leaves it out.
    ProcessExit {
        /// IP address of the process.
        ip: String,
    },
    /// A process was retired mid-run: killed, never restarted.
    ProcessRetire {
        /// IP address of the process.
        ip: String,
    },

    // -- Network --
    /// Directed network partition edge created between two IPs.
    PartitionCreated {
        /// Source IP.
        from: String,
        /// Destination IP.
        to: String,
    },
    /// Network partition healed between two IPs.
    PartitionHealed {
        /// Source IP.
        from: String,
        /// Destination IP.
        to: String,
    },
    /// Send partition created (blocks outgoing from an IP).
    SendPartitionCreated {
        /// The partitioned IP.
        ip: String,
    },
    /// Receive partition created (blocks incoming to an IP).
    RecvPartitionCreated {
        /// The partitioned IP.
        ip: String,
    },
    /// Send partition healed (outgoing traffic from an IP flows again).
    SendPartitionHealed {
        /// The restored IP.
        ip: String,
    },
    /// Receive partition healed (incoming traffic to an IP flows again).
    RecvPartitionHealed {
        /// The restored IP.
        ip: String,
    },
    /// Every connection of one IP clogged by chaos (FDB `clogInterface`):
    /// its sends, its receives, or both are held until the clog clears.
    InterfaceClogged {
        /// The clogged IP.
        ip: String,
        /// `"send"`, `"recv"` or `"both"`.
        direction: String,
        /// How long the clog holds, in milliseconds.
        duration_ms: u64,
    },
    /// Connection randomly closed by chaos.
    RandomClose {
        /// The connection that was closed.
        connection_id: u64,
    },
    /// A connection was black-holed: the named sends vanish from now on.
    BlackHole {
        /// The connection whose I/O drew the fault.
        connection_id: u64,
        /// Which sends vanish: `"send"` (this endpoint's), `"recv"` (the
        /// peer's, so this endpoint receives nothing), or `"both"`.
        direction: String,
    },
    /// Bit flip corruption injected during data delivery.
    BitFlip {
        /// The connection carrying corrupted data.
        connection_id: u64,
        /// Number of bits flipped.
        flip_count: usize,
    },
    /// A UDP datagram was lost by chaos.
    DatagramLost {
        /// The address it left from.
        from: String,
        /// The address it was for.
        to: String,
    },
    /// The network carried a datagram twice: it arrives, and a second copy of
    /// it arrives later.
    DatagramDuplicated {
        /// The address it left from.
        from: String,
        /// The address it was for.
        to: String,
    },
    /// The network let a datagram fall behind: it arrives late, and those sent
    /// after it do not wait for it.
    DatagramReordered {
        /// The address it left from.
        from: String,
        /// The address it was for.
        to: String,
    },
    /// Bit flip corruption injected in a UDP datagram.
    DatagramCorrupted {
        /// The address it left from.
        from: String,
        /// The address it was for.
        to: String,
        /// Number of bits flipped.
        flip_count: usize,
    },

    // -- Storage --
    /// Read fault injected (sector marked as faulted).
    StorageReadFault {
        /// IP of the process owning the file.
        ip: String,
        /// File identifier.
        file_id: u64,
        /// What struck the read: "eio", "corruption", "misdirected", or
        /// "corruption+misdirected". (Named `read_kind` to avoid colliding
        /// with the timeline's variant-discriminator `kind` field.)
        read_kind: String,
    },
    /// Write fault injected (phantom, misdirected, or corruption).
    StorageWriteFault {
        /// IP of the process owning the file.
        ip: String,
        /// File identifier.
        file_id: u64,
        /// Kind of write fault: "eio", "phantom", "misdirected", "corruption",
        /// "corruption+misdirected",
        /// "full" (a growth refused with `ENOSPC`), `"short_full"` (a write
        /// that took the last space of the disk and moved only the part
        /// that fits), or "writeback" (the
        /// background writeback after the write failed, fsyncgate).
        /// (Named `write_kind` to avoid colliding with the timeline's
        /// variant-discriminator `kind` field.)
        write_kind: String,
    },
    /// Sync failure injected.
    StorageSyncFault {
        /// IP of the process owning the file.
        ip: String,
        /// File identifier.
        file_id: u64,
    },
    /// A process's disk failed: every later I/O on it parks forever.
    StorageDiskFailure {
        /// IP of the process whose disk failed.
        ip: String,
    },
    /// Storage crash simulated for a process.
    StorageCrash {
        /// IP of the crashed process.
        ip: String,
    },
    /// What one storage crash did to one file: the fate of each sector that
    /// was written and not synced. Read-only: it reports the crash model's
    /// resolution and draws nothing. Each list is the sector indexes, comma
    /// separated, empty when none.
    StorageCrashSectors {
        /// IP of the crashed process.
        ip: String,
        /// Path of the file.
        path: String,
        /// Sectors that went back to their last durable contents.
        kept_old: String,
        /// Sectors whose unsynced write survived, those of a clean crash
        /// included.
        kept_new: String,
        /// The crash was clean: every unsynced write survived.
        clean: bool,
        /// Sectors that went back to never-written (the fill pattern).
        lost: String,
        /// Sectors that read corrupt bytes after the crash.
        latent: String,
        /// Sectors with a mix of old and new bytes.
        shorn: String,
        /// Sectors that a sync reported durable and the crash lost anyway
        /// (only with the barrier-violation family armed).
        lost_synced: String,
        /// The unsynced length change of the file went back.
        length_reverted: bool,
    },
    /// The fault families a seed has on, recorded once at the start of a
    /// run with network or storage chaos. Read-only: it reports the seed's
    /// sampled profile (after `ChaosMode::Swarm` and the caller's masks) and
    /// draws nothing. Each list is family names, comma separated, in mask
    /// order (`NetworkFault::name`, `StorageFault::name`). The families that
    /// strike datagrams only come in a second record, with the first datagram.
    ChaosFamilies {
        /// The network fault families that can fire in this run.
        network: String,
        /// The storage fault families that can fire in this run.
        storage: String,
    },
    /// All storage wiped for a process (`CrashAndWipe` reboot).
    StorageWipe {
        /// IP of the wiped process.
        ip: String,
    },
    /// A read or write moved fewer bytes than it asked for.
    StorageShortTransfer {
        /// IP of the process owning the file.
        ip: String,
        /// The bytes the call asked for.
        requested: u64,
        /// The bytes it moved.
        moved: u64,
    },
    /// A crash lost a directory entry that no directory sync covered.
    StorageDirEntryLost {
        /// IP of the process owning the directory.
        ip: String,
        /// The lost entry.
        path: String,
    },
    /// A dropped write, sync or `set_len` future never reached the device.
    StorageMutationDiscarded {
        /// IP of the process owning the file.
        ip: String,
        /// File identifier.
        file_id: u64,
    },
    /// A disk entered a stall episode: its operations wait until it ends.
    DiskStall {
        /// IP of the machine whose disk stalls.
        ip: String,
        /// How long the episode lasts, in milliseconds.
        duration_ms: u64,
    },
    /// A disk entered a throttle episode: its IOPS and bandwidth drop.
    DiskThrottle {
        /// IP of the machine whose disk is throttled.
        ip: String,
        /// How long the episode lasts, in milliseconds.
        duration_ms: u64,
    },
    // -- Connections, machines and regimes --
    /// A connect failed at once (`ConnectionRefused` or `HostUnreachable`).
    ConnectFailed {
        /// IP of the process that connected.
        from: String,
        /// The address the connect was for.
        to: String,
        /// The error kind, as `io::ErrorKind` debug text.
        error: String,
    },
    /// A connect hangs like an unanswered SYN, then fails with `TimedOut`.
    ConnectHang {
        /// IP of the process that connected.
        from: String,
        /// The address the connect was for.
        to: String,
    },
    /// A machine's slowness changed (a gray failure starts or ends, or a
    /// fault injector set it): each factor multiplies that resource's costs,
    /// 1 is healthy.
    SlownessChanged {
        /// IP of the machine.
        ip: String,
        /// CPU factor.
        cpu: u32,
        /// Disk latency factor.
        disk: u32,
        /// Network latency factor.
        network: u32,
    },
    /// The seed-level chaos regimes a run has on, recorded once when its
    /// fault injectors are built: the CPU model, per-process clocks, each
    /// gray failure with its kinds, and the attrition and outage regimes.
    /// Read-only, it draws nothing. A comma separated list.
    ChaosRegimes {
        /// The regimes, comma separated, in draw order.
        regimes: String,
    },
}

impl SimFaultEvent {
    /// Stable `snake_case` identifier for this fault variant, stored in the
    /// timeline event's `kind` field.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ProcessGracefulShutdown { .. } => "process_graceful_shutdown",
            Self::ProcessForceKill { .. } => "process_force_kill",
            Self::ProcessPause { .. } => "process_pause",
            Self::WallClockStep { .. } => "wall_clock_step",
            Self::ProcessRestart { .. } => "process_restart",
            Self::ProcessSpawn { .. } => "process_spawn",
            Self::ProcessExit { .. } => "process_exit",
            Self::ProcessRetire { .. } => "process_retire",
            Self::PartitionCreated { .. } => "partition_created",
            Self::PartitionHealed { .. } => "partition_healed",
            Self::SendPartitionCreated { .. } => "send_partition_created",
            Self::RecvPartitionCreated { .. } => "recv_partition_created",
            Self::SendPartitionHealed { .. } => "send_partition_healed",
            Self::RecvPartitionHealed { .. } => "recv_partition_healed",
            Self::InterfaceClogged { .. } => "interface_clogged",
            Self::RandomClose { .. } => "random_close",
            Self::BlackHole { .. } => "black_hole",
            Self::BitFlip { .. } => "bit_flip",
            Self::DatagramLost { .. } => "datagram_lost",
            Self::DatagramDuplicated { .. } => "datagram_duplicated",
            Self::DatagramReordered { .. } => "datagram_reordered",
            Self::DatagramCorrupted { .. } => "datagram_corrupted",
            Self::StorageReadFault { .. } => "storage_read_fault",
            Self::StorageWriteFault { .. } => "storage_write_fault",
            Self::StorageSyncFault { .. } => "storage_sync_fault",
            Self::StorageDiskFailure { .. } => "storage_disk_failure",
            Self::StorageCrash { .. } => "storage_crash",
            Self::StorageCrashSectors { .. } => "storage_crash_sectors",
            Self::StorageWipe { .. } => "storage_wipe",
            Self::ChaosFamilies { .. } => "chaos_families",
            Self::StorageShortTransfer { .. } => "storage_short_transfer",
            Self::StorageDirEntryLost { .. } => "storage_dir_entry_lost",
            Self::StorageMutationDiscarded { .. } => "storage_mutation_discarded",
            Self::DiskStall { .. } => "disk_stall",
            Self::DiskThrottle { .. } => "disk_throttle",
            Self::ConnectFailed { .. } => "connect_failed",
            Self::ConnectHang { .. } => "connect_hang",
            Self::SlownessChanged { .. } => "slowness_changed",
            Self::ChaosRegimes { .. } => "chaos_regimes",
        }
    }

    /// Flatten this fault's payload into timeline fields.
    ///
    /// Serializes via serde's external tagging (`{"Variant": {fields}}`) and
    /// maps the inner object's scalars to [`FieldValue`]s. Returns an empty
    /// map if serialization fails (it cannot for these variants).
    pub(crate) fn to_fields(&self) -> BTreeMap<String, FieldValue> {
        let mut fields = BTreeMap::new();
        let Ok(serde_json::Value::Object(tagged)) = serde_json::to_value(self) else {
            return fields;
        };
        for payload in tagged.into_values() {
            let serde_json::Value::Object(entries) = payload else {
                continue;
            };
            for (key, value) in entries {
                let field = match value {
                    serde_json::Value::Bool(b) => FieldValue::Bool(b),
                    serde_json::Value::Number(n) => {
                        if let Some(u) = n.as_u64() {
                            FieldValue::U64(u)
                        } else if let Some(i) = n.as_i64() {
                            FieldValue::I64(i)
                        } else if let Some(f) = n.as_f64() {
                            FieldValue::F64(f)
                        } else {
                            continue;
                        }
                    }
                    serde_json::Value::String(s) => FieldValue::Str(s),
                    _ => continue,
                };
                fields.insert(key, field);
            }
        }
        fields
    }
}

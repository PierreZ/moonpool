//! State owned exclusively by the simulated storage engine.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    sync::Arc,
    time::Duration,
};

use moonpool_core::{IoConstraints, OpenOptions};

use super::OperationId;
use crate::storage::{
    DiskCapacity, FaultFocus, FileCrashReport, FileImage, StorageConfiguration, StorageFaultRecord,
    WritebackErrorReporting,
    faults::EligibilitySlot,
    replication::{LayoutIndex, ReplicationPlan},
};

/// Unique identifier for persistent simulated file contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(pub u64);

/// Unique identifier for one open simulated file handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HandleId(pub u64);

/// Kind of dynamic disk-degradation episode affecting a process disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskEpisodeKind {
    /// Disk is frozen until the episode expires.
    Stall,
    /// Effective IOPS and bandwidth are reduced.
    Throttle,
}

/// Active disk-degradation episode for a process disk.
#[derive(Debug, Clone, Copy)]
pub struct DiskDegradationState {
    /// Which kind of degradation is active.
    pub kind: DiskEpisodeKind,
    /// When the episode expires.
    pub expires_at: Duration,
}

#[derive(Debug)]
pub(crate) struct FileState {
    pub(crate) path: String,
    pub(crate) image: FileImage,
    pub(crate) owner_ip: IpAddr,
    pub(crate) writeback: WritebackErrors,
}

/// Writeback errors of one file, counted like the kernel's `errseq_t`.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct WritebackErrors {
    /// Writeback errors since the file was created.
    pub(crate) count: u64,
    /// `count` as of the last error any handle saw.
    pub(crate) reported: u64,
}

impl WritebackErrors {
    /// The `seen` mark of a handle opened now.
    pub(crate) fn seen_at_open(self, reporting: WritebackErrorReporting) -> u64 {
        match reporting {
            // An error nobody saw yet is visible to a new handle.
            WritebackErrorReporting::Errseq => self.reported,
            _ => self.count,
        }
    }

    /// Whether a sync on a handle with mark `seen` reports an error, and
    /// mark it seen.
    pub(crate) fn report(&mut self, seen: &mut u64, reporting: WritebackErrorReporting) -> bool {
        let unseen = match reporting {
            WritebackErrorReporting::Errseq | WritebackErrorReporting::OpenedBefore => {
                self.count > *seen
            }
            WritebackErrorReporting::FirstCaller => self.count > self.reported,
            WritebackErrorReporting::Silent => false,
        };
        if unseen {
            *seen = self.count;
            self.reported = self.count;
        }
        unseen
    }
}

#[derive(Debug)]
pub(crate) struct HandleState {
    pub(crate) file_id: FileId,
    pub(crate) options: OpenOptions,
    /// Alignment this handle enforces, fixed when the file was opened.
    pub(crate) constraints: IoConstraints,
    /// Whether the open actually got direct I/O.
    pub(crate) direct_io: bool,
    pub(crate) pending_ops: BTreeSet<OperationId>,
    pub(crate) is_closed: bool,
    /// The file's writeback error count this handle already saw.
    pub(crate) seen_writeback_errors: u64,
}

impl HandleState {
    pub(crate) fn new(
        file_id: FileId,
        options: OpenOptions,
        constraints: IoConstraints,
        direct_io: bool,
        seen_writeback_errors: u64,
    ) -> Self {
        Self {
            file_id,
            options,
            constraints,
            direct_io,
            pending_ops: BTreeSet::new(),
            is_closed: false,
            seen_writeback_errors,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingOpType {
    Read,
    Write,
    Sync,
    SetLen,
    Allocate,
}

impl PendingOpType {
    /// Whether the operation changes the file: a write, a sync, or a length
    /// change. Dropping its future does not undo it (see
    /// [`PendingStorageOp::detached`]); a dropped read is simply cancelled.
    pub(crate) fn is_mutation(self) -> bool {
        !matches!(self, Self::Read)
    }
}

/// One operation's place in its disk's queue, as `StorageEngine::enqueue` priced it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Queued {
    /// The process whose disk serves it.
    pub(crate) owner_ip: IpAddr,
    /// When it was issued, on the issuing process's clock.
    pub(crate) issued: Duration,
    /// The end of the stall it waited for (`issued` when none).
    pub(crate) stall_end: Duration,
    /// When the disk starts (or started) serving it.
    pub(crate) start: Duration,
    /// How long it occupies a healthy disk.
    pub(crate) service: Duration,
    /// Its latency after its service on a healthy disk.
    pub(crate) base: Duration,
    /// The disk slowness it is priced at.
    pub(crate) slow: u32,
    /// When it completes.
    pub(crate) at: Duration,
    /// It left the in-flight set (a cancel, a crash) before the disk
    /// finished serving it: it still holds the disk, but nothing waits for
    /// its completion.
    pub(crate) gone: bool,
}

impl Queued {
    /// When the disk finishes serving it.
    pub(crate) fn done(&self) -> Duration {
        self.start
            .saturating_add(self.service.saturating_mul(self.slow))
    }
}

#[derive(Debug)]
pub(crate) struct PendingStorageOp {
    pub(crate) handle_id: HandleId,
    pub(crate) file_id: FileId,
    pub(crate) op_type: PendingOpType,
    pub(crate) offset: u64,
    pub(crate) len: usize,
    pub(crate) data: Option<Vec<u8>>,
    /// The process whose disk serves the operation.
    pub(crate) owner_ip: IpAddr,
    /// When the operation entered the disk; set at registration.
    pub(crate) issued_at: Duration,
    /// Who, if anyone, waits for it, and whether it will ever complete.
    pub(crate) wait: Wait,
}

/// A namespace operation the engine applies when its completion runs.
#[derive(Debug, Clone)]
pub(crate) enum NamespaceOp {
    /// `open(2)`, with or without create.
    Open { path: String, options: OpenOptions },
    /// `unlink(2)`.
    Delete { path: String },
    /// `rename(2)`.
    Rename { from: String, to: String },
    /// `mkdir -p`.
    CreateDirAll { path: String },
    /// `fsync` of a directory.
    SyncDir { path: String },
}

/// One namespace operation in flight.
#[derive(Debug)]
pub(crate) struct PendingNamespaceOp {
    /// The process whose disk serves the operation.
    pub(crate) owner_ip: IpAddr,
    pub(crate) op: NamespaceOp,
    /// Who, if anyone, waits for it. A dropped namespace operation is
    /// detached and still lands, as a real `rename(2)` that a dropped
    /// future started still does.
    pub(crate) wait: Wait,
}

/// How an in-flight operation ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wait {
    /// Its completion is scheduled and its future waits for the result.
    Awaited,
    /// Parked on a failed disk: it has no scheduled completion and never
    /// completes.
    Parked,
    /// Its future was dropped and the mutation still lands: the completion
    /// stays scheduled and applies its effect, but stores no result and
    /// wakes nobody. A crash, a wipe, or shutdown still fails it like any
    /// in-flight operation, and closing its handle does not cancel it.
    Detached,
}

impl PendingStorageOp {
    /// Whether its future was dropped while it still lands.
    pub(crate) fn is_detached(&self) -> bool {
        self.wait == Wait::Detached
    }
}

/// Cumulative activity of one process's disk, as `/proc/diskstats` counts it.
///
/// An operation is in flight from its registration until it leaves
/// `pending_ops`, whatever the reason (completion, cancel, crash, shutdown);
/// a parked operation on a failed disk stays in flight. `io_ticks` grows
/// while at least one operation is in flight. Counts, bytes and times grow
/// only on a completed read or write. Nothing here is drawn from the seed.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DiskActivity {
    pub(crate) in_flight: u64,
    /// When `in_flight` last went from 0 to 1.
    pub(crate) busy_since: Duration,
    /// Busy time of the busy periods that ended.
    pub(crate) io_ticks_done: Duration,
    pub(crate) reads: u64,
    pub(crate) writes: u64,
    pub(crate) read_bytes: u64,
    pub(crate) write_bytes: u64,
    pub(crate) read_time: Duration,
    pub(crate) write_time: Duration,
}

impl DiskActivity {
    pub(crate) fn start(&mut self, now: Duration) {
        if self.in_flight == 0 {
            self.busy_since = now;
        }
        self.in_flight += 1;
    }

    pub(crate) fn finish(&mut self, now: Duration) {
        assert!(self.in_flight > 0, "disk activity: finish without start");
        self.in_flight -= 1;
        if self.in_flight == 0 {
            self.io_ticks_done += now.saturating_sub(self.busy_since);
        }
    }

    /// Busy time up to `now`, as the kernel computes it at read time. A
    /// sample never counts time after `now`.
    pub(crate) fn io_ticks(&self, now: Duration) -> Duration {
        if self.in_flight == 0 {
            self.io_ticks_done
        } else {
            self.io_ticks_done + now.saturating_sub(self.busy_since)
        }
    }
}

/// A name in a process's namespace: the owning process and the path.
pub(crate) type Name = (IpAddr, String);

/// Mutable storage data owned by [`super::StorageEngine`].
#[derive(Debug)]
pub(crate) struct StorageState {
    pub(crate) next_file_id: u64,
    pub(crate) next_handle_id: u64,
    pub(crate) next_operation_id: u64,
    pub(crate) config: StorageConfiguration,
    pub(crate) per_process_configs: BTreeMap<IpAddr, StorageConfiguration>,
    pub(crate) disk_episodes: BTreeMap<IpAddr, DiskDegradationState>,
    /// Disks that failed: every later operation on them parks forever. Only a
    /// crash or wipe of the owning process removes an entry.
    pub(crate) failed_disks: BTreeSet<IpAddr>,
    pub(crate) files: BTreeMap<FileId, FileState>,
    pub(crate) handles: BTreeMap<HandleId, HandleState>,
    /// The namespace as it is now, one per process: a name is a path *on a
    /// process's disk*, so two processes resolving the same relative path
    /// reach two files, as two machines would.
    pub(crate) path_to_file: BTreeMap<Name, FileId>,
    /// The namespace as it would survive a crash: entries promoted here by a
    /// directory sync. A create, delete, or rename changes `path_to_file`
    /// immediately and reaches this map only when the directory holding it is
    /// synced — file data durability and directory-entry durability are two
    /// different things.
    pub(crate) durable_paths: BTreeMap<Name, FileId>,
    /// Visible directories, excluding the implicit relative and absolute roots.
    pub(crate) directories: BTreeSet<Name>,
    /// Directory entries made durable by syncing their parent directory.
    pub(crate) durable_directories: BTreeSet<Name>,
    pub(crate) pending_ops: BTreeMap<OperationId, PendingStorageOp>,
    /// Namespace operations in flight (open, delete, rename,
    /// `create_dir_all`, `sync_dir`): they hold no handle, and they take
    /// effect when their completion runs.
    pub(crate) namespace_ops: BTreeMap<OperationId, PendingNamespaceOp>,
    /// Per-process disk queue: the time the disk finishes the work already
    /// submitted to it. A new operation starts its service at this time or
    /// later, so parallel operations wait for each other, as on a real
    /// device (the `FoundationDB` `DiskParameters::nextOperation`). A process
    /// absent here has an idle disk.
    pub(crate) busy_until: BTreeMap<IpAddr, Duration>,
    /// The clock of the caller of the current transition: the scheduler's
    /// for a completion, or the local clock of the process whose poll
    /// submits (see the CPU model, `crate::sim::cpu`). It may go back between
    /// two transitions, because a polling process's clock runs ahead of the
    /// scheduler's by the CPU time of its poll; every use is per process, and
    /// one process's clock never goes back.
    pub(crate) clock: Duration,
    /// Per-process disk activity counters (see [`DiskActivity`]).
    pub(crate) activity: BTreeMap<IpAddr, DiskActivity>,
    /// Consulted before any random fault damages a sector (see
    /// [`StorageEligibilityMask`]).
    pub(crate) eligibility: EligibilitySlot,
    /// Per-process fault weights (see [`FaultFocus`]); a process without one
    /// weighs every sector 1.
    pub(crate) focus: BTreeMap<IpAddr, Arc<FaultFocus>>,
    /// The seed's replicated fault patterns, one per covered group.
    pub(crate) replication: Vec<ReplicationSlot>,
    /// Per-process published layouts, which the pattern reads: a whole
    /// layout (`publish_layout`) and the regions of each store
    /// (`publish_store_layout`), updated in place.
    pub(crate) layouts: BTreeMap<IpAddr, Arc<LayoutIndex>>,
    /// The run's shard book: damage to a region inside a shard lands only
    /// while the shard stays durable (see `shards.rs`).
    pub(crate) shards: Option<crate::runner::shard::ShardBook>,
    /// The run's wipe ledger: a process wiped and not yet healed has lost
    /// its copy of every record, which the replicated fault patterns count
    /// as damage in its domain.
    pub(crate) wipes: Option<crate::runner::wipe::WipeLedger>,
    /// Every fault the disk has injected, oldest first, drained by the caller.
    pub(crate) fault_records: Vec<StorageFaultRecord>,
    /// What each simulated crash did, per file, drained by the caller.
    pub(crate) crash_reports: Vec<FileCrashReport>,
    /// Whether the barrier-violation family was ever armed.
    ///
    /// Latched rather than read back off the configuration, so disabling fault
    /// injection cannot turn a sector a pre-cutoff sync already lied about
    /// into an impossible-state panic in the crash oracle.
    pub(crate) barrier_violation_armed: bool,
    /// Per-process disk slowness of a gray failure (see
    /// [`Slowness`](crate::Slowness)): every latency of that disk is
    /// multiplied by it. A process absent here is healthy (factor 1).
    pub(crate) slow_factors: BTreeMap<IpAddr, u32>,
    /// Each operation the disk still serves (in flight, or gone with its
    /// service not finished) and its place in its disk's queue, so a disk
    /// that gets faster can replay the queue
    /// (`StorageEngine::set_slow_factor`).
    pub(crate) queued: BTreeMap<OperationId, Queued>,
    /// Per-process disk size limits (see [`DiskCapacity`]). A process absent
    /// here has a disk with no limit.
    pub(crate) capacities: BTreeMap<IpAddr, DiskCapacity>,
}

impl StorageState {
    pub(crate) fn new(config: StorageConfiguration) -> Self {
        Self {
            next_file_id: 0,
            next_handle_id: 0,
            next_operation_id: 0,
            config,
            per_process_configs: BTreeMap::new(),
            disk_episodes: BTreeMap::new(),
            failed_disks: BTreeSet::new(),
            files: BTreeMap::new(),
            handles: BTreeMap::new(),
            path_to_file: BTreeMap::new(),
            durable_paths: BTreeMap::new(),
            directories: BTreeSet::new(),
            durable_directories: BTreeSet::new(),
            pending_ops: BTreeMap::new(),
            namespace_ops: BTreeMap::new(),
            busy_until: BTreeMap::new(),
            clock: Duration::ZERO,
            activity: BTreeMap::new(),
            slow_factors: BTreeMap::new(),
            queued: BTreeMap::new(),
            capacities: BTreeMap::new(),
            eligibility: EligibilitySlot::default(),
            focus: BTreeMap::new(),
            replication: Vec::new(),
            layouts: BTreeMap::new(),
            shards: None,
            wipes: None,
            fault_records: Vec::new(),
            crash_reports: Vec::new(),
            barrier_violation_armed: false,
        }
    }

    /// The disk space the files `ip` owns use in all: the allocated bytes
    /// of every file with a visible name or an open handle, an unlinked file
    /// still open included. An unlinked, closed file uses none, even while
    /// its durable name can still bring it back at a crash: a real
    /// filesystem frees its blocks without a sync of the directory.
    pub(crate) fn file_bytes(&self, ip: IpAddr) -> u64 {
        let named: BTreeSet<FileId> = self.path_to_file.values().copied().collect();
        let open: BTreeSet<FileId> = self.open_files().collect();
        self.files
            .iter()
            .filter(|(file_id, file)| {
                file.owner_ip == ip && (named.contains(file_id) || open.contains(file_id))
            })
            .map(|(_, file)| file.image.allocated_bytes())
            .fold(0, u64::saturating_add)
    }

    /// The files an open handle still reaches. A closed handle whose dropped
    /// mutations are still landing reaches its file until the last one
    /// lands.
    pub(crate) fn open_files(&self) -> impl Iterator<Item = FileId> + '_ {
        self.handles
            .values()
            .filter(|handle| !handle.is_closed || !handle.pending_ops.is_empty())
            .map(|handle| handle.file_id)
    }

    pub(crate) fn config_for(&self, ip: IpAddr) -> &StorageConfiguration {
        self.per_process_configs.get(&ip).unwrap_or(&self.config)
    }

    /// Record one injected fault for the caller to inspect.
    pub(crate) fn record_fault(&mut self, record: StorageFaultRecord) {
        self.fault_records.push(record);
    }

    /// Whether a random fault may damage this sector.
    pub(crate) fn eligible(&self, path: &str, sector: u64) -> bool {
        self.eligibility.allows(path, sector)
    }

    /// Whether no storage fault may touch the file at `path` (see
    /// [`StorageExemption`](crate::storage::StorageExemption)).
    pub(crate) fn exempt(&self, path: &str) -> bool {
        self.eligibility.exempt(path)
    }

    /// Whether `path` on `owner`'s disk is exempt, or is a directory that
    /// holds an exempt entry, visible or durable, at any depth: a fault on
    /// that directory (a failed sync, a lost entry) would reach the entry.
    pub(crate) fn guards_exempt(&self, owner: IpAddr, path: &str) -> bool {
        if self.exempt(path) {
            return true;
        }
        // The roots hold every relative (`.`) or absolute (`/`) entry.
        let inside = |entry: &str| match path {
            "." | "" => !entry.starts_with('/'),
            "/" => entry.starts_with('/') && entry != "/",
            _ => entry
                .strip_prefix(path)
                .is_some_and(|rest| rest.starts_with('/')),
        };
        self.path_to_file
            .keys()
            .chain(self.durable_paths.keys())
            .chain(self.directories.iter())
            .chain(self.durable_directories.iter())
            .any(|(entry_owner, entry)| {
                *entry_owner == owner && inside(entry) && self.exempt(entry)
            })
    }

    /// Whether a random fault may damage every sector in the range.
    pub(crate) fn eligible_range(&self, path: &str, sectors: std::ops::Range<u64>) -> bool {
        sectors
            .into_iter()
            .all(|sector| self.eligible(path, sector))
    }

    /// How much more likely than configured a random fault is to damage
    /// `sector` of `owner`'s file at `path`: 0 where the eligibility mask
    /// vetoes it or the seed's replicated fault pattern spares it, else the
    /// owner's [`FaultFocus`] weight (1 without one).
    pub(crate) fn weight(&self, owner: IpAddr, path: &str, sector: u64) -> f64 {
        self.weigher(owner, path)(sector)
    }

    /// [`weight`](Self::weight) for one file, detached from the state so a
    /// file image can consult it while the engine holds the image mutably.
    pub(crate) fn weigher(&self, owner: IpAddr, path: &str) -> impl Fn(u64) -> f64 + use<> {
        let mask = self.eligibility.mask();
        let focus = self.focus.get(&owner).cloned();
        let replication: Vec<(Arc<ReplicationPlan>, usize)> = self
            .replication
            .iter()
            .map(|slot| (Arc::clone(&slot.plan), slot.turn))
            .collect();
        let lost = self.lost_copies();
        let layout = self.layouts.get(&owner).cloned();
        let shard_rule = self.shard_rule(owner, path);
        let path = path.to_string();
        move |sector| {
            if !mask.as_ref().is_none_or(|mask| mask(&path, sector)) {
                return 0.0;
            }
            // A region inside a shard takes damage only while the shard
            // stays durable; one wholly inside shards answers to no
            // replicated fault pattern.
            let sharded = shard_rule.as_ref().and_then(|rule| {
                layout
                    .as_ref()
                    .and_then(|layout| rule.verdict(&layout.entries(&path, sector)))
            });
            if sharded.is_some_and(|(safe, _)| !safe) {
                return 0.0;
            }
            if !sharded.is_some_and(|(_, only)| only)
                && !replication.iter().all(|(plan, turn)| {
                    plan.allows(owner, layout.as_deref(), &path, sector, *turn, &lost)
                })
            {
                return 0.0;
            }
            focus
                .as_ref()
                .map_or(1.0, |focus| focus.weight(&path, sector))
        }
    }

    /// The processes whose disk is lost now (wiped, not healed), when a
    /// replicated fault pattern needs them.
    fn lost_copies(&self) -> BTreeSet<IpAddr> {
        if self.replication.is_empty() {
            return BTreeSet::new();
        }
        self.wipes
            .as_ref()
            .map_or_default(|wipes| wipes.lost(self.clock))
    }

    /// The processes whose disk is lost now and that a non-spared
    /// replicated fault pattern covers: each one's domain counts as damaged.
    pub(crate) fn lost_in_groups(&self) -> BTreeSet<IpAddr> {
        self.lost_copies()
            .into_iter()
            .filter(|ip| {
                self.replication.iter().any(|slot| {
                    slot.plan.domain(*ip).is_some()
                        && !matches!(slot.plan.pattern(), crate::storage::FaultPattern::Spared)
                })
            })
            .collect()
    }

    /// A random fault damaged or a write repaired some sector, or what a
    /// process publishes changed: each rolling turn re-reads its window's
    /// disks before it next moves.
    pub(crate) fn note_damage_changed(&mut self) {
        for slot in &mut self.replication {
            slot.recheck = true;
        }
    }

    /// Before `owner`'s disk is up for a fault: every rolling turn that
    /// covers `owner` from another domain, and whose window holds no
    /// damage and no lost disk, moves one domain on.
    pub(crate) fn settle_turns(&mut self, owner: IpAddr) {
        let lost = self.lost_copies();
        for at in 0..self.replication.len() {
            let plan = Arc::clone(&self.replication[at].plan);
            if !plan.is_rolling() {
                continue;
            }
            let Some(domain) = plan.domain(owner) else {
                continue;
            };
            let turn = self.replication[at].turn;
            if self.replication[at].recheck {
                let damaged = self.window_damaged(&plan, turn);
                let slot = &mut self.replication[at];
                slot.damaged = damaged;
                slot.recheck = false;
            }
            let slot = &mut self.replication[at];
            if !slot.damaged && !plan.in_window(domain, turn) && !plan.window_lost(turn, &lost) {
                slot.turn = (turn + 1) % plan.domain_count();
                slot.recheck = true;
                crate::assert_reachable!("storage: a rolling turn moves on");
            }
        }
    }

    /// Whether any domain of the window starting at `turn` holds damage
    /// (see [`damaged_domains`](Self::damaged_domains)).
    fn window_damaged(&self, plan: &ReplicationPlan, turn: usize) -> bool {
        self.damaged_domains(plan)
            .into_iter()
            .any(|domain| plan.in_window(domain, turn))
    }

    /// The domains of `plan` whose processes hold a damaged sector in a
    /// named file that their process still publishes (or any damaged
    /// sector, if it publishes nothing).
    fn damaged_domains(&self, plan: &ReplicationPlan) -> BTreeSet<usize> {
        self.path_to_file
            .iter()
            .filter_map(|((owner, path), file_id)| {
                let domain = plan.domain(*owner)?;
                let file = self.files.get(file_id)?;
                if !file.image.has_damage() {
                    return None;
                }
                let layout = self.layouts.get(owner);
                file.image
                    .damaged_sectors()
                    .into_iter()
                    .any(|sector| layout.is_none_or(|layout| layout.covers(path, sector)))
                    .then_some(domain)
            })
            .collect()
    }

    /// Whether a wipe of `victim` now keeps every replicated group covering
    /// it within its tolerance: the domains holding damage, with the
    /// victim's, stay within `tolerance`. A wipe loses every copy the
    /// victim holds, so a wipe that lands after damage in another domain
    /// would leave some record with no clean copy. A spared group takes no
    /// damage and allows every wipe. Two wipes in two domains are the
    /// business of a [`WipeBudget`](crate::WipeBudget), not of this check.
    pub(crate) fn wipe_keeps_tolerance(&self, victim: IpAddr) -> bool {
        self.replication.iter().all(|slot| {
            let plan = &slot.plan;
            let Some(domain) = plan.domain(victim) else {
                return true;
            };
            if matches!(plan.pattern(), crate::storage::FaultPattern::Spared) {
                return true;
            }
            let mut held = self.damaged_domains(plan);
            held.insert(domain);
            held.len() <= plan.tolerance()
        })
    }

    /// The weight of a fault rolled once for a whole range: 0 if any sector
    /// is vetoed or immune, else the heaviest sector's weight.
    pub(crate) fn weight_range(
        &self,
        owner: IpAddr,
        path: &str,
        sectors: std::ops::Range<u64>,
    ) -> f64 {
        let mut heaviest = 0.0_f64;
        for sector in sectors {
            let weight = self.weight(owner, path, sector);
            if weight <= 0.0 {
                return 0.0;
            }
            heaviest = heaviest.max(weight);
        }
        heaviest
    }
}

/// One group's replicated fault plan, and its rolling turn.
#[derive(Debug)]
pub(crate) struct ReplicationSlot {
    pub(crate) plan: Arc<ReplicationPlan>,
    /// Where the rolling window starts (unused by the other patterns).
    pub(crate) turn: usize,
    /// Whether the window held damage when last read.
    pub(crate) damaged: bool,
    /// Whether the window must be re-read before the turn next moves.
    pub(crate) recheck: bool,
}

impl ReplicationSlot {
    pub(crate) fn new(plan: ReplicationPlan) -> Self {
        Self {
            plan: Arc::new(plan),
            turn: 0,
            damaged: false,
            recheck: false,
        }
    }
}

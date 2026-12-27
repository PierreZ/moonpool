//! Storage state transitions and fault injection.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    ops::Range,
    task::{Poll, Waker},
    time::Duration,
};

use moonpool_core::{DirectIo, IoConstraints, OpenOptions};

use super::kept::Versioned;
use super::{
    DiskDegradationState, DiskEpisodeKind, FileId, HandleId, OperationId, StorageEvent,
    state::{
        FileState, HandleState, PendingOpType, PendingStorageOp, Queued, Service, StorageState,
        SyncedNames, Wait, WritebackErrors,
    },
};
use crate::runner::shard::Shows;
use crate::storage::keys::{Key, split_key};
use crate::{
    assert_reachable,
    chaos::fault_events::SimFaultEvent,
    network::sample_latency,
    sim::{
        rng::{sim_random, sim_random_range},
        wakers::{WakeBatch, WakerRegistry},
    },
    storage::{
        CrashOutcome, DiskCapacity, EioTarget, FileCrashReport, FileImage, StorageConfiguration,
        StorageError, StorageFaultKind, StorageFaultRecord, StorageOperation,
        faults::{FaultFocus, SECTOR_SIZE},
        image::SyncPoint,
    },
};

/// Device name the simulated disk reports in its counters.
pub(crate) const SIM_DISK_DEVICE: &str = "simdisk";

/// The largest file the simulated disk holds: 4 GiB. A file is memory of the
/// host, so a size that comes from a damaged length must fail like a write
/// above the limit of a filesystem, not take the test process down.
const MAX_FILE_SIZE: u64 = 1 << 32;

/// One storage event requested at an absolute simulation time.
#[derive(Debug)]
pub(crate) struct ScheduledStorageEvent {
    pub(crate) at: Duration,
    pub(crate) event: StorageEvent,
}

/// Ordered effects produced by a storage state transition.
#[derive(Debug, Default)]
pub(crate) struct StorageActions {
    pub(crate) scheduled: Vec<ScheduledStorageEvent>,
    pub(crate) canceled: Vec<OperationId>,
    pub(crate) faults: Vec<SimFaultEvent>,
    /// Faults a harness asked for: a targeted `EIO`, a scripted disk
    /// failure ([`crate::SimFaultRecord::scripted`]).
    pub(crate) scripted_faults: Vec<SimFaultEvent>,
    pub(crate) wakes: WakeBatch,
}

/// One operation that a faster disk serves sooner, and its new completion
/// time on the scheduler's clock.
pub(crate) type Reprice = (OperationId, Duration);

/// `wait` priced at slowness `from`, run at slowness `to` instead.
fn rescale(wait: Duration, from: u32, to: u32) -> Duration {
    let scaled = wait.as_nanos() * u128::from(to) / u128::from(from.max(1));
    Duration::from_nanos(u64::try_from(scaled).unwrap_or(u64::MAX))
}

/// Value captured when one exact storage operation completes.
#[derive(Debug)]
pub(crate) enum StorageCompletion {
    /// Bytes observed when a read event was handled.
    Read(Vec<u8>),
    /// Length committed by a write event.
    Write { len: usize },
    /// The handle a namespace open created.
    Opened(HandleId),
    /// Completion for operations without a value.
    Unit,
}

impl StorageActions {
    pub(super) fn schedule(&mut self, at: Duration, event: StorageEvent) {
        self.scheduled.push(ScheduledStorageEvent { at, event });
    }

    pub(super) fn fault(&mut self, event: SimFaultEvent) {
        self.faults.push(event);
    }

    /// Record a fault a harness asked for.
    pub(super) fn scripted_fault(&mut self, event: SimFaultEvent) {
        self.scripted_faults.push(event);
    }

    /// Mark every fault of these actions as asked for by a harness.
    pub(crate) fn mark_scripted(&mut self) {
        let faults = std::mem::take(&mut self.faults);
        self.scripted_faults.extend(faults);
    }

    pub(super) fn cancel(&mut self, operation_id: OperationId) {
        self.canceled.push(operation_id);
    }

    /// Append `other`'s effects after this one's, in order.
    pub(super) fn absorb(&mut self, mut other: StorageActions) {
        self.scheduled.append(&mut other.scheduled);
        self.canceled.append(&mut other.canceled);
        self.faults.append(&mut other.faults);
        self.scripted_faults.append(&mut other.scripted_faults);
        self.wakes.append(other.wakes);
    }
}

/// The fault configuration of every disk, kept over a quiet gap between two
/// chaos windows ([`StorageEngine::fault_snapshot`]).
#[derive(Debug, Clone)]
pub(crate) struct StorageFaults {
    config: StorageConfiguration,
    per_process: BTreeMap<IpAddr, StorageConfiguration>,
}

/// Owns all deterministic simulated-storage state and waiters.
#[derive(Debug)]
pub struct StorageEngine {
    pub(super) state: StorageState,
    pub(super) results: BTreeMap<OperationId, Result<StorageCompletion, StorageError>>,
    pub(super) wakers: WakerRegistry<OperationId>,
}

impl StorageEngine {
    /// Creates an engine using `config` as its default disk profile.
    #[must_use]
    pub fn new(config: StorageConfiguration) -> Self {
        Self {
            state: StorageState::new(config),
            results: BTreeMap::new(),
            wakers: WakerRegistry::default(),
        }
    }

    pub(crate) fn config(&self) -> &StorageConfiguration {
        &self.state.config
    }

    pub(crate) fn set_config(&mut self, config: StorageConfiguration) {
        self.state.config = config;
    }

    pub(crate) fn set_config_for(&mut self, ip: IpAddr, config: StorageConfiguration) {
        self.state.per_process_configs.insert(ip, config);
    }

    /// Stop sampling new storage faults on every disk, default and per-process
    /// alike (see
    /// [`StorageConfiguration::disable_fault_injection`](crate::storage::StorageConfiguration::disable_fault_injection)).
    ///
    /// Disk-degradation episodes already in force are deliberately left in
    /// `disk_episodes`: they carry an expiry and clear themselves on the next
    /// operation past it, so a stall that started under chaos still has to be
    /// waited out. A disk that already failed stays in `failed_disks`: it has
    /// no expiry, and only a crash or wipe of its process replaces it.
    ///
    /// Every disk capacity is lifted too (see
    /// [`DiskCapacity`]): a full disk is chaos,
    /// and the quiet tail runs on disks with room.
    pub(crate) fn disable_fault_injection(&mut self) {
        self.state.config.disable_fault_injection();
        for config in self.state.per_process_configs.values_mut() {
            config.disable_fault_injection();
        }
        self.state.capacities.clear();
    }

    /// The fault configuration of every disk, default and per-process: what
    /// [`disable_fault_injection`](Self::disable_fault_injection) turns off,
    /// kept to give back with [`restore_faults`](Self::restore_faults). Disk
    /// capacities are not kept: a size limit is the harness's choice of the
    /// moment, and a later window's injector chooses again.
    pub(crate) fn fault_snapshot(&self) -> StorageFaults {
        StorageFaults {
            config: self.state.config.clone(),
            per_process: self.state.per_process_configs.clone(),
        }
    }

    /// Give back the fault probabilities that
    /// [`fault_snapshot`](Self::fault_snapshot) kept, to the default disk and
    /// to each disk that had its own configuration then. The performance
    /// knobs stay as they are now, and a disk configured since keeps its
    /// configuration.
    pub(crate) fn restore_faults(&mut self, faults: &StorageFaults) {
        self.state.config.restore_fault_injection(&faults.config);
        for (ip, kept) in &faults.per_process {
            if let Some(config) = self.state.per_process_configs.get_mut(ip) {
                config.restore_fault_injection(kept);
            }
        }
    }

    /// Give `ip`'s disk a size limit, or lift it with `None`.
    pub(crate) fn set_disk_capacity(&mut self, ip: IpAddr, capacity: Option<DiskCapacity>) {
        match capacity {
            Some(capacity) => {
                assert!(
                    capacity.amplification >= 1,
                    "a disk counts each byte at least once"
                );
                self.state.capacities.insert(ip, capacity);
            }
            None => {
                self.state.capacities.remove(&ip);
            }
        }
    }

    /// `ip`'s disk size limit, if it has one.
    pub(crate) fn disk_capacity(&self, ip: IpAddr) -> Option<DiskCapacity> {
        self.state.capacities.get(&ip).copied()
    }

    /// The space on `ip`'s disk, when it has a size limit.
    pub(crate) fn disk_space(&self, ip: IpAddr) -> Option<moonpool_core::DiskSpace> {
        let capacity = self.disk_capacity(ip)?;
        Some(capacity.space(self.state.file_bytes(ip)))
    }

    /// Whether growing a file of `owner_ip`'s by `growth` bytes meets a full
    /// disk. Draws nothing: a disk with no limit always has room.
    ///
    /// `ENOSPC` is an error the program may answer with a crash of its own,
    /// so a full disk is a crash the fault engine must admit, like a failed
    /// write: when the engine refuses that crash, the growth fits. A
    /// `detached` operation (its future was dropped) has nobody to see the
    /// error, so it pays no crash: its growth fits.
    /// The disk's size then becomes what its files use
    /// ([`Self::size_holds`]).
    pub(super) fn meets_full_disk(
        &mut self,
        owner_ip: IpAddr,
        growth: u64,
        detached: bool,
    ) -> bool {
        if growth == 0 {
            return false;
        }
        let Some(capacity) = self.disk_capacity(owner_ip) else {
            return false;
        };
        let held = self.state.file_bytes(owner_ip);
        if capacity.fits(held, growth) {
            return false;
        }
        if !detached && self.state.crash_error_allowed(owner_ip) {
            return true;
        }
        self.size_holds(owner_ip, held.saturating_add(growth));
        false
    }

    /// Make `ip`'s disk at least as large as `file_bytes` of file data need.
    /// A disk is never more than full: otherwise space that a program gives
    /// back would not be there for its next write, which no real disk does.
    fn size_holds(&mut self, ip: IpAddr, file_bytes: u64) {
        if let Some(capacity) = self.state.capacities.get_mut(&ip) {
            capacity.bytes = capacity.bytes.max(capacity.used_by(file_bytes));
        }
    }

    pub(crate) fn disk_episode_for(&self, ip: IpAddr) -> Option<DiskDegradationState> {
        self.state.disk_episodes.get(&ip).copied()
    }

    pub(crate) fn is_disk_failed(&self, ip: IpAddr) -> bool {
        self.state.failed_disks.contains(&ip)
    }

    /// Fail `ip`'s disk outright: every later operation on a file it owns is
    /// parked forever. A scripted injection, so it ignores the one-at-a-time
    /// budget the per-operation coin honors and consumes no randomness.
    pub(crate) fn fail_disk(&mut self, ip: IpAddr) -> StorageActions {
        let mut actions = StorageActions::default();
        if self.state.failed_disks.insert(ip) {
            actions.fault(SimFaultEvent::StorageDiskFailure { ip: ip.to_string() });
        }
        actions
    }

    pub(crate) fn open_file(
        &mut self,
        path: &str,
        options: OpenOptions,
        initial_size: u64,
        owner_ip: IpAddr,
    ) -> Result<HandleId, StorageError> {
        // Contradictory flags are refused before anything else, as `std` does:
        // a read-only `truncate` must not reach the branch below that would
        // honor the truncation on a file it then had no right to write.
        options
            .validate()
            .map_err(|error| StorageError::InvalidOpenOptions {
                reason: error.to_string(),
            })?;
        let (constraints, direct_io) = self.resolve_direct_io(&options, owner_ip)?;
        let (path, _) = self.resolve_path(owner_ip, path, false)?;
        if self.is_directory(owner_ip, &path) {
            return Err(if options.is_create_new() {
                StorageError::AlreadyExists { path }
            } else {
                StorageError::IsADirectory { path }
            });
        }
        let name = (owner_ip, path.clone());
        if options.is_create_new() && self.state.path_to_file.contains_key(&name) {
            return Err(StorageError::AlreadyExists { path });
        }
        if let Some(file_id) = self.state.path_to_file.get(&name)
            && self.state.sockets.contains_key(file_id)
        {
            return Err(StorageError::Os {
                file_id: *file_id,
                code: crate::storage::error::ENXIO,
                message: format!("{path} is a Unix socket, and only a connect opens one"),
            });
        }
        // `Required` opens a file that is already there. Refusing to create
        // one keeps the simulated provider honest about what production does,
        // and keeps file bootstrap in the caller's protocol where it belongs.
        if options.requested_direct_io() == DirectIo::Required
            && !self.state.path_to_file.contains_key(&name)
            && (options.is_create() || options.is_create_new())
        {
            return Err(StorageError::DirectIoCreate { path });
        }

        let file_id = if let Some(existing_id) = self.state.path_to_file.get(&name).copied() {
            if options.is_truncate()
                && let Some(file) = self.state.files.get_mut(&existing_id)
            {
                let mut gone = file.image.keys_past(0);
                gone.extend(file.image.take_holes_past(0));
                file.image.set_len(0);
                self.state.records.give_away(existing_id, gone);
            }
            if let Some(file) = self.state.files.get_mut(&existing_id) {
                file.end_give_up_when_opened();
            }
            existing_id
        } else {
            if !options.is_create() && !options.is_create_new() {
                return Err(StorageError::NotFound { path });
            }
            let file_id = self.state.next_file();
            // The coin is drawn first, so immunity never shifts the stream.
            let garbage_fill = sim_random::<f64>()
                < self.state.config_for(owner_ip).garbage_fill_probability
                && !self.state.immune(owner_ip);
            if garbage_fill {
                assert_reachable!("disk: file fills never-written sectors with garbage");
            } else {
                assert_reachable!("disk: file fills never-written sectors with zeros");
            }
            self.state.files.insert(
                file_id,
                Versioned::from(FileState {
                    path: path.clone(),
                    image: FileImage::new(initial_size, sim_random::<u64>(), garbage_fill),
                    owner_ip,
                    writeback: WritebackErrors::default(),
                    short_writes: Vec::new(),
                    unfinished: Vec::new(),
                    garbage: BTreeMap::new(),
                    given_up: false,
                    struck: BTreeSet::new(),
                    misread: BTreeSet::new(),
                    wrong_for_boots: BTreeSet::new(),
                }),
            );
            // A file is there again: the name no longer counts as lost,
            // also once the code deletes it.
            self.state.lost_entries.remove(&name);
            self.state.path_to_file.insert(name, file_id);
            self.state.note_owners_from(owner_ip, &path);
            file_id
        };

        let reporting = self.state.config_for(owner_ip).writeback_error_reporting;
        let seen = self
            .state
            .files
            .get(&file_id)
            .map_or(0, |file| file.writeback.seen_at_open(reporting));
        let handle_id = HandleId(self.state.next_handle_id);
        self.state.next_handle_id += 1;
        self.state.handles.insert(
            handle_id,
            HandleState::new(file_id, options, constraints, direct_io, seen),
        );
        Ok(handle_id)
    }

    /// Resolve an open's direct-I/O policy against the disk's geometry.
    ///
    /// `Required` never silently downgrades: a disk that cannot provide
    /// uncached I/O fails the open. `Optional` falls back to buffered I/O and
    /// says so through the handle's reported constraints. Neither draws
    /// randomness — this is device geometry, not a fault.
    fn resolve_direct_io(
        &self,
        options: &OpenOptions,
        owner_ip: IpAddr,
    ) -> Result<(IoConstraints, bool), StorageError> {
        let config = self.state.config_for(owner_ip);
        let supported = config.direct_io_supported;
        let alignment = config.direct_io_alignment;
        let honored = match options.requested_direct_io() {
            DirectIo::Disabled => false,
            DirectIo::Optional => supported,
            DirectIo::Required if supported => true,
            DirectIo::Required => return Err(StorageError::DirectIoUnsupported),
        };
        Ok(if honored {
            (IoConstraints::uniform(alignment), true)
        } else {
            (IoConstraints::NONE, false)
        })
    }

    pub(super) fn is_directory(&self, owner_ip: IpAddr, path: &str) -> bool {
        path == "."
            || path == "/"
            || self
                .state
                .directories
                .contains(&(owner_ip, path.to_string()))
    }

    pub(super) fn require_directory(
        &self,
        owner_ip: IpAddr,
        path: &str,
    ) -> Result<(), StorageError> {
        if self.is_directory(owner_ip, path) {
            Ok(())
        } else if self
            .state
            .path_to_file
            .contains_key(&(owner_ip, path.to_string()))
        {
            Err(StorageError::NotADirectory {
                path: path.to_string(),
            })
        } else {
            Err(StorageError::NotFound {
                path: path.to_string(),
            })
        }
    }

    /// The alignment `handle_id` enforces on every transfer.
    pub(crate) fn handle_constraints(
        &self,
        handle_id: HandleId,
    ) -> Result<IoConstraints, StorageError> {
        Ok(self.open_handle(handle_id)?.constraints)
    }

    /// Whether `handle_id` is doing direct (uncached) I/O.
    pub(crate) fn handle_is_direct_io(&self, handle_id: HandleId) -> Result<bool, StorageError> {
        Ok(self.open_handle(handle_id)?.direct_io)
    }

    pub(crate) fn file_exists(&self, owner_ip: IpAddr, path: &str) -> Result<bool, StorageError> {
        let (path, _) = match self.resolve_path(owner_ip, path, false) {
            Ok(resolved) => resolved,
            Err(StorageError::NotFound { .. }) => return Ok(false),
            Err(error) => return Err(error),
        };
        Ok(self.is_directory(owner_ip, &path)
            || self.state.path_to_file.contains_key(&(owner_ip, path)))
    }

    /// Create missing directory entries in this process's namespace.
    pub(crate) fn create_dir_all(
        &mut self,
        path: &str,
        owner_ip: IpAddr,
    ) -> Result<StorageActions, StorageError> {
        let (_, missing) = self.resolve_path(owner_ip, path, true)?;
        for directory in missing {
            // A directory is there again: the name a crash lost no longer
            // counts as lost, as for a file.
            let name = (owner_ip, directory);
            self.state.lost_entries.remove(&name);
            self.state.directories.insert(name);
        }
        Ok(StorageActions::default())
    }

    /// Remove a name from the namespace — `unlink(2)`.
    ///
    /// A namespace operation never reaches already-open bytes: a handle
    /// opened before the unlink keeps reading and writing the same image, as
    /// on the production (Unix) backend, and the image is freed only when its
    /// last name and its last handle are both gone. Log rotation, compaction
    /// and atomic replacement depend on exactly that.
    pub(crate) fn delete_file(
        &mut self,
        owner_ip: IpAddr,
        path: &str,
    ) -> Result<StorageActions, StorageError> {
        let (path, _) = self.resolve_path(owner_ip, path, false)?;
        if self.is_directory(owner_ip, &path) {
            return Err(StorageError::IsADirectory { path });
        }
        let Some(file_id) = self.state.path_to_file.remove(&(owner_ip, path.clone())) else {
            return Err(StorageError::NotFound { path });
        };
        self.retire_keys_of(file_id);
        self.commit_name_before_delete((owner_ip, path), file_id);
        self.drop_file_if_unlinked(file_id);
        Ok(StorageActions::default())
    }

    /// A file system also commits its metadata when no one asks: at an
    /// interval, or with a sync of another file. So the name of a file that
    /// is deleted before any directory sync may be on the disk already, and
    /// a crash may bring it back with what the file's own syncs covered.
    ///
    /// Drawn at the delete, where it first matters: a file that keeps its
    /// name loses it to a crash as often as before. The coin is drawn only
    /// while `unsynced_dir_entry_loss_probability` is positive.
    fn commit_name_before_delete(&mut self, name: super::state::Name, file_id: FileId) {
        let config = self.state.config_for(name.0);
        if config.unsynced_dir_entry_loss_probability <= 0.0
            || self.state.durable_paths.contains_key(&name)
            || self.state.durable_directories.contains(&name)
        {
            return;
        }
        if sim_random::<f64>() < 0.5 {
            assert_reachable!("disk: a name was durable before its delete, without a sync");
            self.state.durable_paths.insert(name, file_id);
        }
    }

    /// The code took away a name of `file_id`: its records are gone there
    /// by the code's own act (a crash that brings the name back brings
    /// the keys with it).
    fn retire_keys_of(&mut self, file_id: FileId) {
        if let Some(file) = self.state.files.get(&file_id) {
            let gone = file.image.keys_past(0).into_iter();
            let gone = gone.chain(file.image.keys().open_holes());
            let keys: Vec<Key> = gone.map(|(_, key)| key).collect();
            self.state.records.retire(keys);
        }
    }

    /// Forget a file's contents once nothing reaches it any more: no name,
    /// visible or durable, no open handle, and no directory sync in flight
    /// that will make a name of it durable. A file whose only remaining
    /// link is the durable one is still in memory: a crash before the
    /// directory sync brings it back. Its disk space is free already
    /// ([`StorageState::file_bytes`] counts only a file with a visible name
    /// or an open handle). A file whose only remaining link is an open
    /// handle is an unlinked-but-open file, freed when that handle closes.
    pub(super) fn drop_file_if_unlinked(&mut self, file_id: FileId) {
        // Most files still have the name that they know, which spares the
        // walk over every name.
        let known = (self.state.files.get(&file_id))
            .and_then(|file| (self.state.path_to_file).get(&(file.owner_ip, file.path.clone())));
        if known == Some(&file_id) {
            return;
        }
        let named = self
            .state
            .path_to_file
            .values()
            .chain(self.state.durable_paths.values())
            .chain(
                self.state
                    .namespace_ops
                    .values()
                    .filter_map(|pending| pending.synced.as_ref())
                    .flat_map(|synced| synced.files.values()),
            )
            .any(|id| *id == file_id);
        if named {
            return;
        }
        self.state.records.deleted(file_id);
        if !self.state.open_files().any(|id| id == file_id) {
            self.state.files.remove(&file_id);
            self.state.sockets.remove(&file_id);
        }
    }

    pub(crate) fn rename_file(
        &mut self,
        owner_ip: IpAddr,
        from: &str,
        to: &str,
    ) -> Result<StorageActions, StorageError> {
        let (from, _) = self.resolve_path(owner_ip, from, false)?;
        let (to, _) = self.resolve_path(owner_ip, to, false)?;
        if self.is_directory(owner_ip, &from) {
            return Err(StorageError::IsADirectory { path: from });
        }
        if self.is_directory(owner_ip, &to) {
            return Err(StorageError::IsADirectory { path: to });
        }
        let from_name = (owner_ip, from.clone());
        if from == to {
            return self
                .state
                .path_to_file
                .contains_key(&from_name)
                .then(StorageActions::default)
                .ok_or(StorageError::NotFound { path: from });
        }
        let Some(file_id) = self.state.path_to_file.remove(&from_name) else {
            return Err(StorageError::NotFound { path: from });
        };
        let to_name = (owner_ip, to.clone());
        // The replaced file loses its name, nothing more: handles opened on
        // it before the rename keep its image, as `rename(2)` guarantees.
        if let Some(replaced_id) = self.state.path_to_file.remove(&to_name) {
            self.retire_keys_of(replaced_id);
            self.drop_file_if_unlinked(replaced_id);
        }
        if let Some(file) = self.state.files.get_mut(&file_id) {
            file.path = to;
            // A file is there again. The one of a socket has nothing of what
            // the name lost.
            self.state.lost_entries.remove(&to_name);
        }
        self.state.path_to_file.insert(to_name.clone(), file_id);
        self.state
            .note_store_moved_in(owner_ip, &from_name.1, &to_name.1);
        self.state.note_owners_from(owner_ip, &to_name.1);
        Ok(StorageActions::default())
    }

    /// Install the machines no storage fault may touch: those whose group
    /// leaves out damage.
    pub(crate) fn set_immune(&mut self, ips: std::collections::BTreeSet<IpAddr>) {
        self.state.immune = ips;
    }

    /// Install the run's shard book (or remove it with `None`).
    pub(crate) fn set_shard_book(&mut self, book: Option<crate::runner::shard::ShardBook>) {
        self.state.shards = book;
    }

    /// What `fault` would strike now, when the rule allows it (see
    /// `StorageState::aim_fault`).
    pub(crate) fn aim_fault(
        &self,
        fault: &crate::engine::Fault,
    ) -> Result<crate::engine::Aim, crate::engine::Refusal> {
        self.state.aim_fault(fault)
    }

    /// The sets a group of reboots can take below their rule for a while.
    pub(crate) fn fault_quorums(&self) -> Vec<crate::engine::Quorum> {
        self.state.fault_quorums()
    }

    /// Judge `fault` on the disks as they are now, and apply it to the
    /// fault engine when the rule allows it (see `StorageState::admit_fault`).
    pub(crate) fn admit_fault(
        &self,
        fault: &crate::engine::Fault,
    ) -> Result<(), crate::engine::Refusal> {
        self.state.admit_fault(fault)
    }

    /// Whether the fault engine allows the boot of `ip` to end with no
    /// crash physics now (see [`StorageState::exit_allowed`]).
    pub(crate) fn exit_allowed(&self, ip: IpAddr, count: bool) -> bool {
        self.state.exit_allowed(ip, count)
    }

    /// Whether the fault engine allows damage of `bytes` of `owner`'s
    /// file at `path` now (counted).
    pub(crate) fn shard_damage_allowed(
        &self,
        owner: IpAddr,
        path: &str,
        bytes: Range<u64>,
    ) -> bool {
        let fault = super::records::Hypothesis::damage(
            &crate::storage::faults::normalize_path(path),
            bytes,
        );
        self.state.fault_allowed(owner, &fault, true)
    }

    /// Record `fault` in the fault engine with no judgement.
    pub(crate) fn record_fault(&self, fault: &crate::engine::Fault) {
        if let Some(book) = &self.state.shards {
            // The engine judges what the fault costs from the disks as
            // they are now: a copy that became dirty since the last read
            // is torn by a crash the code causes, and that loss is the
            // code's own.
            let names = book.shards_of(fault.machine());
            self.state.refresh_shards(Some(&names));
            book.record(fault);
        }
    }

    /// Read every copy off the disks into the fault engine.
    pub(crate) fn refresh_shards(&self) {
        self.state.refresh_shards(None);
    }

    /// The files that a family claims for `shard`, on the machines with a
    /// copy of it.
    pub(crate) fn family_files_of(&self, shard: &str) -> Vec<super::state::Name> {
        self.state.family_files_of(shard)
    }

    /// Whether a store keeps a shard that ended as its owner.
    pub(crate) fn keeps_owners(&self) -> bool {
        !self.state.kept_owners.is_empty()
    }

    /// A declaration of `shard` landed, and `before` are its
    /// [`family_files_of`](Self::family_files_of) from before it: see
    /// [`StorageState::keep_owners`].
    ///
    /// [`StorageState::keep_owners`]: super::state::StorageState::keep_owners
    pub(crate) fn keep_owners(&mut self, shard: &str, before: &[super::state::Name]) {
        self.state.keep_owners(shard, before);
    }

    /// Read the copies of `names` (every shard for `None`) off the disks.
    pub(crate) fn refresh_shard_names(&self, names: Option<&[String]>) {
        self.state.refresh_shards(names);
    }

    /// The run's shard book, if any.
    pub(crate) fn shard_book(&self) -> Option<&crate::runner::shard::ShardBook> {
        self.state.shards.as_ref()
    }

    /// Install, replace, or (with `None`) remove `ip`'s fault focus.
    pub(crate) fn set_fault_focus(&mut self, ip: IpAddr, focus: Option<FaultFocus>) {
        match focus {
            Some(focus) => {
                self.state.focus.insert(ip, std::sync::Arc::new(focus));
            }
            None => {
                self.state.focus.remove(&ip);
            }
        }
    }

    /// Drain the faults injected so far.
    pub(crate) fn take_fault_records(&mut self) -> Vec<StorageFaultRecord> {
        std::mem::take(&mut self.state.fault_records)
    }

    /// Drain the per-file reports of the crashes simulated so far.
    pub(crate) fn take_crash_reports(&mut self) -> Vec<FileCrashReport> {
        std::mem::take(&mut self.state.crash_reports)
    }

    /// Run `damage`, which places damage that nobody judged. The disks are
    /// read before it and after it, so the fault engine knows this damage
    /// from the damage that it judged.
    pub(crate) fn unjudged<T>(&mut self, damage: impl FnOnce(&mut Self) -> T) -> T {
        self.refresh_shards();
        let placed = damage(self);
        if let Some(book) = self.shard_book() {
            book.reading(Shows::Unjudged, || self.refresh_shards());
        }
        placed
    }

    /// Plant a latent read fault on `sectors` of `path`.
    pub(crate) fn corrupt_file(
        &mut self,
        path: &str,
        sectors: Range<u64>,
    ) -> Result<(), StorageError> {
        self.for_each_file_named(path, |image| image.corrupt(sectors.clone()))
    }

    /// Make reads and/or writes touching `sectors` of `path` fail with EIO.
    pub(crate) fn fail_file_with_eio(
        &mut self,
        path: &str,
        sectors: Range<u64>,
        target: EioTarget,
    ) -> Result<(), StorageError> {
        self.for_each_file_named(path, |image| image.fail_with_eio(sectors.clone(), target))
    }

    /// Clear targeted EIO injections on `path`.
    pub(crate) fn clear_file_eio(
        &mut self,
        path: &str,
        target: EioTarget,
    ) -> Result<(), StorageError> {
        self.for_each_file_named(path, |image| image.clear_eio(target))
    }

    /// Mutate a durable sector of `path` out of band, bypassing the crash
    /// model: a deliberate simulator bug, so the crash oracle can be tested.
    pub(crate) fn corrupt_durable_out_of_band(
        &mut self,
        path: &str,
        sector: u64,
    ) -> Result<(), StorageError> {
        self.for_each_file_named(path, |image| image.corrupt_committed_out_of_band(sector))
    }

    /// Durably mutate exactly `bytes` of `owner`'s file at `path`, re-stamped
    /// so the crash oracle does not flag it. Another process's file at the
    /// same path is untouched.
    pub(crate) fn corrupt_bytes(
        &mut self,
        owner: IpAddr,
        path: &str,
        bytes: Range<u64>,
    ) -> Result<(), StorageError> {
        let struck = self.damage_bytes(owner, path, &bytes, FileImage::corrupt_bytes)?;
        let file_id = self.file_id_of(owner, path)?;
        self.state.note_strike(file_id, struck);
        Ok(())
    }

    /// Serve `bytes` of `owner`'s file at `path` wrong until `boots` boots of
    /// its process end ([`FileImage::corrupt_reads`]).
    pub(crate) fn corrupt_reads(
        &mut self,
        owner: IpAddr,
        path: &str,
        bytes: Range<u64>,
        boots: u32,
    ) -> Result<(), StorageError> {
        let struck = self.damage_bytes(owner, path, &bytes, |image, bytes| {
            image.corrupt_reads(bytes, boots)
        })?;
        let file_id = self.file_id_of(owner, path)?;
        self.state.note_strike_for_boots(file_id, struck);
        Ok(())
    }

    /// Damage `bytes` of `owner`'s file at `path` with `damage`, which returns
    /// `false` for a range past the durable end. Returns the sectors it struck
    /// in a file of no store.
    fn damage_bytes(
        &mut self,
        owner: IpAddr,
        path: &str,
        bytes: &Range<u64>,
        damage: impl FnOnce(&mut FileImage, Range<u64>) -> bool,
    ) -> Result<BTreeSet<u64>, StorageError> {
        let struck = self.state.strike(
            owner,
            path,
            std::slice::from_ref(bytes),
            super::shards::Keys::Now,
        );
        let file = self.file_of(owner, path)?;
        let len = file.image.durable_size();
        if damage(&mut file.image, bytes.clone()) {
            Ok(struck)
        } else {
            Err(StorageError::OutOfRange {
                path: path.to_string(),
                end: bytes.end,
                len,
            })
        }
    }

    /// Make reads and/or writes touching `sectors` of `owner`'s file at
    /// `path` fail with EIO.
    pub(crate) fn fail_owner_file_with_eio(
        &mut self,
        owner: IpAddr,
        path: &str,
        sectors: Range<u64>,
        target: EioTarget,
    ) -> Result<(), StorageError> {
        self.file_of(owner, path)?
            .image
            .fail_with_eio(sectors, target);
        Ok(())
    }

    /// Clear targeted EIO injections on `owner`'s file at `path`.
    pub(crate) fn clear_owner_file_eio(
        &mut self,
        owner: IpAddr,
        path: &str,
        target: EioTarget,
    ) -> Result<(), StorageError> {
        self.file_of(owner, path)?.image.clear_eio(target);
        Ok(())
    }

    /// The file `owner` names `path`.
    ///
    /// # Errors
    ///
    /// [`StorageError::NotFound`] when `owner` has no file at `path`.
    fn file_of(&mut self, owner: IpAddr, path: &str) -> Result<&mut FileState, StorageError> {
        let file_id = self.file_id_of(owner, path)?;
        self.state
            .files
            .get_mut(&file_id)
            .map(|file| &mut **file)
            .ok_or_else(|| not_found(path))
    }

    /// The id of the file `owner` names `path`.
    ///
    /// # Errors
    ///
    /// [`StorageError::NotFound`] when `owner` has no file at `path`.
    pub(super) fn file_id_of(&self, owner: IpAddr, path: &str) -> Result<FileId, StorageError> {
        let (resolved, _) = self
            .resolve_path(owner, path, false)
            .map_err(|_| not_found(path))?;
        self.state
            .path_to_file
            .get(&(owner, resolved))
            .copied()
            .ok_or_else(|| not_found(path))
    }

    /// Whether the fault engine knows `ip` up (always, with no shard book).
    pub(crate) fn fault_machine_up(&self, ip: IpAddr) -> bool {
        self.state.shards.as_ref().is_none_or(|book| book.is_up(ip))
    }

    /// Whether the group of `ip` allows faults of `kind` (every kind with
    /// no shard book).
    pub(crate) fn fault_kind_allowed(&self, ip: IpAddr, kind: crate::engine::Kind) -> bool {
        self.state
            .shards
            .as_ref()
            .is_none_or(|book| book.allows_kind(ip, kind))
    }

    /// Whether no storage fault may touch `owner`'s disk.
    pub(crate) fn machine_immune(&self, owner: IpAddr) -> bool {
        self.state.immune(owner)
    }

    /// A copy of the durable image of `owner`'s file at `path`. Reads no
    /// handle, schedules nothing and draws no randomness.
    pub(crate) fn durable_bytes(&self, owner: IpAddr, path: &str) -> Result<Vec<u8>, StorageError> {
        let file_id = self.file_id_of(owner, path)?;
        self.state
            .files
            .get(&file_id)
            .map(|file| file.image.held_bytes())
            .ok_or_else(|| not_found(path))
    }

    /// Apply `inject` to every file currently named `path`, on whichever
    /// process's disk: a targeted injection is addressed by file and sector,
    /// and a path names one file per process that has it.
    ///
    /// # Errors
    ///
    /// [`StorageError::NotFound`] when no process has a file at `path`.
    fn for_each_file_named(
        &mut self,
        path: &str,
        mut inject: impl FnMut(&mut FileImage),
    ) -> Result<(), StorageError> {
        for file in self.files_named(path)? {
            inject(&mut file.image);
        }
        Ok(())
    }

    /// Every file currently named `path`; see
    /// [`for_each_file_named`](Self::for_each_file_named).
    fn files_named(&mut self, path: &str) -> Result<Vec<&mut FileState>, StorageError> {
        let file_ids: Vec<FileId> = self
            .state
            .path_to_file
            .iter()
            .filter_map(|((owner, name), file_id)| {
                self.resolve_path(*owner, path, false)
                    .ok()
                    .and_then(|(resolved, _)| (name == &resolved).then_some(*file_id))
            })
            .collect();
        let files: Vec<&mut FileState> = self
            .state
            .files
            .iter_mut()
            .filter_map(|(file_id, file)| file_ids.contains(file_id).then_some(file))
            .map(|file| &mut **file)
            .collect();
        if files.is_empty() {
            return Err(not_found(path));
        }
        Ok(files)
    }

    /// Make every directory entry directly under `path` durable.
    ///
    /// This promotes exactly the file and directory entries whose parent is
    /// `path`, in both directions: names created since the last sync become
    /// durable, names deleted or renamed away stop being durable.
    ///
    /// Namespace operations complete without a scheduled event, like `delete`
    /// and `rename`, so this one does too.
    /// The visible names directly under `path`, sorted: every file and
    /// directory whose parent is `path`, durable or not.
    pub(crate) fn list_dir(
        &self,
        path: &str,
        owner_ip: IpAddr,
    ) -> Result<Vec<String>, StorageError> {
        let (directory, _) = self.resolve_path(owner_ip, path, false)?;
        self.require_directory(owner_ip, &directory)?;
        let files = self.state.path_to_file.keys();
        let directories = self.state.directories.iter();
        let names: BTreeSet<String> = files
            .chain(directories)
            .filter(|(owner, entry)| *owner == owner_ip && parent_directory(entry) == directory)
            .map(|(_, entry)| base_name(entry).to_string())
            .collect();
        Ok(names.into_iter().collect())
    }

    /// Make the entries of one directory durable as `synced` has them: the
    /// process's names when the sync was issued. A name that changed since
    /// stays unsynced.
    pub(crate) fn sync_dir(
        &mut self,
        path: &str,
        owner_ip: IpAddr,
        synced: &SyncedNames,
    ) -> (Result<(), StorageError>, StorageActions) {
        let mut actions = StorageActions::default();
        let directory = match self.resolve_path(owner_ip, path, false) {
            Ok((directory, _)) => directory,
            Err(error) => return (Err(error), actions),
        };
        if let Err(error) = self.require_directory(owner_ip, &directory) {
            return (Err(error), actions);
        }
        let probability = self.state.config_for(owner_ip).sync_failure_probability;
        // As for a failed file sync: the engine judges the crash the error
        // may cause, after the coin.
        if probability > 0.0
            && sim_random::<f64>() < probability
            && self.state.crash_error_allowed(owner_ip)
        {
            assert_reachable!("disk: directory sync failed");
            self.record(&directory, StorageFaultKind::SyncFailure, None);
            actions.fault(SimFaultEvent::StorageSyncFault {
                ip: owner_ip.to_string(),
                file_id: u64::MAX,
            });
            return (
                Err(StorageError::Os {
                    file_id: FileId(u64::MAX),
                    code: crate::storage::error::EIO,
                    message: "directory sync failed (simulated I/O error)".to_string(),
                }),
                actions,
            );
        }

        // One process's directory sync commits that process's entries and
        // nobody else's: another disk's metadata is not made durable by it.
        let in_directory = |owner: &IpAddr, entry: &str| {
            *owner == owner_ip && parent_directory(entry) == directory
        };
        let before: BTreeSet<(String, FileId)> = self
            .state
            .durable_paths
            .iter()
            .filter(|((owner, entry), _)| in_directory(owner, entry))
            .map(|((_, entry), file_id)| (entry.clone(), *file_id))
            .collect();
        let after: BTreeSet<(String, FileId)> = synced
            .files
            .iter()
            .filter(|((owner, entry), _)| in_directory(owner, entry))
            .map(|((_, entry), file_id)| (entry.clone(), *file_id))
            .collect();
        self.state
            .durable_paths
            .retain(|(owner, entry), _| !in_directory(owner, entry));
        for (entry, file_id) in &after {
            self.state
                .durable_paths
                .insert((owner_ip, entry.clone()), *file_id);
        }
        // A rename is one journal transaction: committing one side of it
        // commits the other side too, in whichever directory it is. So every
        // file whose entry changed here gets its full set of synced names.
        let touched: BTreeSet<FileId> = before
            .symmetric_difference(&after)
            .map(|(_, file_id)| *file_id)
            .collect();
        if !touched.is_empty() {
            self.state
                .durable_paths
                .retain(|(owner, _), file_id| *owner != owner_ip || !touched.contains(file_id));
            self.state.durable_paths.extend(
                synced
                    .files
                    .iter()
                    .filter(|(_, file_id)| touched.contains(file_id))
                    .map(|(name, file_id)| (name.clone(), *file_id)),
            );
            // A file that lost its last durable name here, with no visible
            // name and no open handle, is gone.
            for file_id in touched {
                self.drop_file_if_unlinked(file_id);
            }
        }
        self.state.settle_strikes(owner_ip);
        self.state
            .durable_directories
            .retain(|(owner, entry)| *owner != owner_ip || parent_directory(entry) != directory);
        self.state.durable_directories.extend(
            synced
                .directories
                .iter()
                .filter(|(_, entry)| parent_directory(entry) == directory)
                .cloned(),
        );
        self.state.forget_deleted_store(owner_ip, &directory);
        (Ok(()), actions)
    }

    /// The files this process owns, in stable order.
    pub(super) fn files_owned_by(&self, ip: IpAddr) -> Vec<FileId> {
        self.state
            .files
            .iter()
            .filter_map(|(file_id, file)| (file.owner_ip == ip).then_some(*file_id))
            .collect()
    }

    pub(crate) fn schedule_read(
        &mut self,
        handle_id: HandleId,
        offset: u64,
        len: usize,
        now: Duration,
    ) -> Result<(OperationId, StorageActions), StorageError> {
        self.set_clock(now);
        self.ensure_readable(handle_id)?;
        let file_id = self.open_file_id(handle_id)?;
        let owner_ip = self.owner_ip(file_id)?;
        let immune = self.file_immune(file_id);
        let len = self.shorten_transfer(owner_ip, len, immune);
        let pending = PendingStorageOp {
            handle_id,
            file_id,
            op_type: PendingOpType::Read,
            offset,
            len,
            data: None,
            owner_ip,
            issued_at: Duration::ZERO,
            wait: Wait::Awaited,
            keys: Vec::new(),
            rest: Vec::new(),
            asked_end: offset,
            sync_point: None,
        };
        if let Some(actions) = self.roll_disk_failure(owner_ip, immune) {
            return self.park_operation(pending, actions);
        }
        let queued = self.transfer_latency(owner_ip, len, false, now);
        self.schedule_operation(
            pending,
            StorageOperation::ReadComplete {
                len: u32::try_from(len).expect("read length fits in u32"),
            },
            queued,
        )
    }

    pub(crate) fn schedule_write(
        &mut self,
        handle_id: HandleId,
        offset: u64,
        mut data: Vec<u8>,
        now: Duration,
    ) -> Result<(OperationId, StorageActions), StorageError> {
        self.set_clock(now);
        self.ensure_writable(handle_id, "write")?;
        let file_id = self.open_file_id(handle_id)?;
        if !data.is_empty() {
            Self::ensure_file_size(file_id, offset.saturating_add(data.len() as u64))?;
        }
        let owner_ip = self.owner_ip(file_id)?;
        let immune = self.file_immune(file_id);
        let parks = self.parks_mutation(owner_ip);
        let mut rest = Vec::new();
        let asked = offset..offset.saturating_add(data.len() as u64);
        if !parks {
            // A boot whose end is decided writes whole: the end was judged
            // without the record that a short write would leave half written.
            let ends = self.state.draining.contains(&owner_ip);
            let mut moved = self.shorten_transfer(owner_ip, data.len(), immune);
            if ends && moved < data.len() {
                assert_reachable!("fault engine: a boot that ends gets no short write");
                moved = data.len();
            }
            if !immune && !ends {
                moved = self.take_last_space((owner_ip, file_id), offset, moved);
            }
            let tail = data.split_off(moved);
            if let Some(file) = self.state.files.get(&file_id) {
                rest = file
                    .image
                    .missed_by(offset.saturating_add(moved as u64), &tail);
            }
        }
        let len = data.len();
        let again = self.state.moved_before(file_id, &asked, len);
        let keys = self.write_keys(file_id, (offset, len), again);
        let pending = PendingStorageOp {
            handle_id,
            file_id,
            op_type: PendingOpType::Write,
            offset,
            len,
            data: Some(data),
            owner_ip,
            issued_at: Duration::ZERO,
            wait: Wait::Awaited,
            keys,
            rest,
            asked_end: asked.end,
            sync_point: None,
        };
        if parks {
            return self.park_operation(pending, StorageActions::default());
        }
        if let Some(actions) = self.roll_disk_failure(owner_ip, immune) {
            return self.park_operation(pending, actions);
        }
        let queued = self.transfer_latency(owner_ip, len, true, now);
        self.schedule_operation(
            pending,
            StorageOperation::WriteComplete {
                len: u32::try_from(len).expect("write length fits in u32"),
            },
            queued,
        )
    }

    /// Schedule a sync. `range` is `None` for a whole-file sync, or the
    /// `(offset, len)` of a range sync (`len > 0`), which flushes only the
    /// sectors of that range.
    pub(crate) fn schedule_sync(
        &mut self,
        handle_id: HandleId,
        range: Option<(u64, usize)>,
        now: Duration,
    ) -> Result<(OperationId, StorageActions), StorageError> {
        self.set_clock(now);
        let file_id = self.open_file_id(handle_id)?;
        let owner_ip = self.owner_ip(file_id)?;
        let immune = self.file_immune(file_id);
        let point = self
            .state
            .files
            .get_mut(&file_id)
            .map(|file| file.image.sync_point(range));
        // A sync pays for the bytes it flushes: the disk is busy writing
        // them back before the flush itself.
        let flushed = point.as_ref().map_or(0, SyncPoint::flushed_bytes);
        let (offset, len) = range.unwrap_or((0, 0));
        let pending = PendingStorageOp {
            handle_id,
            file_id,
            op_type: PendingOpType::Sync,
            offset,
            len,
            data: None,
            owner_ip,
            issued_at: Duration::ZERO,
            wait: Wait::Awaited,
            keys: Vec::new(),
            rest: Vec::new(),
            asked_end: offset,
            sync_point: point,
        };
        if let Some(actions) = self.roll_disk_failure(owner_ip, immune) {
            return self.park_operation(pending, actions);
        }
        let episode = self.update_disk_episode(owner_ip, now);
        let config = self.state.config_for(owner_ip);
        let base = sample_latency(&config.sync_latency);
        let service = service_time(config, flushed, episode);
        let queued = self.enqueue(owner_ip, episode, service, base, now);
        self.schedule_operation(pending, StorageOperation::SyncComplete, queued)
    }

    pub(crate) fn schedule_set_len(
        &mut self,
        handle_id: HandleId,
        new_len: u64,
        now: Duration,
    ) -> Result<(OperationId, StorageActions), StorageError> {
        self.schedule_metadata_write(
            handle_id,
            (PendingOpType::SetLen, "set_len"),
            new_len,
            StorageOperation::SetLenComplete { new_len },
            now,
        )
    }

    /// Refuse a file of `size` bytes above [`MAX_FILE_SIZE`] with `EFBIG`,
    /// as a filesystem does above its own limit.
    fn ensure_file_size(file_id: FileId, size: u64) -> Result<(), StorageError> {
        if size <= MAX_FILE_SIZE {
            return Ok(());
        }
        Err(StorageError::Os {
            file_id,
            code: crate::storage::error::EFBIG,
            message: format!("file too large: {size} bytes, the limit is {MAX_FILE_SIZE}"),
        })
    }

    /// Schedule an `allocate` of `[0, len)` (`fallocate`): a metadata write
    /// like `set_len`. The space check happens when it completes. A `len` of
    /// 0 is `EINVAL`, as on Linux.
    pub(crate) fn schedule_allocate(
        &mut self,
        handle_id: HandleId,
        len: u64,
        now: Duration,
    ) -> Result<(OperationId, StorageActions), StorageError> {
        if len == 0 {
            return Err(StorageError::Os {
                file_id: self.open_file_id(handle_id)?,
                code: crate::storage::error::EINVAL,
                message: "allocate of 0 bytes".into(),
            });
        }
        self.schedule_metadata_write(
            handle_id,
            (PendingOpType::Allocate, "allocate"),
            len,
            StorageOperation::AllocateComplete { len },
            now,
        )
    }

    /// Schedule a metadata write (`set_len`, `allocate`) on a writable
    /// handle. It parks on a failed disk and otherwise honours the disk's
    /// degradation episode (and may enter one) exactly like its siblings.
    fn schedule_metadata_write(
        &mut self,
        handle_id: HandleId,
        (op_type, name): (PendingOpType, &'static str),
        offset: u64,
        operation: StorageOperation,
        now: Duration,
    ) -> Result<(OperationId, StorageActions), StorageError> {
        self.set_clock(now);
        self.ensure_writable(handle_id, name)?;
        let file_id = self.open_file_id(handle_id)?;
        Self::ensure_file_size(file_id, offset)?;
        let owner_ip = self.owner_ip(file_id)?;
        let immune = self.file_immune(file_id);
        let pending = PendingStorageOp {
            handle_id,
            file_id,
            op_type,
            offset,
            len: 0,
            data: None,
            owner_ip,
            issued_at: Duration::ZERO,
            wait: Wait::Awaited,
            keys: Vec::new(),
            rest: Vec::new(),
            asked_end: offset,
            sync_point: None,
        };
        if self.parks_mutation(owner_ip) {
            return self.park_operation(pending, StorageActions::default());
        }
        if let Some(actions) = self.roll_disk_failure(owner_ip, immune) {
            return self.park_operation(pending, actions);
        }
        let queued = self.transfer_latency(owner_ip, 0, true, now);
        self.schedule_operation(pending, operation, queued)
    }

    /// Advance `owner_ip`'s disk episode and sample the latency of one
    /// `len`-byte read or write issued at `now`, queued behind the work the
    /// disk already has.
    fn transfer_latency(
        &mut self,
        owner_ip: IpAddr,
        len: usize,
        is_write: bool,
        now: Duration,
    ) -> Queued {
        let episode = self.update_disk_episode(owner_ip, now);
        let config = self.state.config_for(owner_ip);
        let base = sample_latency(if is_write {
            &config.write_latency
        } else {
            &config.read_latency
        });
        let service = service_time(config, len as u64, episode);
        self.enqueue(owner_ip, episode, service, base, now)
    }

    /// Put one operation in `owner_ip`'s disk queue and return its place in
    /// it, with when it completes (`Queued::at`).
    ///
    /// The disk serves one operation at a time: this one starts when the
    /// disk is free (and a stall has expired), occupies the disk for
    /// `service` ([`Service::end`]), and completes `base` after that. So
    /// 10,000 parallel writes finish one after the other, and a slow disk
    /// builds a backlog, as with the `FoundationDB` `waitUntilDiskReady`.
    /// The disk's slowness multiplies both parts. Draws nothing.
    pub(super) fn enqueue(
        &mut self,
        owner_ip: IpAddr,
        episode: Option<DiskDegradationState>,
        service: Service,
        base: Duration,
        now: Duration,
    ) -> Queued {
        let slow = self.slow_factor(owner_ip);
        let stall_end = match episode {
            Some(DiskDegradationState {
                kind: DiskEpisodeKind::Stall,
                expires_at,
            }) => expires_at,
            _ => now,
        };
        let free_at = self.state.busy_until.get(&owner_ip).copied().unwrap_or(now);
        let start = now.max(free_at).max(stall_end);
        let done = service.end(start, slow);
        self.state.busy_until.insert(owner_ip, done);
        Queued {
            owner_ip,
            issued: now,
            stall_end,
            start,
            service,
            base,
            slow,
            at: done.saturating_add(base.saturating_mul(slow)),
            gone: false,
        }
    }

    /// A write that needs more space than the disk has, when a part of it
    /// fits: on one coin of two it moves that part and returns its length,
    /// as a file system that allocates block by block does, and the caller's
    /// next write meets the full disk. Otherwise it is refused whole, as
    /// where the space of a write is reserved at once.
    ///
    /// The part is not a fault the engine prices: the program gets no error,
    /// and a loop over the rest of its bytes is what a short write asks for
    /// anyway. The coin is drawn only there, so a disk with room draws
    /// nothing. Returns the length to write.
    fn take_last_space(
        &mut self,
        (owner_ip, file_id): (IpAddr, FileId),
        offset: u64,
        len: usize,
    ) -> usize {
        let (Some(capacity), Some(file)) =
            (self.disk_capacity(owner_ip), self.state.files.get(&file_id))
        else {
            return len;
        };
        let held = self.state.file_bytes(owner_ip);
        let fits = |len: usize| capacity.fits(held, file.image.space_needed_for_write(offset, len));
        if fits(len) {
            return len;
        }
        // The part ends at a sector boundary of the file.
        let first = SECTOR_SIZE - usize::try_from(offset % SECTOR_SIZE as u64).unwrap_or(0);
        let ends: Vec<usize> = (first..len).step_by(SECTOR_SIZE).collect();
        let Some(&moved) = ends[..ends.partition_point(|end| fits(*end))].last() else {
            return len;
        };
        if sim_random::<f64>() >= 0.5 {
            return len;
        }
        assert_reachable!("disk: a write took the last space of a disk");
        self.state
            .loose_faults
            .push(SimFaultEvent::StorageWriteFault {
                ip: owner_ip.to_string(),
                file_id: file_id.0,
                write_kind: "short_full".to_string(),
            });
        moved
    }

    /// Shorten one transfer to a deterministic prefix, the way a real
    /// `read`/`write` may move fewer bytes than asked for.
    ///
    /// The coin is drawn only while `short_transfer_probability` is positive,
    /// so a configuration with the family off consumes no randomness. A
    /// one-byte transfer is left alone: the only shorter transfer is zero,
    /// which would mean EOF rather than a short read.
    ///
    /// On an immune machine the draws are made and the transfer stays whole.
    fn shorten_transfer(&mut self, owner_ip: IpAddr, len: usize, immune: bool) -> usize {
        let probability = self.state.config_for(owner_ip).short_transfer_probability;
        if probability <= 0.0 || len <= 1 || sim_random::<f64>() >= probability {
            return len;
        }
        let shortened = sim_random_range(1..len);
        if immune {
            assert_reachable!("storage immunity: a short transfer is refused");
            return len;
        }
        assert_reachable!("disk: transfer moved fewer bytes than requested");
        self.state
            .loose_faults
            .push(SimFaultEvent::StorageShortTransfer {
                ip: owner_ip.to_string(),
                requested: len as u64,
                moved: shortened as u64,
            });
        shortened
    }

    /// Whether no storage fault may touch the file `file_id`: its owner is
    /// immune.
    pub(super) fn file_immune(&self, file_id: FileId) -> bool {
        self.state
            .files
            .get(&file_id)
            .is_some_and(|file| self.state.immune(file.owner_ip))
    }

    /// Whether `owner_ip`'s disk is failed, drawing the failure coin first if
    /// the disk is healthy and the budget allows. A failed disk answers with
    /// the actions to apply (the fault event, on the operation that failed
    /// it); a healthy one answers `None`.
    ///
    /// The coin is drawn only while `disk_failure_probability` is positive, so
    /// a configuration with the family off consumes no randomness here.
    ///
    /// On an immune machine a coin that would fail the disk is refused.
    fn roll_disk_failure(&mut self, owner_ip: IpAddr, immune: bool) -> Option<StorageActions> {
        if self.state.failed_disks.contains(&owner_ip) {
            return Some(StorageActions::default());
        }
        // Floor: one failed disk at a time. The coin never takes a second
        // member of a quorum system down while the first is still hung; a
        // crash or wipe of the first frees the budget.
        if !self.state.failed_disks.is_empty() {
            return None;
        }
        let probability = self.state.config_for(owner_ip).disk_failure_probability;
        if probability <= 0.0 || sim_random::<f64>() >= probability {
            return None;
        }
        if immune {
            assert_reachable!("storage immunity: a disk failure is refused");
            return None;
        }
        // The fault engine: a disk failure damages every copy the machine
        // holds, so it lands only when the rule allows all of them.
        if !self.state.disk_failure_allowed(owner_ip) {
            assert_reachable!("fault engine: a disk failure is refused");
            return None;
        }
        assert_reachable!("disk: failed, every later I/O parks forever");
        Some(self.fail_disk(owner_ip))
    }

    /// The kill of `ip` is decided, and lands a scheduler tick later: from
    /// now on the process changes nothing on its disk (see
    /// [`parks_mutation`](Self::parks_mutation)).
    pub(crate) fn decide_kill(&mut self, ip: IpAddr) {
        self.state.kill_decided.insert(ip);
    }

    /// The boot of `ip` will end with its page cache, and runs until then:
    /// the disk makes none of its writes short from now on.
    pub(crate) fn decide_drain(&mut self, ip: IpAddr) {
        self.state.draining.insert(ip);
    }

    /// A new boot of `ip` starts.
    pub(crate) fn boot_starts(&mut self, ip: IpAddr) {
        self.state.draining.remove(&ip);
    }

    /// Whether a change to `ip`'s disk submitted now parks because the kill
    /// of the machine is decided. The kill was judged on the disk of that
    /// moment: a change that counted after it would cost a copy that nobody
    /// judged. A sync of a file does not park: it can only make bytes durable
    /// that the kill was judged to lose.
    pub(super) fn parks_mutation(&self, ip: IpAddr) -> bool {
        let parks = self.state.kill_decided.contains(&ip);
        if parks {
            assert_reachable!("disk: a change after a decided kill never reaches the disk");
        }
        parks
    }

    /// Register `pending` as in flight without scheduling its completion.
    ///
    /// The operation stays `Pending` for good: nothing in the engine will ever
    /// resolve it. It leaves `pending_ops` only when its future is dropped
    /// (`cancel_operation`: a parked mutation never lands, so it is removed
    /// like a read), when a crash or wipe of the owning process fails
    /// the handle's operations, or at simulation shutdown. It samples no
    /// latency and enters no episode, so a hung I/O draws nothing.
    fn park_operation(
        &mut self,
        mut pending: PendingStorageOp,
        actions: StorageActions,
    ) -> Result<(OperationId, StorageActions), StorageError> {
        pending.wait = Wait::Parked;
        let operation_id = self.register_operation(pending)?;
        Ok((operation_id, actions))
    }

    fn schedule_operation(
        &mut self,
        pending: PendingStorageOp,
        operation: StorageOperation,
        queued: Queued,
    ) -> Result<(OperationId, StorageActions), StorageError> {
        let handle_id = pending.handle_id;
        let operation_id = self.register_operation(pending)?;
        self.state.queued.insert(operation_id, queued);
        let mut actions = StorageActions::default();
        actions.schedule(
            queued.at,
            StorageEvent::new(operation_id, Some(handle_id), operation),
        );
        Ok((operation_id, actions))
    }

    /// `operation_id` leaves the in-flight set. If the disk has not finished
    /// serving it (a cancel, a crash), the disk time it took stays in the
    /// queue, as in `busy_until`: its record stays, marked gone, until that
    /// time has passed, so a replay counts it but never moves it.
    pub(super) fn leave_queue(&mut self, operation_id: OperationId) {
        let now = self.state.clock;
        let Some(queued) = self.state.queued.get_mut(&operation_id) else {
            return;
        };
        if queued.done() > now {
            queued.gone = true;
        } else {
            self.state.queued.remove(&operation_id);
        }
        let gone = self
            .state
            .queued
            .values()
            .filter(|queued| queued.gone)
            .count();
        if gone > 64 && gone * 2 > self.state.queued.len() {
            self.state
                .queued
                .retain(|_, queued| !queued.gone || queued.done() > now);
        }
    }

    fn register_operation(
        &mut self,
        mut pending: PendingStorageOp,
    ) -> Result<OperationId, StorageError> {
        let operation_id = OperationId(self.state.next_operation_id);
        self.state.next_operation_id += 1;
        let handle = self.open_handle_mut(pending.handle_id)?;
        handle.pending_ops.insert(operation_id);
        let now = self.state.clock;
        pending.issued_at = now;
        self.state
            .activity
            .entry(pending.owner_ip)
            .or_default()
            .start(now);
        self.state.pending_ops.insert(operation_id, pending.into());
        Ok(operation_id)
    }

    /// Remove one operation from the in-flight set, ending its disk activity.
    fn take_pending(&mut self, operation_id: OperationId) -> Option<PendingStorageOp> {
        let pending = self.state.pending_ops.remove(&operation_id)?;
        self.leave_queue(operation_id);
        let now = self.state.clock;
        self.state
            .activity
            .get_mut(&pending.owner_ip)
            .expect("an in-flight operation has disk activity")
            .finish(now);
        Some(pending.into_inner())
    }

    /// Count one completed read or write in its disk's activity.
    fn count_transfer(&mut self, pending: &PendingStorageOp) {
        let now = self.state.clock;
        let activity = self.state.activity.entry(pending.owner_ip).or_default();
        let took = now.saturating_sub(pending.issued_at);
        let bytes = u64::try_from(pending.len).unwrap_or(u64::MAX);
        match pending.op_type {
            PendingOpType::Read => {
                activity.reads += 1;
                activity.read_bytes = activity.read_bytes.saturating_add(bytes);
                activity.read_time += took;
            }
            PendingOpType::Write => {
                activity.writes += 1;
                activity.write_bytes = activity.write_bytes.saturating_add(bytes);
                activity.write_time += took;
            }
            PendingOpType::Sync | PendingOpType::SetLen | PendingOpType::Allocate => {}
        }
    }

    /// Set the engine's clock to the caller's `now`: the scheduler's clock
    /// for a completion, or the local clock of the polling process for a
    /// submit (see [`StorageState::clock`](super::state::StorageState)).
    pub(crate) fn set_clock(&mut self, now: Duration) {
        self.state.clock = now;
    }

    /// Set the disk slowness of `ip` (1 is healthy).
    ///
    /// A disk that gets faster serves the rest of its queue at the new
    /// speed. The queue is replayed from `now` (the scheduler's clock) in
    /// the order the disk started it: an operation in service finishes what
    /// is left of its service at the new speed, the next ones start when the
    /// disk is free again (never before they were issued, and never before
    /// the stall they waited for ends), and an operation past its service
    /// finishes what is left of its latency at the new speed. Work priced at
    /// a slowness below the new one keeps its own. No completion moves
    /// later and the order of service stays the same, so the queue a gray
    /// failure built does not outlive it. The caller moves the returned
    /// completions in the scheduler. A disk that gets slower changes only
    /// what it is asked next.
    pub(crate) fn set_slow_factor(
        &mut self,
        ip: IpAddr,
        factor: u32,
        now: Duration,
    ) -> Vec<Reprice> {
        let from = self.slow_factor(ip);
        let to = factor.max(1);
        if to == 1 {
            self.state.slow_factors.remove(&ip);
        } else {
            self.state.slow_factors.insert(ip, to);
        }
        if to >= from {
            return Vec::new();
        }
        let reprices = self.replay_queue(ip, to, now);
        if !reprices.is_empty() {
            assert_reachable!("disk: a faster disk repriced the work it had queued");
        }
        reprices
    }

    /// Replay `ip`'s disk queue from `now` at slowness `to` (see
    /// [`set_slow_factor`](Self::set_slow_factor)); `from` is the slowness
    /// the disk had until now.
    fn replay_queue(&mut self, ip: IpAddr, to: u32, now: Duration) -> Vec<Reprice> {
        let state = &mut self.state;
        state
            .queued
            .retain(|_, queued| !queued.gone || queued.done() > now);
        let mut order = state
            .queued
            .iter()
            .filter(|(_, queued)| queued.owner_ip == ip)
            .map(|(&id, queued)| (queued.start, id))
            .collect::<Vec<_>>();
        order.sort_unstable();
        let mut reprices = Vec::new();
        let mut free = now;
        let mut in_service = false;
        for (_, id) in order {
            let queued = state.queued.get_mut(&id).expect("listed from the queue");
            let rate = queued.slow.min(to);
            let done = queued.done();
            let new_at = if done <= now {
                // Past its service: only its latency is left.
                let left = rescale(queued.at.saturating_sub(now), queued.slow, rate);
                (queued.start, queued.service) = (done, Service::default());
                now.saturating_add(left)
            } else {
                if queued.start < now {
                    // At the same speed, the work it started stays as it is.
                    if rate < queued.slow {
                        queued.service = queued.service.rest(queued.start, now, queued.slow);
                        queued.start = now;
                    }
                } else {
                    queued.start = free.max(queued.issued).max(queued.stall_end);
                }
                let new_done = queued.service.end(queued.start, rate);
                in_service = true;
                free = free.max(new_done);
                new_done.saturating_add(queued.base.saturating_mul(rate))
            };
            let new_at = new_at.min(queued.at);
            queued.slow = rate;
            if new_at < queued.at {
                queued.at = new_at;
                if !queued.gone {
                    reprices.push((id, new_at));
                }
            }
        }
        // Every operation the disk still serves, gone or not, has a record,
        // so the replayed queue ends the disk's work.
        if in_service && let Some(busy) = state.busy_until.get_mut(&ip) {
            *busy = (*busy).min(free);
        }
        reprices
    }

    /// The disk slowness of `ip` (1 is healthy).
    pub(crate) fn slow_factor(&self, ip: IpAddr) -> u32 {
        self.state.slow_factors.get(&ip).copied().unwrap_or(1)
    }

    /// The machines with a disk slowness on record.
    pub(crate) fn slow_ips(&self) -> impl Iterator<Item = IpAddr> + '_ {
        self.state.slow_factors.keys().copied()
    }

    /// Forget every disk slowness: every disk is healthy again.
    ///
    /// Every queue drains at the healthy speed from `now` (see
    /// [`set_slow_factor`](Self::set_slow_factor)).
    pub(crate) fn clear_slow_factors(&mut self, now: Duration) -> Vec<Reprice> {
        let slow = self.state.slow_factors.keys().copied().collect::<Vec<_>>();
        let mut reprices = Vec::new();
        for ip in slow {
            reprices.extend(self.set_slow_factor(ip, 1, now));
        }
        reprices
    }

    /// The disk counters of `ip` at `now` (see [`DiskActivity`]).
    pub(crate) fn disk_counters(&self, ip: IpAddr, now: Duration) -> moonpool_core::DiskCounters {
        let activity = self.state.activity.get(&ip).copied().unwrap_or_default();
        moonpool_core::DiskCounters {
            device: SIM_DISK_DEVICE.to_string(),
            io_ticks: activity.io_ticks(now),
            in_flight: activity.in_flight,
            reads: activity.reads,
            writes: activity.writes,
            read_bytes: activity.read_bytes,
            write_bytes: activity.write_bytes,
            read_time: activity.read_time,
            write_time: activity.write_time,
        }
    }

    pub(crate) fn handle_event(&mut self, event: StorageEvent) -> StorageActions {
        if event.handle_id().is_none() {
            return self.complete_namespace(event.operation_id());
        }
        let mut actions = StorageActions::default();
        let Some(pending) = self.take_pending(event.operation_id()) else {
            return actions;
        };
        if Some(pending.handle_id) != event.handle_id() {
            tracing::warn!(
                operation_id = ?event.operation_id(),
                expected_handle = ?pending.handle_id,
                actual_handle = ?event.handle_id(),
                "storage completion targeted the wrong handle"
            );
            // Put it back in flight: the completion was not for this handle.
            let operation_id = event.operation_id();
            self.state
                .activity
                .entry(pending.owner_ip)
                .or_default()
                .start(self.state.clock);
            self.state.pending_ops.insert(operation_id, pending.into());
            return actions;
        }
        if let Some(handle) = self.state.handles.get_mut(&pending.handle_id) {
            handle.pending_ops.remove(&event.operation_id());
        }
        let detached = pending.is_detached();
        let handle_id = pending.handle_id;

        if matches!(
            (pending.op_type, event.operation()),
            (PendingOpType::Read, StorageOperation::ReadComplete { .. })
                | (PendingOpType::Write, StorageOperation::WriteComplete { .. })
        ) {
            self.count_transfer(&pending);
        }
        let result = match (pending.op_type, event.operation()) {
            (PendingOpType::Read, StorageOperation::ReadComplete { .. }) => {
                self.complete_read(&pending, &mut actions)
            }
            (PendingOpType::Write, StorageOperation::WriteComplete { .. }) => {
                let mut pending = pending;
                let data = pending.data.take();
                // The disk still has to put the bytes down. A price that it asks
                // for before reads the disks, and must see this write on its
                // way: `complete_write` takes it off the list with its bytes.
                self.state
                    .pending_ops
                    .insert(event.operation_id(), pending.clone().into());
                pending.data = data;
                let written = (pending.owner_ip, pending.keys.clone());
                let bytes = pending.offset..pending.offset.saturating_add(pending.len as u64);
                let path = self.state.files.get(&pending.file_id);
                let path = path.map_or_default(|file| file.path.clone());
                let result = self.complete_write(event.operation_id(), pending, &mut actions);
                self.state.pending_ops.remove(&event.operation_id());
                // A full disk took nothing, and the program trims what the
                // batch left.
                let full = |error: &StorageError| {
                    matches!(
                        error,
                        StorageError::Os {
                            code: crate::storage::error::ENOSPC,
                            ..
                        }
                    )
                };
                if result.as_ref().is_err_and(|error| !full(error)) {
                    self.state.note_refused(&written);
                    self.state.unit_refused(written.0, &path, &bytes);
                }
                result
            }
            (PendingOpType::Sync, StorageOperation::SyncComplete) => self
                .complete_sync(&pending, &mut actions)
                .map(|()| StorageCompletion::Unit),
            (PendingOpType::SetLen, StorageOperation::SetLenComplete { new_len }) => self
                .complete_set_len(&pending, new_len)
                .map(|()| StorageCompletion::Unit),
            (PendingOpType::Allocate, StorageOperation::AllocateComplete { len }) => self
                .complete_allocate(&pending, len, &mut actions)
                .map(|()| StorageCompletion::Unit),
            _ => Err(StorageError::InvalidOperation {
                operation_id: event.operation_id(),
            }),
        };
        if detached {
            // Its future is gone: the effect is on the file, and there is
            // nobody to hand the result to.
            assert_reachable!("disk: a dropped mutation landed with no waiter");
            self.release_closed_handle(handle_id);
        } else {
            self.results.insert(event.operation_id(), result);
        }
        actions.wakes.push(self.wakers.take(&event.operation_id()));
        actions
    }

    /// Forget a handle closed while dropped mutations were still landing,
    /// once the last of them has landed.
    fn release_closed_handle(&mut self, handle_id: HandleId) {
        let Some(handle) = self.state.handles.get(&handle_id) else {
            return;
        };
        if handle.is_closed && handle.pending_ops.is_empty() {
            let file_id = handle.file_id;
            self.state.handles.remove(&handle_id);
            self.drop_file_if_unlinked(file_id);
        }
    }

    /// Plant a random latent fault on one sector.
    pub(super) fn plant_latent(&mut self, file_id: FileId, sector: u64) {
        if let Some(file) = self.state.files.get_mut(&file_id) {
            file.image.plant_latent(sector);
        }
    }

    /// Mark sectors a random fault left holding the wrong bytes.
    pub(super) fn mark_damaged(&mut self, file_id: FileId, sectors: Range<u64>) {
        if let Some(file) = self.state.files.get_mut(&file_id) {
            file.image.mark_damaged(sectors);
        }
    }

    /// Mark the bytes a random fault left wrong.
    pub(super) fn mark_damaged_bytes(&mut self, file_id: FileId, bytes: Range<u64>) {
        if let Some(file) = self.state.files.get_mut(&file_id) {
            file.image.mark_damaged_bytes(bytes);
        }
    }

    /// Record one injected fault against a path.
    pub(super) fn record(
        &mut self,
        path: &str,
        kind: StorageFaultKind,
        sectors: Option<Range<u64>>,
    ) {
        self.state.record_fault(StorageFaultRecord {
            path: path.to_string(),
            kind,
            sectors,
        });
    }

    pub(crate) fn poll_operation(
        &mut self,
        operation_id: OperationId,
        waker: &Waker,
    ) -> Poll<Result<StorageCompletion, StorageError>> {
        if let Some(result) = self.results.remove(&operation_id) {
            return Poll::Ready(result);
        }
        if self.state.pending_ops.contains_key(&operation_id)
            || self.namespace_in_flight(operation_id)
        {
            self.wakers.register(operation_id, waker);
            Poll::Pending
        } else {
            Poll::Ready(Err(StorageError::InvalidOperation { operation_id }))
        }
    }

    /// The future waiting on `operation_id` was dropped.
    ///
    /// A dropped read is cancelled: its completion is unscheduled and nothing
    /// is left of it. A dropped mutation (write, sync, `set_len`) still lands,
    /// as on every real backend: it is detached and its completion applies
    /// the effect at its scheduled time, unless the
    /// [`dropped_mutation_discard_probability`] coin says it never reached
    /// the device. A mutation parked on a failed disk, or after the kill of its
    /// machine was decided, never completes either way, so it is removed like
    /// a read.
    ///
    /// [`dropped_mutation_discard_probability`]: StorageConfiguration::dropped_mutation_discard_probability
    pub(crate) fn cancel_operation(&mut self, operation_id: OperationId) -> StorageActions {
        let mut actions = StorageActions::default();
        // An open that completed with nobody left to take its handle: close
        // the handle, or it would stay open for good.
        if let Some(Ok(StorageCompletion::Opened(handle_id))) = self.results.remove(&operation_id) {
            actions.absorb(self.close_handle(handle_id));
        }
        self.wakers.take(&operation_id);
        if !self.drop_namespace(operation_id, &mut actions) {
            self.drop_operation(operation_id, &mut actions);
        }
        actions
    }

    /// Detach or discard one in-flight operation whose waiter is gone.
    fn drop_operation(&mut self, operation_id: OperationId, actions: &mut StorageActions) {
        let Some(pending) = self.state.pending_ops.get(&operation_id) else {
            return;
        };
        if pending.is_detached() {
            return;
        }
        if pending.op_type.is_mutation() && pending.wait != Wait::Parked {
            let probability = self
                .state
                .config_for(pending.owner_ip)
                .dropped_mutation_discard_probability;
            let file_id = pending.file_id;
            // The coin is drawn first, so immunity never shifts the stream.
            if probability <= 0.0 || sim_random::<f64>() >= probability || self.file_immune(file_id)
            {
                assert_reachable!("disk: a dropped mutation still lands");
                if let Some(pending) = self.state.pending_ops.get_mut(&operation_id) {
                    pending.wait = Wait::Detached;
                }
                return;
            }
            assert_reachable!("disk: a dropped mutation never reached the device");
            actions.fault(SimFaultEvent::StorageMutationDiscarded {
                ip: pending.owner_ip.to_string(),
                file_id: file_id.0,
            });
        }
        if let Some(pending) = self.take_pending(operation_id) {
            if let Some(handle) = self.state.handles.get_mut(&pending.handle_id) {
                handle.pending_ops.remove(&operation_id);
            }
            actions.cancel(operation_id);
        }
    }

    pub(crate) fn fail_scheduled_operation(&mut self, operation_id: OperationId) -> WakeBatch {
        if let Some(wakes) = self.fail_scheduled_namespace(operation_id) {
            return wakes;
        }
        let Some(pending) = self.take_pending(operation_id) else {
            return WakeBatch::default();
        };
        if let Some(handle) = self.state.handles.get_mut(&pending.handle_id) {
            handle.pending_ops.remove(&operation_id);
        }
        if !pending.is_detached() {
            self.results.insert(
                operation_id,
                Err(StorageError::ScheduleFailed { operation_id }),
            );
        }
        let mut wakes = WakeBatch::default();
        wakes.push(self.wakers.take(&operation_id));
        wakes
    }

    /// Drop the clean cached pages of the file `handle_id` names
    /// ([`FileImage::drop_cache`]). A direct-I/O handle drops them too: the
    /// image strands a failed writeback whatever the handle.
    pub(crate) fn drop_cache(&mut self, handle_id: HandleId) -> Result<(), StorageError> {
        let file_id = self.open_file_id(handle_id)?;
        let file = self
            .state
            .files
            .get(&file_id)
            .ok_or(StorageError::InvalidFileHandle { handle_id })?;
        let (owner_ip, path) = (file.owner_ip, file.path.clone());
        let before = file.image.keys().clone();
        let weigh = self.state.weigher(owner_ip, &path);
        let Some(file) = self.state.files.get_mut(&file_id) else {
            return Err(StorageError::InvalidFileHandle { handle_id });
        };
        let dropped = file.image.drop_cache(&weigh);
        for sector in dropped.lost_synced {
            self.state.record_fault(StorageFaultRecord {
                path: path.clone(),
                kind: StorageFaultKind::LostSyncedWrite,
                sectors: Some(sector..sector + 1),
            });
        }
        let dropped = dropped.sectors.into_iter().collect();
        self.state.take_back_writes(file_id, &dropped);
        self.state.settle_given_away(file_id);
        self.state.note_taken_from(owner_ip, file_id, &before);
        Ok(())
    }

    pub(crate) fn file_size(&self, handle_id: HandleId) -> Result<u64, StorageError> {
        let file_id = self.open_file_id(handle_id)?;
        self.state
            .files
            .get(&file_id)
            .map(|file| file.image.size())
            .ok_or(StorageError::InvalidFileHandle { handle_id })
    }

    /// Close `handle_id`. Its in-flight operations follow the dropped-future
    /// rule ([`cancel_operation`](Self::cancel_operation)): reads are
    /// cancelled, mutations land unless discarded. A handle with mutations
    /// still landing stays known, closed, until the last one lands.
    pub(crate) fn close_handle(&mut self, handle_id: HandleId) -> StorageActions {
        let mut actions = StorageActions::default();
        let Some(handle) = self.state.handles.get_mut(&handle_id) else {
            return actions;
        };
        handle.is_closed = true;
        let operation_ids = handle.pending_ops.iter().copied().collect::<Vec<_>>();
        for operation_id in operation_ids {
            self.results.remove(&operation_id);
            actions.wakes.push(self.wakers.take(&operation_id));
            self.drop_operation(operation_id, &mut actions);
        }
        self.state.note_closed(handle_id);
        self.state.unit_file_closed(handle_id);
        // The last handle on an unlinked file frees its image.
        self.release_closed_handle(handle_id);
        actions
    }

    /// Crash `ip`'s storage: resolve every unsynced write through the crash
    /// model and fail the process's in-flight I/O.
    ///
    /// A crash reboots the process onto the *same* disk, so a disk-degradation
    /// episode in force carries over: a stall that started before the crash
    /// still has to be waited out after it. The failed-disk mark is the one
    /// exception and is cleared: a failed disk has no expiry, and keeping it
    /// would park every operation of the rebooted process forever — a
    /// permanent partition rather than a fault. A wipe
    /// ([`wipe_process`](Self::wipe_process)) replaces the disk and clears both.
    pub(crate) fn simulate_crash(&mut self, ip: IpAddr, close_files: bool) -> StorageActions {
        let actions = self.crash_process(ip, close_files, false);
        // A delete or a truncation that the crash undid uses its space again.
        self.size_holds(ip, self.state.file_bytes(ip));
        actions
    }

    /// A kill that keeps the page cache: the process dies, the machine does
    /// not, so every unsynced write and directory entry lands as written,
    /// and a sector that a failed writeback stranded stays in the cache
    /// (see [`FileImage::keep_cache`]). Otherwise as
    /// [`simulate_crash`](Self::simulate_crash). Draws nothing.
    pub(crate) fn simulate_kill_keep_cache(&mut self, ip: IpAddr) -> StorageActions {
        self.crash_process(ip, true, true)
    }

    /// A kill of `ip` that leaves its disk alone: a graceful reboot whose
    /// grace ran out, or a restart in place. The disk keeps every write and
    /// name the process made, synced or not, as when a process exits; only
    /// the I/O of the boot that is still in flight ends here, failed, and
    /// its handles close. Without this, an operation whose future the kill
    /// dropped would still land later, in the lifetime of the next boot: a
    /// file the dead boot was creating would appear while the new boot
    /// formats the same directory. A real kernel settles a process's
    /// system calls before the process is gone. Draws nothing.
    pub(crate) fn simulate_exit(&mut self, ip: IpAddr) -> StorageActions {
        let file_ids = self.files_owned_by(ip);
        let mut actions = StorageActions::default();
        self.state.kill_decided.remove(&ip);
        self.state.leave_short_writes(ip);
        // The boot ends: the writes its declarations wait for never come.
        self.state.note_pending_cut(ip);
        self.state.records.crashed(ip);
        self.end_in_flight_io(ip, &file_ids, true, &mut actions);
        actions
    }

    /// End the in-flight I/O of `ip`'s boot: no namespace operation and no
    /// operation on a handle of its files takes effect any more. With
    /// `close_files`, every handle closes too, so an unlinked file the
    /// process still held is gone with it. What the boot read wrong from a
    /// disk that is right ends here too ([`FileState::end_boot`]).
    fn end_in_flight_io(
        &mut self,
        ip: IpAddr,
        file_ids: &[FileId],
        close_files: bool,
        actions: &mut StorageActions,
    ) {
        for file_id in file_ids {
            if let Some(file) = self.state.files.get_mut(file_id) {
                file.end_boot();
            }
        }
        self.fail_namespace_ops(ip, actions);
        let handle_ids = self
            .state
            .handles
            .iter()
            .filter_map(|(id, handle)| file_ids.contains(&handle.file_id).then_some(*id))
            .collect::<Vec<_>>();
        for handle_id in handle_ids {
            self.fail_handle_operations(handle_id, actions, close_files);
        }
        if close_files {
            for file_id in file_ids {
                self.drop_file_if_unlinked(*file_id);
            }
        }
    }

    fn crash_process(&mut self, ip: IpAddr, close_files: bool, keep_cache: bool) -> StorageActions {
        // The reboot replaces a failed disk; the operations it parked are
        // failed below with the rest of the process's in-flight I/O.
        self.state.failed_disks.remove(&ip);
        self.state.kill_decided.remove(&ip);
        let config = self.state.config_for(ip).clone();
        let armed = self.state.barrier_violation_armed;
        let file_ids = self.files_owned_by(ip);
        let written = self.state.keys_on(ip);
        let mut sector_events = Vec::new();
        // Per file: the durable keys before the crash, and the sectors that
        // keep an unsynced write.
        let mut kept_new = Vec::new();
        // First decide which names survive so the same crash's fault mask and
        // reports use the name that actually remains on this process's disk.
        // Keep every original image until the byte-crash oracle has checked it.
        self.resolve_namespace_crash(ip, keep_cache);
        let fresh = if keep_cache {
            BTreeMap::new()
        } else {
            self.state.fresh_sectors(ip)
        };
        let fresh_latent = keep_cache || self.state.fresh_latent_allowed(ip, &config, &fresh);
        // Resolve each file's unsynced writes through the crash model, in
        // stable file order.
        for file_id in &file_ids {
            let Some(path) = self.state.files.get(file_id).map(|file| file.path.clone()) else {
                continue;
            };
            let weigh = self.state.weigher(ip, &path);
            let Some(file) = self.state.files.get_mut(file_id) else {
                continue;
            };
            let durable_before = file.image.durable_size();
            let keys_before = (!keep_cache).then(|| file.image.durable_keys().clone());
            let report = if keep_cache {
                // The page cache lives on, and with it a writeback error no
                // handle saw yet.
                file.image.keep_cache(&path, armed)
            } else {
                // The reboot starts with an empty page cache: no error is
                // pending.
                file.writeback.reported = file.writeback.count;
                let none = BTreeSet::new();
                file.image.crash_with(
                    &path,
                    &config,
                    (armed, fresh_latent),
                    &weigh,
                    fresh.get(file_id).unwrap_or(&none),
                )
            };
            let taken = if keep_cache {
                BTreeSet::new()
            } else {
                self.state.mark_torn_copies(ip, *file_id, &report);
                if let Some(file) = self.state.files.get(file_id) {
                    // Before the disk takes the old bytes back: a length that
                    // the crash kept can end in one of those sectors.
                    let kept = super::half_written::sectors_kept(&report);
                    self.state
                        .records
                        .kept_new((*file_id, &file.image), durable_before, &kept);
                }
                super::half_written::sectors_taken_back(&report)
            };
            self.state.take_back_writes(*file_id, &taken);
            self.settle_crashed_file(*file_id, durable_before, keep_cache, &report);
            for sector in &report.lost_synced {
                self.state.record_fault(StorageFaultRecord {
                    path: path.clone(),
                    kind: StorageFaultKind::LostSyncedWrite,
                    sectors: Some(*sector..*sector + 1),
                });
            }
            if let Some(event) = crash_sectors_event(ip, &report) {
                sector_events.push(event);
            }
            if let Some(keys) = keys_before {
                kept_new.push((*file_id, keys, super::half_written::sectors_kept(&report)));
            }
            self.state.crash_reports.push(report);
        }

        self.state.leave_short_writes(ip);
        self.collect_unreachable_files(ip);
        // The boot ends here, once the crash has resolved the disk: the
        // writes its declarations wait for never come. Not before: the
        // crash judges each lost name and torn sector against the rule,
        // and those judgements read the disk as it is with the crash still
        // to come (priced with its decision). A declaration abandoned
        // first would make the cache's bytes past the durable end, which
        // the crash drops, read as damage with no key.
        self.state.note_taken(ip, &written);
        self.state.note_pending_cut(ip);
        self.state.records.crashed(ip);
        // What the crash tore, the boot never finished writing: those
        // declarations are abandoned.
        let torn = self.torn_declarations(ip);
        // A sector that kept a torn write shows what that write replaced,
        // damaged: neither version is on the disk.
        for (file_id, before, sectors) in kept_new {
            if let Some(file) = self.state.files.get_mut(&file_id) {
                for sector in sectors {
                    file.image
                        .lose_replaced(sector, &before, |key| torn.contains(&split_key(key).0));
                }
            }
        }
        self.state.records.abandon(torn);
        self.state.note_owners_of_lost_entries(ip);
        // A name that the crash kept is on the disk now, and so is its store.
        self.state.settle_strikes(ip);

        let mut actions = StorageActions::default();
        self.end_in_flight_io(ip, &file_ids, close_files, &mut actions);
        actions.fault(SimFaultEvent::StorageCrash { ip: ip.to_string() });
        for event in sector_events {
            actions.fault(event);
        }
        actions
    }

    /// The crash of `report` resolved the file `file_id`, which had
    /// `durable_before` durable bytes: settle what the cache that a kill kept
    /// made durable, or note the garbage, and clip the units of writes there.
    fn settle_crashed_file(
        &mut self,
        file_id: FileId,
        durable_before: u64,
        keep_cache: bool,
        report: &FileCrashReport,
    ) {
        if keep_cache {
            // The cache is on the disk now, as after a sync, but for what a
            // failed writeback stranded.
            self.state.settle_given_away(file_id);
        } else {
            self.state.note_garbage(file_id, durable_before, report);
        }
        self.state.clip_units(file_id);
    }

    /// The declarations that the crash of `ip` tore, on the disk as it left it.
    fn torn_declarations(&self, ip: IpAddr) -> Vec<u64> {
        let images: Vec<&crate::storage::image::FileImage> = self
            .state
            .path_to_file
            .range((ip, String::new())..)
            .take_while(|((owner, _), _)| *owner == ip)
            .filter_map(|(_, file_id)| self.state.files.get(file_id).map(|file| &file.image))
            .collect();
        self.state.records.torn(images)
    }

    /// Wipe `ip`'s storage: the process reboots onto a replacement disk.
    ///
    /// The replacement carries nothing of the old disk: every file, name and
    /// directory is gone, and so are the failed-disk mark and any
    /// disk-degradation episode in force (a crash, by contrast, keeps the
    /// episode — see [`simulate_crash`](Self::simulate_crash)).
    pub(crate) fn wipe_process(&mut self, ip: IpAddr) -> StorageActions {
        self.state.failed_disks.remove(&ip);
        self.state.kill_decided.remove(&ip);
        self.state.draining.remove(&ip);
        self.state.records.crashed(ip);
        self.state.claims.remove(&ip);
        self.state.families.remove(&ip);
        self.state
            .kept_owners
            .retain(|((owner, _), _)| *owner != ip);
        self.state.given_up.remove(&ip);
        self.state.cut_files.retain(|(owner, _), _| *owner != ip);
        self.state.wipe_units(ip);
        self.state.disk_episodes.remove(&ip);
        self.state.busy_until.remove(&ip);
        self.state.queued.retain(|_, queued| queued.owner_ip != ip);
        self.state.focus.remove(&ip);
        self.state.lost_entries.retain(|(owner, _), _| *owner != ip);
        let files = self
            .state
            .files
            .iter()
            .filter(|(_, file)| file.owner_ip == ip)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        let mut actions = StorageActions::default();
        self.fail_namespace_ops(ip, &mut actions);
        self.state.path_to_file.retain(|(owner, _), _| *owner != ip);
        self.state.sockets.retain(|_, owner| *owner != ip);
        self.state
            .durable_paths
            .retain(|(owner, _), _| *owner != ip);
        self.state.directories.retain(|(owner, _)| *owner != ip);
        self.state
            .durable_directories
            .retain(|(owner, _)| *owner != ip);
        for file_id in files {
            self.state.files.remove(&file_id);
            self.invalidate_file_handles(file_id, &mut actions);
        }
        actions.fault(SimFaultEvent::StorageWipe { ip: ip.to_string() });
        actions
    }

    pub(crate) fn shutdown(&mut self) -> StorageActions {
        let mut actions = StorageActions::default();
        for (operation_id, result) in &mut self.results {
            *result = Err(StorageError::SimulationShutdown {
                operation_id: *operation_id,
            });
        }
        let operation_ids = self.state.pending_ops.keys().copied().collect::<Vec<_>>();
        for operation_id in operation_ids {
            let Some(pending) = self.take_pending(operation_id) else {
                continue;
            };
            if let Some(handle) = self.state.handles.get_mut(&pending.handle_id) {
                handle.pending_ops.remove(&operation_id);
                handle.is_closed = true;
            }
            // A dropped mutation still scheduled at shutdown never lands, and
            // nobody waits for its result.
            if !pending.is_detached() {
                self.results.insert(
                    operation_id,
                    Err(StorageError::SimulationShutdown { operation_id }),
                );
            }
            actions.cancel(operation_id);
            actions.wakes.push(self.wakers.take(&operation_id));
        }
        self.shut_down_namespace_ops(&mut actions);
        for handle in self.state.handles.values_mut() {
            handle.is_closed = true;
        }
        actions
            .wakes
            .extend(self.wakers.drain().map(|(_, waker)| waker));
        actions
    }

    fn fail_handle_operations(
        &mut self,
        handle_id: HandleId,
        actions: &mut StorageActions,
        close_handle: bool,
    ) {
        let Some(handle) = self.state.handles.get_mut(&handle_id) else {
            return;
        };
        let file_id = handle.file_id;
        let operation_ids = std::mem::take(&mut handle.pending_ops);
        handle.is_closed |= close_handle;
        for operation_id in operation_ids {
            // A dropped mutation still in flight dies with the process like
            // any other in-flight operation; nobody waits for its result.
            let detached = self
                .take_pending(operation_id)
                .is_some_and(|pending| pending.is_detached());
            if !detached {
                self.results.insert(
                    operation_id,
                    Err(StorageError::OperationInterrupted {
                        operation_id,
                        file_id,
                    }),
                );
            }
            actions.cancel(operation_id);
            actions.wakes.push(self.wakers.take(&operation_id));
        }
    }

    /// Destroy every handle on `file_id`: the file's bytes are gone (a
    /// wipe), so no handle can keep reaching them.
    fn invalidate_file_handles(&mut self, file_id: FileId, actions: &mut StorageActions) {
        let handle_ids = self
            .state
            .handles
            .iter()
            .filter_map(|(id, handle)| (handle.file_id == file_id).then_some(*id))
            .collect::<Vec<_>>();
        for handle_id in handle_ids {
            self.fail_handle_operations(handle_id, actions, true);
            self.state.handles.remove(&handle_id);
        }
    }

    fn open_handle(&self, handle_id: HandleId) -> Result<&HandleState, StorageError> {
        let handle = self
            .state
            .handles
            .get(&handle_id)
            .ok_or(StorageError::InvalidFileHandle { handle_id })?;
        if handle.is_closed {
            return Err(StorageError::FileClosed { handle_id });
        }
        Ok(handle)
    }

    fn open_handle_mut(&mut self, handle_id: HandleId) -> Result<&mut HandleState, StorageError> {
        let handle = self
            .state
            .handles
            .get_mut(&handle_id)
            .ok_or(StorageError::InvalidFileHandle { handle_id })?;
        if handle.is_closed {
            return Err(StorageError::FileClosed { handle_id });
        }
        Ok(handle)
    }

    fn open_file_id(&self, handle_id: HandleId) -> Result<FileId, StorageError> {
        Ok(self.open_handle(handle_id)?.file_id)
    }

    fn ensure_readable(&self, handle_id: HandleId) -> Result<(), StorageError> {
        if self.open_handle(handle_id)?.options.is_read() {
            Ok(())
        } else {
            Err(StorageError::PermissionDenied {
                handle_id,
                operation: "read",
            })
        }
    }

    fn ensure_writable(
        &self,
        handle_id: HandleId,
        operation: &'static str,
    ) -> Result<(), StorageError> {
        let options = &self.open_handle(handle_id)?.options;
        if options.is_write() {
            Ok(())
        } else {
            Err(StorageError::PermissionDenied {
                handle_id,
                operation,
            })
        }
    }

    fn owner_ip(&self, file_id: FileId) -> Result<IpAddr, StorageError> {
        self.state
            .files
            .get(&file_id)
            .map(|file| file.owner_ip)
            .ok_or(StorageError::MissingFile { file_id })
    }

    /// The stall and throttle episodes entered since the last call, for the
    /// world's fault timeline.
    pub(crate) fn take_loose_faults(&mut self) -> Vec<SimFaultEvent> {
        std::mem::take(&mut self.state.loose_faults)
    }

    pub(super) fn update_disk_episode(
        &mut self,
        owner_ip: IpAddr,
        now: Duration,
    ) -> Option<DiskDegradationState> {
        if self
            .state
            .disk_episodes
            .get(&owner_ip)
            .is_some_and(|episode| now >= episode.expires_at)
        {
            self.state.disk_episodes.remove(&owner_ip);
        }
        if let Some(episode) = self.state.disk_episodes.get(&owner_ip).copied() {
            return Some(episode);
        }
        let config = self.state.config_for(owner_ip);
        let knobs = (
            config.disk_stall_probability,
            config.disk_stall_duration,
            config.disk_throttle_probability,
            config.disk_throttle_duration,
        );
        if knobs.0 <= 0.0 && knobs.2 <= 0.0 {
            return None;
        }
        let roll = sim_random::<f64>();
        let episode = if roll < knobs.0 {
            assert_reachable!("disk: stall episode entered");
            Some(DiskDegradationState {
                kind: DiskEpisodeKind::Stall,
                expires_at: now.saturating_add(knobs.1),
            })
        } else if roll < knobs.0 + knobs.2 {
            assert_reachable!("disk: throttle episode entered");
            Some(DiskDegradationState {
                kind: DiskEpisodeKind::Throttle,
                expires_at: now.saturating_add(knobs.3),
            })
        } else {
            None
        };
        if let Some(episode) = episode {
            self.state.disk_episodes.insert(owner_ip, episode);
            let ip = owner_ip.to_string();
            let duration_ms = u64::try_from(episode.expires_at.saturating_sub(now).as_millis())
                .unwrap_or(u64::MAX);
            self.state.loose_faults.push(match episode.kind {
                DiskEpisodeKind::Stall => SimFaultEvent::DiskStall { ip, duration_ms },
                DiskEpisodeKind::Throttle => SimFaultEvent::DiskThrottle { ip, duration_ms },
            });
        }
        episode
    }
}

/// Where a `len`-byte read at `offset` is actually served from: `offset`
/// itself, or — when the misdirected-read coin lands — any other offset the
/// read fits at in a `file_size`-byte file.
pub(super) fn misdirected_read_offset(
    config: &StorageConfiguration,
    offset: u64,
    len: usize,
    file_size: u64,
) -> u64 {
    let max_offset = file_size.saturating_sub(len as u64);
    if config.misdirect_read_probability <= 0.0
        || sim_random::<f64>() >= config.misdirect_read_probability
        || max_offset == 0
    {
        return offset;
    }
    let positions = max_offset + 1;
    let original_position = offset % positions;
    let delta = sim_random_range(1..positions);
    if original_position >= positions - delta {
        original_position - (positions - delta)
    } else {
        original_position + delta
    }
}

/// The last component of a canonical path.
fn base_name(path: &str) -> &str {
    path.rfind('/').map_or(path, |index| &path[index + 1..])
}

/// The directory part of a canonical path, with distinct relative and
/// absolute roots.
pub(super) fn parent_directory(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) => "/",
        Some(index) => &path[..index],
        None => ".",
    }
}

/// The work of one operation of `bytes` bytes: one I/O at `iops`, plus the
/// bytes at `bandwidth`. A throttle episode divides both while it lasts.
/// `episode` is the one the operation is issued in: a later one slows only
/// what is issued in it.
pub(super) fn service_time(
    config: &StorageConfiguration,
    bytes: u64,
    episode: Option<DiskDegradationState>,
) -> Service {
    let iops = u32::try_from(config.iops).map_or(f64::from(u32::MAX), f64::from);
    let size = u32::try_from(bytes).map_or(f64::from(u32::MAX), f64::from);
    let bandwidth = u32::try_from(config.bandwidth).map_or(f64::from(u32::MAX), f64::from);
    let time = |iops_divisor: f64, bandwidth_divisor: f64| {
        saturating_duration_from_secs(iops_divisor / iops).saturating_add(
            saturating_duration_from_secs(size * bandwidth_divisor / bandwidth),
        )
    };
    let healthy = time(1.0, 1.0);
    match episode {
        Some(DiskDegradationState {
            kind: DiskEpisodeKind::Throttle,
            expires_at,
        }) => Service {
            healthy,
            throttled: time(
                config.disk_throttle_iops_multiplier.max(1.0),
                config.disk_throttle_bandwidth_multiplier.max(1.0),
            ),
            throttle_end: expires_at,
        },
        _ => Service {
            healthy,
            throttled: healthy,
            throttle_end: Duration::ZERO,
        },
    }
}

pub(super) fn saturating_duration_from_secs(seconds: f64) -> Duration {
    if !seconds.is_finite() || seconds >= Duration::MAX.as_secs_f64() {
        Duration::MAX
    } else {
        Duration::from_secs_f64(seconds.max(0.0))
    }
}

impl Default for StorageEngine {
    fn default() -> Self {
        Self::new(StorageConfiguration::default())
    }
}

/// The read-only [`SimFaultEvent::StorageCrashSectors`] of one file's crash
/// report, or `None` when the crash touched no sector and no length.
fn crash_sectors_event(ip: IpAddr, report: &FileCrashReport) -> Option<SimFaultEvent> {
    if report.resolutions.is_empty()
        && report.clean_kept.is_empty()
        && report.lost_synced.is_empty()
        && !report.length_reverted
    {
        return None;
    }
    let list = |sectors: &mut dyn Iterator<Item = u64>| {
        sectors.map(|s| s.to_string()).collect::<Vec<_>>().join(",")
    };
    let of = |outcome: CrashOutcome| {
        list(
            &mut report
                .resolutions
                .iter()
                .filter(move |r| r.outcome == outcome)
                .map(|r| r.sector),
        )
    };
    Some(SimFaultEvent::StorageCrashSectors {
        ip: ip.to_string(),
        path: report.path.clone(),
        kept_old: of(CrashOutcome::KeptOld),
        kept_new: if report.clean {
            list(&mut report.clean_kept.iter().copied())
        } else {
            of(CrashOutcome::KeptNew)
        },
        clean: report.clean,
        lost: of(CrashOutcome::Lost),
        latent: of(CrashOutcome::LatentFault),
        shorn: of(CrashOutcome::Shorn),
        lost_synced: list(&mut report.lost_synced.iter().copied()),
        length_reverted: report.length_reverted,
    })
}

/// The error for a path no file answers to.
fn not_found(path: &str) -> StorageError {
    StorageError::NotFound {
        path: path.to_string(),
    }
}

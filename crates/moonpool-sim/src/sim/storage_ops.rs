//! Thin `SimWorld` adapters for the storage simulation engine.

use std::{
    net::IpAddr,
    task::{Poll, Waker},
};

use tracing::instrument;

use crate::runner::shard::Shows;
use crate::storage::{
    StorageConfiguration, StorageError,
    sim::{
        HandleId, NamespaceOp, OperationId, StorageActions, StorageCompletion, StorageEngine,
        StorageEvent,
    },
};

use super::{
    events::Event,
    wakers::WakeBatch,
    world::{SimInner, SimWorld, WorldLock},
};

/// Applies storage effects to the global scheduler and fault journal while the
/// world is locked. Returned wakers must run only after releasing that lock.
pub(crate) fn apply_storage_actions(inner: &mut SimInner, actions: StorageActions) -> WakeBatch {
    let StorageActions {
        scheduled,
        canceled,
        faults,
        scripted_faults,
        mut wakes,
    } = actions;
    for scheduled in scheduled {
        let operation_id = scheduled.event.operation_id();
        match inner.schedule_effect_at(scheduled.at, Event::Storage(scheduled.event)) {
            Ok(schedule_id) => {
                inner.storage_schedules.insert(operation_id, schedule_id);
            }
            Err(error) => {
                tracing::error!(%error, ?operation_id, "failed to schedule storage event");
                wakes.append(inner.storage.fail_scheduled_operation(operation_id));
            }
        }
    }
    for operation_id in canceled {
        if let Some(schedule_id) = inner.storage_schedules.remove(&operation_id) {
            inner.scheduler.cancel(schedule_id);
        }
    }
    for fault in faults {
        inner.record_fault(fault);
    }
    for fault in scripted_faults {
        inner.record_scripted_fault(fault);
    }
    for fault in inner.storage.take_loose_faults() {
        inner.record_fault(fault);
    }
    wakes
}

/// Whether the unit tests check what the engine keeps of each disk around
/// this event: around two in a row of 64, because each test has a time
/// limit.
fn checks_kept_reads(inner: &SimInner) -> bool {
    inner.events_processed % 64 < 2
}

/// `change` of the storage. In the unit tests, what the engine keeps of each
/// disk is checked before and after it when `checks`.
fn checked<R>(inner: &mut SimInner, checks: bool, change: impl FnOnce(&mut SimInner) -> R) -> R {
    let check = |inner: &SimInner| {
        if cfg!(test) && checks {
            inner.storage.check_kept_reads();
        }
    };
    check(inner);
    let result = change(inner);
    check(inner);
    result
}

impl WorldLock<SimInner> {
    /// One change of what a disk shows that has no effect outside the
    /// storage.
    pub(crate) fn change_storage<R>(&self, change: impl FnOnce(&mut StorageEngine) -> R) -> R {
        checked(&mut self.write(), true, |inner| change(&mut inner.storage))
    }
}

/// Handles one exact storage completion without invoking a waker under lock.
pub(crate) fn handle_storage_event(
    inner: &mut SimInner,
    event: StorageEvent,
    wakes: &mut WakeBatch,
) {
    let now = inner.now();
    inner.storage.set_clock(now);
    let checks = checks_kept_reads(inner);
    let actions = checked(inner, checks, |inner| inner.storage.handle_event(event));
    wakes.append(apply_storage_actions(inner, actions));
}

impl SimWorld {
    /// Run one storage-engine transition under the world lock, apply the
    /// effects it returned, and run the resulting wakers after the lock is
    /// released.
    fn storage_transition<R>(
        &self,
        transition: impl FnOnce(&mut SimInner) -> (R, StorageActions),
    ) -> R {
        let (result, wakes) = {
            let mut inner = self.inner.write();
            let now = inner.now();
            inner.storage.set_clock(now);
            let checks = checks_kept_reads(&inner);
            let (result, actions) = checked(&mut inner, checks, transition);
            (result, apply_storage_actions(&mut inner, actions))
        };
        self.release_wakes(wakes);
        result
    }

    /// [`storage_transition`](Self::storage_transition) for a transition that
    /// may be refused before producing any effect.
    fn try_storage_transition<R>(
        &self,
        transition: impl FnOnce(&mut SimInner) -> Result<(R, StorageActions), StorageError>,
    ) -> Result<R, StorageError> {
        self.storage_transition(|inner| match transition(inner) {
            Ok((result, actions)) => (Ok(result), actions),
            Err(error) => (Err(error), StorageActions::default()),
        })
    }

    /// Access the default storage configuration for the simulation.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    pub fn with_storage_config<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&StorageConfiguration) -> R,
    {
        let inner = self.inner.read();
        f(inner.storage.config())
    }

    /// Submit one namespace operation (open, delete, rename,
    /// `create_dir_all`, `sync_dir`) on `owner_ip`'s disk. It takes effect
    /// when its scheduled completion runs.
    pub(crate) fn schedule_namespace(&self, owner_ip: IpAddr, op: NamespaceOp) -> OperationId {
        self.storage_transition(|inner| {
            let now = inner.now();
            inner.storage.schedule_namespace(owner_ip, op, now)
        })
    }

    pub(crate) fn handle_constraints(
        &self,
        handle_id: HandleId,
    ) -> Result<moonpool_core::IoConstraints, StorageError> {
        self.inner.read().storage.handle_constraints(handle_id)
    }

    pub(crate) fn handle_is_direct_io(&self, handle_id: HandleId) -> Result<bool, StorageError> {
        self.inner.read().storage.handle_is_direct_io(handle_id)
    }

    pub(crate) fn file_exists(&self, owner_ip: IpAddr, path: &str) -> Result<bool, StorageError> {
        self.inner.read().storage.file_exists(owner_ip, path)
    }

    /// The visible names directly under `path`; see
    /// [`StorageProvider::list_dir`](moonpool_core::StorageProvider::list_dir).
    /// A namespace read: it schedules nothing and draws no randomness.
    pub(crate) fn list_dir(
        &self,
        path: &str,
        owner_ip: IpAddr,
    ) -> Result<Vec<String>, StorageError> {
        self.inner.read().storage.list_dir(path, owner_ip)
    }

    /// Schedule a read of `len` bytes at `offset`.
    pub(crate) fn schedule_read(
        &self,
        handle_id: HandleId,
        offset: u64,
        len: usize,
    ) -> Result<OperationId, StorageError> {
        self.try_storage_transition(|inner| {
            let now = inner.now();
            inner.storage.schedule_read(handle_id, offset, len, now)
        })
    }

    /// Schedule a write of `data` at `offset`.
    pub(crate) fn schedule_write(
        &self,
        handle_id: HandleId,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<OperationId, StorageError> {
        self.try_storage_transition(|inner| {
            // Writing costs CPU time under the CPU model; the write is
            // submitted at the writer's local clock after that cost.
            inner.cpu_charge_written(data.len());
            let now = inner.now();
            inner.storage.schedule_write(handle_id, offset, data, now)
        })
    }

    pub(crate) fn schedule_sync(
        &self,
        handle_id: HandleId,
        range: Option<(u64, usize)>,
    ) -> Result<OperationId, StorageError> {
        self.try_storage_transition(|inner| {
            let now = inner.now();
            inner.storage.schedule_sync(handle_id, range, now)
        })
    }

    pub(crate) fn schedule_set_len(
        &self,
        handle_id: HandleId,
        new_len: u64,
    ) -> Result<OperationId, StorageError> {
        self.try_storage_transition(|inner| {
            let now = inner.now();
            inner.storage.schedule_set_len(handle_id, new_len, now)
        })
    }

    pub(crate) fn poll_storage_operation(
        &self,
        operation_id: OperationId,
        waker: &Waker,
    ) -> Poll<Result<StorageCompletion, StorageError>> {
        self.inner
            .write()
            .storage
            .poll_operation(operation_id, waker)
    }

    pub(crate) fn cancel_storage_operation(&self, operation_id: OperationId) {
        self.storage_transition(|inner| ((), inner.storage.cancel_operation(operation_id)));
    }

    pub(crate) fn drop_file_cache(&self, handle_id: HandleId) -> Result<(), StorageError> {
        self.inner
            .change_storage(|storage| storage.drop_cache(handle_id))
    }

    pub(crate) fn schedule_allocate(
        &self,
        handle_id: HandleId,
        len: u64,
    ) -> Result<OperationId, StorageError> {
        self.try_storage_transition(|inner| {
            let now = inner.now();
            inner.storage.schedule_allocate(handle_id, len, now)
        })
    }

    pub(crate) fn file_size(&self, handle_id: HandleId) -> Result<u64, StorageError> {
        self.inner.read().storage.file_size(handle_id)
    }

    pub(crate) fn close_storage_handle(&self, handle_id: HandleId) {
        self.storage_transition(|inner| ((), inner.storage.close_handle(handle_id)));
    }

    /// Simulate a crash affecting storage for a specific process.
    ///
    /// Every sector written since the last successful sync resolves through
    /// the barrier-bounded crash model — kept old, kept new, lost, damaged, or
    /// shorn — and every unsynced directory entry resolves against the durable
    /// namespace. What each file's sectors did is available from
    /// [`take_storage_crash_reports`](Self::take_storage_crash_reports).
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic, or if
    /// the lost-synced-write oracle detects a simulator bug.
    #[instrument(skip(self))]
    pub fn simulate_crash_for_process(&self, ip: IpAddr, close_files: bool) {
        self.storage_transition(|inner| ((), inner.storage.simulate_crash(ip, close_files)));
    }

    /// A kill of `ip` that keeps the page cache: every unsynced write lands
    /// as written (see [`RebootKind::KillKeepCache`](crate::RebootKind::KillKeepCache)).
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(skip(self))]
    pub fn simulate_kill_keep_cache_for_process(&self, ip: IpAddr) {
        self.storage_transition(|inner| ((), inner.storage.simulate_kill_keep_cache(ip)));
    }

    /// A kill of `ip` that leaves its disk alone (a graceful reboot whose
    /// grace ran out, a restart in place): the boot's I/O still in flight
    /// is failed and never lands, and every write and name it made stays.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(skip(self))]
    pub fn simulate_exit_for_process(&self, ip: IpAddr) {
        self.storage_transition(|inner| ((), inner.storage.simulate_exit(ip)));
    }

    /// Install the run's shard book in the storage engine.
    pub(crate) fn set_shard_book(&self, book: Option<crate::runner::shard::ShardBook>) {
        if let Some(book) = &book {
            book.set_world(self.downgrade());
        }
        self.inner
            .change_storage(|storage| storage.set_shard_book(book));
    }

    /// Whether the fault engine allows the boot of `ip` to end with no
    /// crash physics now (a kill that keeps the page cache, a graceful
    /// reboot, a restart in place): the end abandons the declarations still
    /// being written, and damage on their bytes costs the copy. `count`
    /// counts the answer in the report. Draws no randomness.
    pub(crate) fn exit_allowed(&self, ip: IpAddr, count: bool) -> bool {
        self.inner.read().storage.exit_allowed(ip, count)
    }

    /// Judge `fault` with the fault engine on the disks as they are now,
    /// and apply it to the engine when the rule allows it. Without a shard
    /// book every fault is allowed. Draws no randomness.
    pub(crate) fn admit_fault(
        &self,
        fault: &crate::engine::Fault,
    ) -> Result<(), crate::engine::Refusal> {
        self.inner.read().storage.admit_fault(fault)
    }

    /// A crash decided for `ip` landed on its disk: read the damage it
    /// left into the fault engine first, while the copies it tore still
    /// count as lost to the crash, then mark the machine down. Read the
    /// other way round, the copies would count whole between the landing
    /// and the next read of the disks, and a crash the code caused would
    /// then leave damage that no fault explains. Draws no randomness.
    pub(crate) fn crash_landed_in_shards(&self, ip: IpAddr) {
        let inner = self.inner.read();
        let Some(book) = inner.storage.shard_book() else {
            return;
        };
        let names = book.shards_of(ip);
        book.reading(Shows::Torn, || {
            inner.storage.refresh_shard_names(Some(&names));
        });
        book.crash_landed(ip);
    }

    /// The machine at `ip` is retired. The copies are read off the disks
    /// first, as for a [recorded fault](Self::record_fault). Draws no
    /// randomness.
    pub(crate) fn retired_in_shards(&self, ip: IpAddr) {
        let inner = self.inner.read();
        if let Some(book) = inner.storage.shard_book() {
            inner.storage.refresh_shards();
            book.retired(ip);
        }
    }

    /// Read the copies of the shards `names` (every shard for `None`) off
    /// the disks into the fault engine. Draws no randomness.
    pub(crate) fn refresh_shard_copies(&self, names: Option<&[String]>) {
        self.inner.read().storage.refresh_shard_names(names);
    }

    /// Run `declare`, a declaration of `shard`. A store that a family claims
    /// keeps the shard as its owner when the declaration ends the last one of
    /// the family there and the store shows damage. Draws no randomness.
    pub(crate) fn declare_in_families(&self, shard: &str, declare: impl FnOnce()) {
        let (before, any_kept) = {
            let storage = &self.inner.read().storage;
            (storage.family_files_of(shard), storage.keeps_owners())
        };
        declare();
        if any_kept || !before.is_empty() {
            self.inner
                .change_storage(|storage| storage.keep_owners(shard, &before));
        }
    }

    /// One step of the run for the fault engine: read the disks (at most
    /// every 100 ms of simulated time), count each shard's time at its
    /// room, and assert that no set is below its rule unless a fault of
    /// the code put it there. Draws no randomness.
    pub(crate) fn check_shard_rule(&self) {
        let now = self.current_time();
        let inner = self.inner.read();
        let Some(book) = inner.storage.shard_book() else {
            return;
        };
        if book.read_due(now) {
            inner.storage.refresh_shard_names(None);
        }
        for (shard, index, keeps, of, needs) in book.tick(now) {
            let set = crate::engine::set_label(index);
            crate::assert_always!(
                false,
                "fault engine: no shard goes below its rule",
                {
                    "breach" => format!(
                        "shard `{shard}` keeps {keeps} clean copies of {of}{set} and needs {needs}, and no fault the engine admitted or the code caused explains it"
                    )
                }
            );
        }
    }

    /// Whether some shard is below its rule, and only because the code still
    /// writes the first records of new copies. Draws no randomness.
    pub(crate) fn shards_wait_for_first_records(&self) -> bool {
        let inner = self.inner.read();
        let Some(book) = inner.storage.shard_book() else {
            return false;
        };
        inner.storage.refresh_shard_names(None);
        book.only_unborn_below_rule()
    }

    /// After the faults stop: assert that every shard is back within its
    /// rule, so every shard can advance again. Draws no randomness.
    pub(crate) fn check_shards_settled(&self) {
        let inner = self.inner.read();
        let Some(book) = inner.storage.shard_book() else {
            return;
        };
        inner.storage.refresh_shard_names(None);
        for (shard, index, keeps, of, needs) in book.below_rule() {
            let set = crate::engine::set_label(index);
            crate::assert_always!(
                false,
                "fault engine: every shard is back within its rule after the faults stop",
                {
                    "unsettled" => format!(
                        "shard `{shard}` keeps {keeps} clean copies of {of}{set} and needs {needs}"
                    )
                }
            );
        }
    }

    /// Each shard's run so far, for the report (empty with no shard book).
    pub(crate) fn shard_reports(
        &self,
    ) -> std::collections::BTreeMap<String, crate::runner::shard::ShardReport> {
        self.inner
            .read()
            .storage
            .shard_book()
            .map_or_else(Default::default, crate::runner::shard::ShardBook::reports)
    }

    /// What `fault` would strike now, when the rule allows it; counts
    /// nothing. Draws no randomness.
    pub(crate) fn aim_fault(
        &self,
        fault: &crate::engine::Fault,
    ) -> Result<crate::engine::Aim, crate::engine::Refusal> {
        self.inner.read().storage.aim_fault(fault)
    }

    /// The sets of the shards that a group of reboots can take below their
    /// rule for a while. Draws no randomness.
    pub(crate) fn fault_quorums(&self) -> Vec<crate::engine::Quorum> {
        self.inner.read().storage.fault_quorums()
    }

    /// Whether the fault engine knows `ip` up. Draws no randomness.
    pub(crate) fn fault_machine_up(&self, ip: IpAddr) -> bool {
        self.inner.read().storage.fault_machine_up(ip)
    }

    /// Whether the group of `ip` allows faults of `kind`. Draws no
    /// randomness.
    pub(crate) fn fault_kind_allowed(&self, ip: IpAddr, kind: crate::engine::Kind) -> bool {
        self.inner.read().storage.fault_kind_allowed(ip, kind)
    }

    /// The kill of `ip` is decided, and lands a scheduler tick later: what
    /// the process still does to its disk in that tick never reaches it.
    pub(crate) fn decide_kill(&self, ip: IpAddr) {
        self.inner.change_storage(|storage| storage.decide_kill(ip));
    }

    /// The boot of `ip` will end with its page cache, and runs until then.
    pub(crate) fn decide_drain(&self, ip: IpAddr) {
        self.inner
            .change_storage(|storage| storage.decide_drain(ip));
    }

    /// A new boot of `ip` starts.
    pub(crate) fn boot_starts(&self, ip: IpAddr) {
        self.inner.change_storage(|storage| storage.boot_starts(ip));
    }

    /// Record `fault` in the fault engine with no judgement: a fault the
    /// code caused itself. The copies are read off the disks first, so the
    /// copies a crash tears count as they are now.
    pub(crate) fn record_fault(&self, fault: &crate::engine::Fault) {
        let inner = self.inner.read();
        inner.storage.refresh_shards();
        inner.storage.record_fault(fault);
    }

    /// Fail `ip`'s disk outright: every read, write, sync, or `set_len` issued
    /// to a file it owns from now on is accepted and never completes, until
    /// [`simulate_crash_for_process`](Self::simulate_crash_for_process) or
    /// [`wipe_storage_for_process`](Self::wipe_storage_for_process) replaces
    /// the disk. This is the scripted counterpart of
    /// [`StorageConfiguration::disk_failure_probability`](crate::StorageConfiguration::disk_failure_probability):
    /// it consumes no randomness and ignores the coin's one-at-a-time budget.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(skip(self))]
    pub fn fail_disk_for_process(&self, ip: IpAddr) {
        self.storage_transition(|inner| {
            let mut actions = inner.storage.fail_disk(ip);
            actions.mark_scripted();
            ((), actions)
        });
    }

    /// Wipe all persistent storage for a specific process.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(skip(self))]
    pub fn wipe_storage_for_process(&self, ip: IpAddr) {
        self.storage_transition(|inner| ((), inner.storage.wipe_process(ip)));
    }

    /// Install the machines no storage fault may touch: the machines of a
    /// group whose [`only`](crate::SimulationBuilder::only) leaves out
    /// damage. Replaces the set installed before. Draws no randomness.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(level = "debug", skip_all)]
    pub fn set_storage_immune(&self, ips: std::collections::BTreeSet<IpAddr>) {
        self.inner.write().storage.set_immune(ips);
    }

    /// Whether no storage fault may touch `ip`'s disk (see
    /// [`set_storage_immune`](Self::set_storage_immune)). Draws no
    /// randomness.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[must_use]
    pub fn is_storage_immune(&self, ip: IpAddr) -> bool {
        self.inner.read().storage.machine_immune(ip)
    }

    /// Weigh where random faults land on `ip`'s disk (see
    /// [`FaultFocus`](crate::storage::FaultFocus)), replacing any focus it
    /// had. A process sets its own through
    /// [`SimStorageProvider::focus_faults`](crate::SimStorageProvider::focus_faults).
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(level = "debug", skip(self, focus))]
    pub fn set_fault_focus(&self, ip: IpAddr, focus: crate::storage::FaultFocus) {
        self.inner.write().storage.set_fault_focus(ip, Some(focus));
    }

    /// Remove `ip`'s fault focus: every sector of its disk weighs 1 again.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(level = "debug", skip(self))]
    pub fn clear_fault_focus(&self, ip: IpAddr) {
        self.inner.write().storage.set_fault_focus(ip, None);
    }

    /// Drain the storage faults injected so far, oldest first.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[must_use]
    pub fn take_storage_fault_records(&self) -> Vec<crate::storage::StorageFaultRecord> {
        self.inner.write().storage.take_fault_records()
    }

    /// Drain the per-file reports of the crashes simulated so far: how each
    /// sector dirty at crash time resolved.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[must_use]
    pub fn take_storage_crash_reports(&self) -> Vec<crate::storage::FileCrashReport> {
        self.inner.write().storage.take_crash_reports()
    }

    /// Plant a latent read fault on `sectors` of `path`: each sector reads
    /// back with one flipped bit at a fixed position, identically on every
    /// retry and whatever the range of the read, until it is rewritten.
    ///
    /// Path-global: it reaches every process's file at `path`. To damage one
    /// replica, use
    /// [`corrupt_process_file_bytes`](Self::corrupt_process_file_bytes).
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NotFound`] if no file exists at `path`.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(level = "debug", skip(self))]
    pub fn corrupt_file(
        &self,
        path: &str,
        sectors: std::ops::Range<u64>,
    ) -> Result<(), StorageError> {
        self.inner
            .write()
            .storage
            .unjudged(|storage| storage.corrupt_file(path, sectors))
    }

    /// Make reads and/or writes touching `sectors` of `path` fail with an I/O
    /// error until [`clear_file_eio`](Self::clear_file_eio) is called. An
    /// error is an operating condition, not corrupt bytes.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NotFound`] if no file exists at `path`.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(level = "debug", skip(self))]
    pub fn fail_file_with_eio(
        &self,
        path: &str,
        sectors: std::ops::Range<u64>,
        target: crate::storage::EioTarget,
    ) -> Result<(), StorageError> {
        self.inner
            .write()
            .storage
            .fail_file_with_eio(path, sectors, target)
    }

    /// Durably mutate exactly `bytes` of `ip`'s file at `path`, and nothing
    /// of another process's file at the same path.
    ///
    /// The bytes change in the durable image (and in the visible one where
    /// no unsynced write covers them), each flipped by a nonzero XOR mask that
    /// depends on its offset alone: no randomness is drawn. A byte that is
    /// already flipped stays so until a write. The durability
    /// stamp is updated, so a later crash does not report the change as a
    /// lost synced write. This is the byte-granular way to damage one copy
    /// of one record on one replica, for a scenario whose outcome is known
    /// in advance.
    ///
    /// # Errors
    ///
    /// [`StorageError::NotFound`] if `ip` has no file at `path`, and
    /// [`StorageError::OutOfRange`] if `bytes` reach past its durable end.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(level = "debug", skip(self))]
    pub fn corrupt_process_file_bytes(
        &self,
        ip: IpAddr,
        path: &str,
        bytes: std::ops::Range<u64>,
    ) -> Result<(), StorageError> {
        self.inner
            .write()
            .storage
            .unjudged(|storage| storage.corrupt_bytes(ip, path, bytes))
    }

    /// [`corrupt_process_file_bytes`](Self::corrupt_process_file_bytes),
    /// asked of the fault engine first: damage to an immune machine (see
    /// [`set_storage_immune`](Self::set_storage_immune)) is not placed, nor
    /// damage that the engine refuses (a copy of a shard whose rule does
    /// not allow its loss now).
    /// Returns whether the bytes changed. Draws no randomness.
    ///
    /// # Errors
    ///
    /// As [`corrupt_process_file_bytes`](Self::corrupt_process_file_bytes).
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(level = "debug", skip(self))]
    pub fn corrupt_process_file_bytes_gated(
        &self,
        ip: IpAddr,
        path: &str,
        bytes: std::ops::Range<u64>,
    ) -> Result<bool, StorageError> {
        self.damage_gated(ip, path, bytes, |storage, bytes| {
            storage.corrupt_bytes(ip, path, bytes)
        })
    }

    /// Serve exactly `bytes` of `ip`'s file at `path` wrong until its process
    /// restarted `boots` times, and then right again: a bad cable, or a
    /// controller that serves an old block. The disk keeps the right bytes, and
    /// each read of them gives the same wrong ones meanwhile, so a second read
    /// does not help. A write of them ends it at once, when it reaches the
    /// disk.
    ///
    /// The fault engine is asked first, and prices it as rot of the same bytes
    /// ([`corrupt_process_file_bytes_gated`](Self::corrupt_process_file_bytes_gated)).
    /// The copy counts as damaged while the fault lasts. After it, it counts
    /// again, unless a store that repairs nothing (`shard!(.., repairs =
    /// false)`) lost its copy and read these bytes meanwhile: it refused them
    /// for good.
    /// Returns whether the fault is there now. Draws no randomness.
    ///
    /// # Errors
    ///
    /// [`StorageError::NotFound`] if `ip` has no file at `path`, and
    /// [`StorageError::OutOfRange`] if `bytes` reach past its durable end.
    ///
    /// # Panics
    ///
    /// Panics if `boots` is zero, or if the simulation lock is poisoned by a
    /// prior task panic.
    #[instrument(level = "debug", skip(self))]
    pub fn corrupt_process_file_reads_gated(
        &self,
        ip: IpAddr,
        path: &str,
        bytes: std::ops::Range<u64>,
        boots: u32,
    ) -> Result<bool, StorageError> {
        assert!(boots > 0, "a fault that ends before the first boot is none");
        self.damage_gated(ip, path, bytes, |storage, bytes| {
            storage.corrupt_reads(ip, path, bytes, boots)
        })
    }

    /// Place `damage` on `bytes` of `ip`'s file at `path`, unless the machine
    /// is immune or the fault engine refuses it. Whether it landed.
    fn damage_gated(
        &self,
        ip: IpAddr,
        path: &str,
        bytes: std::ops::Range<u64>,
        damage: impl FnOnce(&mut StorageEngine, std::ops::Range<u64>) -> Result<(), StorageError>,
    ) -> Result<bool, StorageError> {
        let mut inner = self.inner.write();
        if inner.storage.machine_immune(ip) {
            crate::assert_reachable!("storage immunity: scripted damage is refused");
            return Ok(false);
        }
        if !inner.storage.shard_damage_allowed(ip, path, bytes.clone()) {
            crate::assert_reachable!("fault engine: scripted damage is refused");
            return Ok(false);
        }
        damage(&mut inner.storage, bytes)?;
        Ok(true)
    }

    /// A copy of the durable image of `ip`'s file at `path`: the bytes as of
    /// its last successful sync, which a crash keeps and
    /// [`corrupt_process_file_bytes`](Self::corrupt_process_file_bytes)
    /// addresses.
    ///
    /// Not a storage operation: it takes no simulated time, rolls no fault
    /// coin and draws no randomness, so a fault injector can read a
    /// format's layout before aiming without perturbing the run. Unsynced
    /// writes and latent read faults are not in it, and bytes that the disk
    /// serves wrong only for some boots are in it as the disk holds them.
    ///
    /// # Errors
    ///
    /// [`StorageError::NotFound`] if `ip` has no file at `path`.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    pub fn process_file_durable_bytes(
        &self,
        ip: IpAddr,
        path: &str,
    ) -> Result<Vec<u8>, StorageError> {
        self.inner.read().storage.durable_bytes(ip, path)
    }

    /// The copy of each record on `ip`'s disk: per shard, store and
    /// identifier, the last [`record!`](crate::record!) declaration whose
    /// locations all landed. For a test that aims damage at one record.
    /// Takes no simulated time and draws no randomness.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[must_use]
    pub fn record_copies(&self, ip: IpAddr) -> Vec<crate::storage::RecordCopy> {
        self.inner.read().storage.record_copies(ip)
    }

    /// The record whose key is on the byte at `offset` of `ip`'s file at
    /// `path`: the shard and identifier of the last
    /// [`record!`](crate::record!) declaration whose write put it there,
    /// or `None` for a byte with no key. For a test that checks that a
    /// program declares the bytes it reads. Takes no simulated time and
    /// draws no randomness.
    ///
    /// # Errors
    ///
    /// [`StorageError::NotFound`] if `ip` has no file at `path`.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    pub fn record_at(
        &self,
        ip: IpAddr,
        path: &str,
        offset: u64,
    ) -> Result<Option<(String, u64)>, StorageError> {
        self.inner.read().storage.record_at(ip, path, offset)
    }

    /// The damage `ip`'s disk shows now, counted in records: for a test
    /// that checks that the [`record!`](crate::record!) declarations of a
    /// program are true (when no whole copy is lost, the program loses at
    /// most the damaged records). A write that a failed writeback left only
    /// in the page cache counts as lost: the disk gives back its durable
    /// bytes at the next cache drop or crash. Takes no simulated time and
    /// draws no randomness.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[must_use]
    pub fn record_damage(&self, ip: IpAddr) -> crate::storage::RecordDamage {
        self.inner.read().storage.record_damage(ip)
    }

    /// Whether a read of `bytes` of `ip`'s file at `path` surely shows
    /// damage: a sector does not read, or one of the bytes is not what the
    /// program wrote (a fault flipped it, or a write that the disk lost or put
    /// elsewhere left another value) and nothing wrote it since. `false` when there is no such file. For a
    /// test that knows which bytes of a record its program needs. Takes no
    /// simulated time and draws no randomness.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[must_use]
    pub fn reads_wrong(&self, ip: IpAddr, path: &str, bytes: &std::ops::Range<u64>) -> bool {
        self.inner.read().storage.reads_wrong(ip, path, bytes)
    }

    /// [`fail_file_with_eio`](Self::fail_file_with_eio) on `ip`'s file at
    /// `path` alone.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NotFound`] if `ip` has no file at `path`.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(level = "debug", skip(self))]
    pub fn fail_process_file_with_eio(
        &self,
        ip: IpAddr,
        path: &str,
        sectors: std::ops::Range<u64>,
        target: crate::storage::EioTarget,
    ) -> Result<(), StorageError> {
        self.inner
            .write()
            .storage
            .fail_owner_file_with_eio(ip, path, sectors, target)
    }

    /// [`clear_file_eio`](Self::clear_file_eio) on `ip`'s file at `path`
    /// alone.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NotFound`] if `ip` has no file at `path`.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(level = "debug", skip(self))]
    pub fn clear_process_file_eio(
        &self,
        ip: IpAddr,
        path: &str,
        target: crate::storage::EioTarget,
    ) -> Result<(), StorageError> {
        self.inner
            .write()
            .storage
            .clear_owner_file_eio(ip, path, target)
    }

    /// Clear targeted EIO injections on `path`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NotFound`] if no file exists at `path`.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(level = "debug", skip(self))]
    pub fn clear_file_eio(
        &self,
        path: &str,
        target: crate::storage::EioTarget,
    ) -> Result<(), StorageError> {
        self.inner
            .change_storage(|storage| storage.clear_file_eio(path, target))
    }

    /// Mutate a *durable* sector of `path` out of band, bypassing the crash
    /// model.
    ///
    /// A deliberate simulator bug: the next crash of that process must fail
    /// loudly, because a sector a sync reported durable changed underneath.
    /// It exists so the lost-synced-write oracle can itself be tested.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NotFound`] if no file exists at `path`.
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(level = "debug", skip(self))]
    pub fn corrupt_durable_out_of_band(&self, path: &str, sector: u64) -> Result<(), StorageError> {
        self.inner
            .write()
            .storage
            .unjudged(|storage| storage.corrupt_durable_out_of_band(path, sector))
    }

    /// Set storage configuration for a specific process.
    ///
    /// Recovery-aware in the same way as
    /// [`set_storage_config`](Self::set_storage_config).
    ///
    /// # Panics
    ///
    /// Panics if the simulation lock is poisoned by a prior task panic.
    #[instrument(skip(self, config))]
    pub fn set_process_storage_config(&self, ip: IpAddr, mut config: StorageConfiguration) {
        let mut inner = self.inner.write();
        if inner.recovery_mode() {
            config.disable_fault_injection();
        }
        inner.storage.set_config_for(ip, config);
    }
}

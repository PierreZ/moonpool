//! Custom fault injection: scripted faults the built-in chaos surfaces do
//! not cover.
//!
//! A [`FaultInjector`] runs beside the workloads during the chaos window
//! ([`SimulationBuilder::chaos_duration`](crate::SimulationBuilder::chaos_duration)).
//! Its [`FaultContext`] gives it the fault primitives a workload must not
//! have:
//!
//! | Need | Methods |
//! |------|---------|
//! | Partition the network | [`partition`](FaultContext::partition), [`heal_partition`](FaultContext::heal_partition), [`is_partitioned`](FaultContext::is_partitioned) |
//! | Kill and restart processes | [`reboot`](FaultContext::reboot), [`reboot_with_delays`](FaultContext::reboot_with_delays), [`crash`](FaultContext::crash), [`crash_for`](FaultContext::crash_for), [`restart`](FaultContext::restart), [`reboot_random`](FaultContext::reboot_random), [`reboot_tagged`](FaultContext::reboot_tagged), [`reboot_machine`](FaultContext::reboot_machine), [`reboot_domain`](FaultContext::reboot_domain) |
//! | Damage storage | [`corrupt_bytes`](FaultContext::corrupt_bytes), [`corrupt_reads`](FaultContext::corrupt_reads), [`fail_file_with_eio`](FaultContext::fail_file_with_eio), [`clear_file_eio`](FaultContext::clear_file_eio), [`durable_bytes`](FaultContext::durable_bytes) |
//! | Slow a machine | [`set_slowness`](FaultContext::set_slowness), [`slowness`](FaultContext::slowness), [`cpu_model`](FaultContext::cpu_model) |
//! | Find targets | [`process_ips`](FaultContext::process_ips), [`ips_in_group`](FaultContext::ips_in_group), [`machine_registry`](FaultContext::machine_registry), [`is_dead`](FaultContext::is_dead), [`dead_count`](FaultContext::dead_count) |
//!
//! Register an injector with
//! [`SimulationBuilder::fault_factory`](crate::SimulationBuilder::fault_factory).
//! The factory builds a fresh injector for every seed and every explored
//! timeline, so a scripted sequence replays exactly. At the end of the
//! window, [`chaos_shutdown`](FaultContext::chaos_shutdown) is cancelled:
//! the injector must return.
//!
//! # Usage
//!
//! ```rust
//! use std::time::Duration;
//!
//! use async_trait::async_trait;
//! use moonpool_sim::{
//!     FaultContext, FaultInjector, RandomProvider, SimulationBuilder, SimulationResult,
//!     TimeProvider,
//! };
//!
//! /// Cuts the first two processes apart for five seconds, now and then.
//! struct RandomPartition {
//!     probability: f64,
//! }
//!
//! #[async_trait]
//! impl FaultInjector for RandomPartition {
//!     fn name(&self) -> &str {
//!         "random_partition"
//!     }
//!
//!     async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
//!         let ips = ctx.process_ips();
//!         while !ctx.chaos_shutdown().is_cancelled() && ips.len() >= 2 {
//!             if ctx.random().random_bool(self.probability) {
//!                 ctx.partition(&ips[0], &ips[1])?;
//!                 // A cut sleep (the run ends) returns an error that `?`
//!                 // hands to the runner, which does not fail the seed.
//!                 ctx.sleep(Duration::from_secs(5)).await?;
//!                 ctx.heal_partition(&ips[0], &ips[1])?;
//!             }
//!             ctx.sleep(Duration::from_secs(1)).await?;
//!         }
//!         Ok(())
//!     }
//! }
//!
//! let _builder = SimulationBuilder::new()
//!     .fault_factory(|| Box::new(RandomPartition { probability: 0.1 }))
//!     // Required: injectors run only inside the chaos window.
//!     .chaos_duration(Duration::from_secs(60));
//! ```

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_core::TimeProvider;

use crate::SimulationResult;
use crate::engine::Fault;
use crate::locality::DomainLevel;
use crate::providers::{SimRandomProvider, SimTimeProvider};
use crate::runner::groups::GroupRegistry;
use crate::runner::locality::MachineRegistry;
use crate::runner::membership::Membership;
use crate::runner::process::{AttritionScope, RebootKind};
use crate::runner::shard::{ShardBook, Shards};
use crate::sim::{ProcessKillKind, SimWorld};
use crate::{assert_reachable, assert_sometimes_each};

/// Process-related state for fault injection targeting.
pub struct ProcessInfo {
    /// The run's live membership: groups, tags and failure domains of every
    /// process now, spawned and retired ones included.
    pub membership: Membership,
    /// The processes currently dead (killed but not yet restarted), shared
    /// with the process manager.
    pub dead: DeadSet,
}

/// The currently dead processes and how far gone each one is, shared
/// between the process manager (which records kills and restarts) and every
/// fault context (which reads it to budget kills). Keyed by IP rather than a
/// counter so a budget can be scoped to one victim pool — "at most one dead
/// acceptor" — and so a second kill of an already-dead process cannot skew
/// the count.
pub type DeadSet = Arc<Mutex<BTreeMap<std::net::IpAddr, Death>>>;

/// How far gone a dead process is. Both count against every kill budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Death {
    /// A graceful reboot was decided: the process still runs, until its
    /// grace period ends or a power loss cuts it short.
    Draining,
    /// The kill is decided: the process runs no more once it lands.
    Down,
}

/// Context for fault injectors: the fault primitives of the
/// [`SimWorld`].
///
/// Unlike [`SimContext`](crate::SimContext) (which processes and workloads
/// receive), `FaultContext` gives direct access to network partitions,
/// reboots, storage damage and machine slowness. It also shares the run's
/// [`state`](Self::state), so an injector can coordinate with workloads.
/// See the [module documentation](self) for the full list.
pub struct FaultContext {
    sim: SimWorld,
    process_info: ProcessInfo,
    random: SimRandomProvider,
    time: SimTimeProvider,
    state: crate::chaos::state_handle::StateHandle,
    chaos_shutdown: tokio_util::sync::CancellationToken,
}

/// Parse a process IP as the simulator addresses it.
fn parse_ip(ip: &str) -> SimulationResult<std::net::IpAddr> {
    ip.parse()
        .map_err(|e| crate::SimulationError::InvalidState(format!("invalid IP '{ip}': {e}")))
}

impl FaultContext {
    /// Create a new fault context with process information.
    #[must_use]
    pub fn new(
        sim: SimWorld,
        process_info: ProcessInfo,
        random: SimRandomProvider,
        time: SimTimeProvider,
        state: crate::chaos::state_handle::StateHandle,
        chaos_shutdown: tokio_util::sync::CancellationToken,
    ) -> Self {
        Self {
            sim,
            process_info,
            random,
            time,
            state,
            chaos_shutdown,
        }
    }

    /// The per-iteration shared state handle, also visible to workloads and
    /// processes via `SimContext::state`.
    ///
    /// Lets a fault injector coordinate on deterministic workload milestones
    /// (e.g. "crash node X, wait until the workload has executed N operations,
    /// then restart X"). The values read here are per-iteration simulated
    /// state, so scripted sequences replay exactly from the root seed plus
    /// recipe.
    #[must_use]
    pub fn state(&self) -> &crate::chaos::state_handle::StateHandle {
        &self.state
    }

    /// Get the number of currently dead (killed but not yet restarted) processes.
    ///
    /// # Panics
    ///
    /// Panics if the shared dead set's lock is poisoned (a prior task panicked).
    #[must_use]
    pub fn dead_count(&self) -> usize {
        self.process_info
            .dead
            .lock()
            .expect("Mutex poisoned: prior task panicked")
            .len()
    }

    /// Whether the process at `ip` is currently dead (a reboot or a kill is
    /// decided, the restart has not run). It counts from the decision, so a
    /// process in the grace period of a graceful reboot is dead and still
    /// runs. An unparsable IP is never dead.
    ///
    /// # Panics
    ///
    /// Panics if the shared dead set's lock is poisoned (a prior task panicked).
    #[must_use]
    pub fn is_dead(&self, ip: &str) -> bool {
        ip.parse::<std::net::IpAddr>().is_ok_and(|ip| {
            self.process_info
                .dead
                .lock()
                .expect("Mutex poisoned: prior task panicked")
                .contains_key(&ip)
        })
    }

    /// Whether a kill of the process at `ip` is decided and its restart not
    /// yet run. Unlike [`is_dead`](Self::is_dead), `false` for a process
    /// still running in the grace period of a graceful reboot.
    pub(crate) fn is_down(&self, ip: std::net::IpAddr) -> bool {
        self.process_info
            .dead
            .lock()
            .expect("Mutex poisoned: prior task panicked")
            .get(&ip)
            == Some(&Death::Down)
    }

    /// Record `ip` as dead: the kill has been scheduled, so it counts against
    /// every injector's budget from this instant, not from when the event runs.
    /// A machine that goes down with no grace changes its disk no more: the
    /// kill was judged on the disk of this instant.
    fn mark_dead(&self, ip: std::net::IpAddr, death: Death) {
        match death {
            Death::Down => self.sim.decide_kill(ip),
            Death::Draining => self.sim.decide_drain(ip),
        }
        self.process_info
            .dead
            .lock()
            .expect("Mutex poisoned: prior task panicked")
            .insert(ip, death);
    }

    /// Create a bidirectional network partition between two IPs.
    ///
    /// The partition persists until [`heal_partition`](Self::heal_partition) is called.
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails.
    pub fn partition(&self, a: &str, b: &str) -> SimulationResult<()> {
        let a_ip = parse_ip(a)?;
        let b_ip = parse_ip(b)?;
        // The fault engine does not judge the network: a partition is a
        // pause, never a loss of data.
        // Use a long duration — heal_partition is the expected way to undo
        self.sim.partition_pair(a_ip, b_ip, Duration::from_hours(1));
        self.sim.partition_pair(b_ip, a_ip, Duration::from_hours(1));
        Ok(())
    }

    /// The durable bytes of the file at `path` on `ip`'s disk, to read a
    /// format's layout before aiming a targeted injection at it (see
    /// [`SimWorld::process_file_durable_bytes`]). Takes no simulated time and
    /// draws no randomness.
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails or `ip` has no file at `path`.
    pub fn durable_bytes(&self, ip: &str, path: &str) -> SimulationResult<Vec<u8>> {
        let ip = parse_ip(ip)?;
        self.sim
            .process_file_durable_bytes(ip, path)
            .map_err(|error| std::io::Error::from(error).into())
    }

    /// Durably mutate exactly `bytes` of the file at `path` on `ip`'s disk,
    /// leaving every other process's file at that path alone (see
    /// [`SimWorld::corrupt_process_file_bytes`]). No randomness is drawn,
    /// and a later crash does not take the change for a lost synced write.
    /// Damage on an immune machine (its group's
    /// [`only`](crate::SimulationBuilder::only) leaves out damage) or that
    /// the fault engine refuses is not placed.
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails, `ip` has no file at `path`, or
    /// `bytes` reach past its durable end.
    pub fn corrupt_bytes(
        &self,
        ip: &str,
        path: &str,
        bytes: std::ops::Range<u64>,
    ) -> SimulationResult<()> {
        let ip = parse_ip(ip)?;
        self.sim
            .corrupt_process_file_bytes_gated(ip, path, bytes)
            .map(|_| ())
            .map_err(|error| std::io::Error::from(error).into())
    }

    /// Serve exactly `bytes` of `ip`'s file at `path` wrong until its process
    /// restarted `boots` times, and then right again
    /// ([`SimWorld::corrupt_process_file_reads_gated`](crate::SimWorld::corrupt_process_file_reads_gated)).
    /// It drives a store that found a record damaged, and went on without it,
    /// into the boot in which the old record reads well. A write of the bytes
    /// ends it before. Judged as [`corrupt_bytes`](Self::corrupt_bytes) is.
    /// Returns whether the fault landed.
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails, `ip` has no file at `path`, or
    /// `bytes` reach past its durable end.
    ///
    /// # Panics
    ///
    /// Panics if `boots` is zero.
    pub fn corrupt_reads(
        &self,
        ip: &str,
        path: &str,
        bytes: std::ops::Range<u64>,
        boots: u32,
    ) -> SimulationResult<bool> {
        let ip = parse_ip(ip)?;
        self.sim
            .corrupt_process_file_reads_gated(ip, path, bytes, boots)
            .map_err(|error| std::io::Error::from(error).into())
    }

    /// The copy of each record on `ip`'s disk
    /// ([`SimWorld::record_copies`](crate::SimWorld::record_copies)): to aim
    /// damage at one record.
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails.
    pub fn record_copies(&self, ip: &str) -> SimulationResult<Vec<crate::storage::RecordCopy>> {
        Ok(self.sim.record_copies(parse_ip(ip)?))
    }

    /// The damage `ip`'s disk shows, counted in records
    /// ([`SimWorld::record_damage`](crate::SimWorld::record_damage)).
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails.
    pub fn record_damage(&self, ip: &str) -> SimulationResult<crate::storage::RecordDamage> {
        Ok(self.sim.record_damage(parse_ip(ip)?))
    }

    /// Make reads and/or writes touching `sectors` of the file at `path` on
    /// `ip`'s disk fail with an I/O error, until
    /// [`clear_file_eio`](Self::clear_file_eio). Other processes' files at
    /// that path are unaffected. An immune machine (its group's
    /// [`only`](crate::SimulationBuilder::only) leaves out damage) is left
    /// alone.
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails or `ip` has no file at `path`.
    pub fn fail_file_with_eio(
        &self,
        ip: &str,
        path: &str,
        sectors: std::ops::Range<u64>,
        target: crate::storage::EioTarget,
    ) -> SimulationResult<()> {
        let ip = parse_ip(ip)?;
        if self.sim.is_storage_immune(ip) {
            crate::assert_reachable!("storage immunity: a scripted EIO is refused");
            return Ok(());
        }
        self.sim
            .fail_process_file_with_eio(ip, path, sectors, target)
            .map_err(|error| std::io::Error::from(error).into())
    }

    /// Clear the targeted EIO injections on the file at `path` on `ip`'s
    /// disk.
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails or `ip` has no file at `path`.
    pub fn clear_file_eio(
        &self,
        ip: &str,
        path: &str,
        target: crate::storage::EioTarget,
    ) -> SimulationResult<()> {
        let ip = parse_ip(ip)?;
        self.sim
            .clear_process_file_eio(ip, path, target)
            .map_err(|error| std::io::Error::from(error).into())
    }

    /// Remove a network partition between two IPs.
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails.
    pub fn heal_partition(&self, a: &str, b: &str) -> SimulationResult<()> {
        let a_ip = parse_ip(a)?;
        let b_ip = parse_ip(b)?;
        self.sim.restore_partition(a_ip, b_ip);
        Ok(())
    }

    /// Check whether two IPs are partitioned.
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails.
    pub fn is_partitioned(&self, a: &str, b: &str) -> SimulationResult<bool> {
        let a_ip = parse_ip(a)?;
        let b_ip = parse_ip(b)?;
        Ok(self.sim.is_partitioned(a_ip, b_ip))
    }

    /// Make the machine at `ip` slow, or healthy again with
    /// [`Slowness::HEALTHY`](crate::Slowness::HEALTHY): a gray failure, the
    /// machine stays alive (see [`SimWorld::set_slowness`]).
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails.
    pub fn set_slowness(&self, ip: &str, slowness: crate::Slowness) -> SimulationResult<()> {
        self.sim.set_slowness(parse_ip(ip)?, slowness);
        Ok(())
    }

    /// A gray-failure window opens at `ip` (see
    /// [`SimWorld::open_slow_window`]).
    pub(crate) fn open_slow_window(&self, ip: std::net::IpAddr, slowness: crate::Slowness) {
        self.sim.open_slow_window(ip, slowness);
    }

    /// A gray-failure window at `ip` ends (see
    /// [`SimWorld::close_slow_window`]).
    pub(crate) fn close_slow_window(&self, ip: std::net::IpAddr, slowness: crate::Slowness) {
        self.sim.close_slow_window(ip, slowness);
    }

    /// How slow the machine at `ip` is now (see [`SimWorld::slowness`]).
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails.
    pub fn slowness(&self, ip: &str) -> SimulationResult<crate::Slowness> {
        Ok(self.sim.slowness(parse_ip(ip)?))
    }

    /// Pause the process at `ip` for `duration` (see
    /// [`SimWorld::pause_process`]): none of its tasks runs until then. The
    /// fault engine does not judge a pause: the process loses no byte. A
    /// process that is down is not paused, so its next boot starts awake,
    /// and neither is one whose every task ended by itself.
    /// Returns whether the process was paused.
    #[must_use = "a process that is down or ended is not paused"]
    pub fn pause(&self, ip: std::net::IpAddr, duration: Duration) -> bool {
        if self.is_dead(&ip.to_string()) || !crate::executor::has_tasks(ip) {
            return false;
        }
        self.sim.pause_process(ip, duration);
        true
    }

    /// Step the wall clock of the machine at `ip` by `delta_ms`, forward or
    /// back (see [`SimWorld::step_wall_clock`]).
    pub fn step_wall_clock(&self, ip: std::net::IpAddr, delta_ms: i64) {
        self.sim.step_wall_clock(ip, delta_ms);
    }

    /// The sum of the wall-clock steps of the machine at `ip`, in
    /// milliseconds (see [`SimWorld::wall_clock_steps_ms`]).
    #[must_use]
    pub fn wall_clock_steps_ms(&self, ip: std::net::IpAddr) -> i64 {
        self.sim.wall_clock_steps_ms(ip)
    }

    /// Whether the process at `ip` is paused now.
    #[must_use]
    pub fn is_paused(&self, ip: std::net::IpAddr) -> bool {
        self.sim.is_paused(ip)
    }

    /// Give the disk of the process at `ip` a size limit, or lift it with
    /// `None`: it fills up and refuses growth with `ENOSPC` (see
    /// [`SimWorld::set_disk_capacity`]).
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails.
    pub fn set_disk_capacity(
        &self,
        ip: &str,
        capacity: Option<crate::DiskCapacity>,
    ) -> SimulationResult<()> {
        self.sim.set_disk_capacity(parse_ip(ip)?, capacity);
        Ok(())
    }

    /// The space on the disk of the process at `ip`, when it has a size
    /// limit (see [`SimWorld::disk_space`]).
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails.
    pub fn disk_space(&self, ip: &str) -> SimulationResult<Option<crate::DiskSpace>> {
        Ok(self.sim.disk_space(parse_ip(ip)?))
    }

    /// The seed's CPU model, if it is on (see
    /// [`SimWorld::set_cpu_model`]).
    #[must_use]
    pub fn cpu_model(&self) -> Option<crate::CpuModel> {
        self.sim.cpu_model()
    }

    /// The process metadata the built-in injectors filter victims with.
    pub(crate) fn process_info(&self) -> &ProcessInfo {
        &self.process_info
    }

    /// Get the seeded random provider.
    #[must_use]
    pub fn random(&self) -> &SimRandomProvider {
        &self.random
    }

    /// Get the simulated time provider.
    #[must_use]
    pub fn time(&self) -> &SimTimeProvider {
        &self.time
    }

    /// Sleep for `duration`.
    ///
    /// # Errors
    ///
    /// Returns [`SimulationError::SimulationShutdown`](crate::SimulationError::SimulationShutdown)
    /// when the run ends first: the runner's `Shutdown` event cut the sleep,
    /// because a workload returned or a stall guard fired. Propagate it with
    /// `?`: the runner takes an injector that stops with this error as one
    /// that stopped because the run ends, not as a failure.
    pub async fn sleep(&self, duration: Duration) -> SimulationResult<()> {
        self.time
            .sleep(duration)
            .await
            .map_err(|_| crate::SimulationError::SimulationShutdown)
    }

    /// Get the chaos-phase shutdown token.
    ///
    /// This token is cancelled at the chaos→recovery boundary,
    /// signaling fault injectors to stop.
    #[must_use]
    pub fn chaos_shutdown(&self) -> &tokio_util::sync::CancellationToken {
        &self.chaos_shutdown
    }

    /// Get every live server process IP (booted or spawned, not retired),
    /// read now.
    #[must_use]
    pub fn process_ips(&self) -> Vec<String> {
        self.process_info.membership.process_ips()
    }

    /// The run's live membership.
    #[must_use]
    pub fn membership(&self) -> &Membership {
        &self.process_info.membership
    }

    /// The membership version: +1 on every spawned process that boots and
    /// every retire.
    #[must_use]
    pub fn membership_version(&self) -> u64 {
        self.process_info.membership.version()
    }

    /// A copy of the live group registry, for process-group queries during
    /// fault injection.
    #[must_use]
    pub fn group_registry(&self) -> GroupRegistry {
        self.process_info.membership.group_registry()
    }

    /// Get the IPs of every process in a group (a `.processes()` /
    /// `.cluster()` registration, named after its process type), ascending.
    #[must_use]
    pub fn ips_in_group(&self, group: &str) -> Vec<String> {
        self.process_info
            .membership
            .ips_in_group(group)
            .into_iter()
            .map(|ip| ip.to_string())
            .collect()
    }

    /// Reboot a specific process by IP.
    ///
    /// For [`RebootKind::Graceful`]: schedules a `ProcessGracefulShutdown` event.
    /// The orchestrator cancels the per-process shutdown token, giving the process
    /// a grace period to drain buffers and clean up. After the grace period,
    /// a force-kill aborts the task and connections, then schedules restart.
    ///
    /// For [`RebootKind::Crash`] and [`RebootKind::CrashAndWipe`]: schedules a
    /// `ProcessForceKill` event at the crash instant. The orchestrator aborts
    /// the process task before aborting its connections and crashing (or
    /// wiping) its storage, then schedules the restart. The process runs no
    /// further application work during the recovery delay.
    ///
    /// Either way the process counts as dead from this call on (so the fault
    /// engine judges a second fault in the same tick with it down), and a process that
    /// is already dead — its kill scheduled, its restart not yet run — is left
    /// alone: rebooting it again would schedule a second restart that kills
    /// and replaces the incarnation the first one boots. A held-down process
    /// ([`crash`](Self::crash)) comes back through [`restart`](Self::restart).
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails or the operation is rejected by the simulator.
    pub fn reboot(&self, ip: &str, kind: RebootKind) -> SimulationResult<()> {
        let recovery_range = 1000..10000;
        let grace_range = 2000..5000;
        self.reboot_with_delays(ip, kind, &recovery_range, &grace_range)
    }

    /// Reboot a process with custom delay ranges.
    ///
    /// Like [`reboot`](Self::reboot) but with configurable recovery delay and
    /// grace period ranges (in milliseconds). Used by the built-in attrition injector to
    /// pass through [`Attrition`](super::process::Attrition) configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails or the operation is rejected by the simulator.
    pub fn reboot_with_delays(
        &self,
        ip: &str,
        kind: RebootKind,
        recovery_delay_range_ms: &std::ops::Range<usize>,
        grace_period_range_ms: &std::ops::Range<usize>,
    ) -> SimulationResult<()> {
        let ip_addr = parse_ip(ip)?;
        if self.retired(ip_addr) {
            return Ok(());
        }
        if self.is_dead(ip) {
            assert_reachable!("reboot: target already dead, skipped");
            tracing::debug!("Skipped reboot of already-dead process at IP {}", ip);
            return Ok(());
        }
        let Some(kind) = self.admit_reboot(ip_addr, kind) else {
            return Ok(());
        };

        match kind {
            RebootKind::Graceful => {
                assert_reachable!("reboot: graceful path");
                // Dead from the decision, like the crash path: the shutdown
                // event runs a tick later, and a budget checked in between
                // must already count this process.
                self.mark_dead(ip_addr, Death::Draining);
                let grace_ms = crate::sim::sim_random_range(grace_period_range_ms.clone()) as u64;
                let recovery_ms =
                    crate::sim::sim_random_range(recovery_delay_range_ms.clone()) as u64;
                self.sim.schedule_event(
                    crate::sim::Event::ProcessGracefulShutdown {
                        ip: ip_addr,
                        grace_period_ms: grace_ms,
                        recovery_delay_ms: recovery_ms,
                        generation: self.sim.process_generation(ip_addr),
                    },
                    Duration::from_nanos(1),
                );
                tracing::info!(
                    "Initiated graceful reboot for process at IP {} (grace={}ms, recovery={}ms)",
                    ip,
                    grace_ms,
                    recovery_ms
                );
            }
            RebootKind::Crash | RebootKind::CrashAndWipe | RebootKind::KillKeepCache => {
                assert_reachable!("reboot: crash path");
                self.mark_dead(ip_addr, Death::Down);
                let delay_ms = crate::sim::sim_random_range(recovery_delay_range_ms.clone()) as u64;
                let cause = match kind {
                    RebootKind::CrashAndWipe => ProcessKillKind::CrashAndWipe,
                    RebootKind::KillKeepCache => ProcessKillKind::KillKeepCache,
                    _ => ProcessKillKind::Crash,
                };
                // A crash is a force-kill, not just a restart: the orchestrator
                // owns the process handles, so route through ProcessForceKill so
                // the task dies now instead of surviving the recovery delay.
                self.sim.schedule_event(
                    crate::sim::Event::ProcessForceKill {
                        ip: ip_addr,
                        recovery_delay_ms: Some(delay_ms),
                        cause,
                        generation: self.sim.process_generation(ip_addr),
                    },
                    Duration::from_nanos(1),
                );
                tracing::info!("Crashed process at IP {} (recovery in {}ms)", ip, delay_ms);
            }
        }

        Ok(())
    }

    /// Crash a process **without scheduling a restart** (hold-down).
    ///
    /// Unlike [`reboot`](Self::reboot) with [`RebootKind::Crash`] — which
    /// combines the crash with a timer-based restart — this schedules only the
    /// force-kill: the process task is aborted, its connections die, and its
    /// unsynced storage state is lost, but no recovery timer is armed. The
    /// process stays down until an explicit [`restart`](Self::restart), so a
    /// scripted injector can hold a node down across a deterministic workload
    /// milestone (observed via [`state`](Self::state)).
    ///
    /// The crashed process counts toward [`dead_count`](Self::dead_count)
    /// until restarted.
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails.
    pub fn crash(&self, ip: &str) -> SimulationResult<()> {
        let ip_addr = parse_ip(ip)?;
        if self.retired(ip_addr) {
            return Ok(());
        }
        // Down with no time to come back: every copy the machine holds is
        // lost until the restart, so the engine judges a stop. A refused
        // stop becomes a restart in place, which loses nothing. A group
        // whose configuration leaves out reboots takes neither, and a
        // machine already stopped or being wiped stays as it is.
        if let Err(refusal) = self.sim.admit_fault(&Fault::Stop(ip_addr)) {
            if !matches!(refusal, crate::engine::Refusal::Rule { .. }) {
                tracing::debug!(%refusal, "hold-down refused");
                return Ok(());
            }
            tracing::debug!(%refusal, "hold-down refused");
            // A restart in place ends the boot too (see `admit_reboot`).
            if !self.sim.exit_allowed(ip_addr, true) {
                assert_reachable!("fault engine: a restart in place is refused");
                return Ok(());
            }
            assert_reachable!("fault engine: a hold-down becomes a restart in place");
            self.sim.decide_drain(ip_addr);
            return self.restart(ip);
        }
        let kind = RebootKind::Crash;
        assert_reachable!("crash: hold-down path");
        self.mark_dead(ip_addr, Death::Down);
        // A hold-down starts a new generation: a restart still pending from
        // an earlier reboot, or the kill of a grace period, must not end it.
        let generation = self.sim.advance_process_generation(ip_addr);
        self.sim.schedule_event(
            crate::sim::Event::ProcessForceKill {
                ip: ip_addr,
                recovery_delay_ms: None,
                cause: kill_cause(kind),
                generation,
            },
            Duration::from_nanos(1),
        );
        tracing::info!("Crashed process at IP {} (held down until restart)", ip);
        Ok(())
    }

    /// Crash a process now and restart it after exactly `down`: no draw is
    /// made, and the restart is a scheduled event, so it runs even once the
    /// chaos window has closed and this injector is gone.
    ///
    /// A process that already went down is left to its own restart. One that
    /// still runs in the grace period of a graceful reboot loses power now:
    /// the crash ends its grace, and `down` replaces the reboot's own
    /// recovery delay.
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails.
    pub fn crash_for(&self, ip: &str, down: Duration) -> SimulationResult<()> {
        self.crash_for_gated(ip, down).map(|_| ())
    }

    /// [`crash_for`](Self::crash_for), answering whether the process went
    /// down. The fault engine judges the crash like an attrition reboot: a
    /// crash the rule refuses becomes a kill that keeps the page cache, so
    /// the process still goes down and its memory still empties. Only a
    /// machine whose group takes no reboot, that the engine knows down, or
    /// whose end of boot the rule refuses stays up.
    pub(crate) fn crash_for_gated(&self, ip: &str, down: Duration) -> SimulationResult<bool> {
        let ip_addr = parse_ip(ip)?;
        if self.retired(ip_addr) {
            return Ok(false);
        }
        if self.is_down(ip_addr) {
            assert_reachable!("crash_for: target already down, skipped");
            return Ok(false);
        }
        let Some(kind) = self.admit_reboot(ip_addr, RebootKind::Crash) else {
            assert_reachable!("fault engine: a timed crash spares its victim");
            return Ok(false);
        };
        if kind == RebootKind::KillKeepCache {
            assert_reachable!("fault engine: a timed crash keeps the page cache");
        }
        if self.is_dead(ip) {
            assert_reachable!("crash_for: a crash cuts a grace period short");
        }
        self.mark_dead(ip_addr, Death::Down);
        self.sim.schedule_event(
            crate::sim::Event::ProcessForceKill {
                ip: ip_addr,
                recovery_delay_ms: Some(u64::try_from(down.as_millis()).unwrap_or(u64::MAX)),
                cause: kill_cause(kind),
                generation: self.sim.process_generation(ip_addr),
            },
            Duration::from_nanos(1),
        );
        tracing::info!(
            "Crashed process at IP {} as {:?} (restart in {:?})",
            ip,
            kind,
            down
        );
        Ok(true)
    }

    /// The fault engine's judgement of a reboot of `ip` of `kind`: the kind
    /// to run. A wipe the rule refuses becomes a crash, and a crash the
    /// rule refuses (its unsynced writes would cost a copy the shard cannot
    /// lose) becomes a kill that keeps the page cache. A graceful reboot
    /// and a kill that keeps the page cache keep every byte, and the engine
    /// counts them as a pause; it refuses them only when the end of the
    /// boot would abandon a declaration still being written whose bytes
    /// are damaged, and the copy that costs is needed. A machine whose
    /// group leaves out reboots, or that the engine knows down, takes none
    /// of them: `None`. Draws nothing.
    fn admit_reboot(&self, ip: std::net::IpAddr, kind: RebootKind) -> Option<RebootKind> {
        if !self.sim.fault_kind_allowed(ip, crate::engine::Kind::Reboot) {
            assert_reachable!("fault engine: a group takes no reboot");
            return None;
        }
        // A machine the engine knows down (a self-crash whose kill has not
        // landed yet, a stop) takes no reboot of any kind: its restart
        // would bring a stopped machine back.
        if !self.sim.fault_machine_up(ip) {
            tracing::debug!(%ip, "reboot of a machine that is not up skipped");
            return None;
        }
        let mut kind = kind;
        if kind == RebootKind::CrashAndWipe {
            match self.sim.admit_fault(&Fault::Wipe(ip)) {
                Ok(()) => return Some(kind),
                Err(refusal) => {
                    assert_reachable!("fault engine: a wipe becomes a crash");
                    tracing::debug!(%refusal, "wipe refused");
                    kind = RebootKind::Crash;
                }
            }
        }
        if kind == RebootKind::Crash
            && let Err(refusal) = self.sim.admit_fault(&Fault::Reboot(ip))
        {
            assert_reachable!("fault engine: a crash keeps the page cache");
            tracing::debug!(%refusal, "crash refused");
            kind = RebootKind::KillKeepCache;
        }
        // An end of the boot with no crash physics keeps every byte, but
        // abandons the declarations still being written: damage on their
        // bytes would cost the copy.
        if matches!(kind, RebootKind::Graceful | RebootKind::KillKeepCache)
            && !self.sim.exit_allowed(ip, true)
        {
            assert_reachable!("fault engine: an end of a boot is refused");
            return None;
        }
        Some(kind)
    }

    /// The run's shards, read-only: the book of every declaration, its
    /// counts, and the disks' ground truth (see [`Shards`]).
    #[must_use]
    pub fn shards(&self) -> Shards {
        Shards::new(ShardBook::of(&self.state).unwrap_or_default())
    }

    /// Explicitly restart a process, typically one held down by
    /// [`crash`](Self::crash).
    ///
    /// Schedules a `ProcessRestart` event: the orchestrator boots a fresh
    /// instance from the process factory and the process leaves
    /// [`dead_count`](Self::dead_count).
    ///
    /// Restarting a process that is still running is an in-place restart:
    /// the old boot is killed like a force kill — its task, the tasks it
    /// spawned and its connections (peers see them aborted); the disk keeps
    /// what it holds, but the boot's in-flight I/O fails and never lands —
    /// and recorded as a `ProcessForceKill` fault with cause
    /// [`ProcessKillKind::RestartInPlace`].
    /// The fresh instance boots one scheduler tick later, once the executor
    /// has dropped the old boot, so two boots of one process never run side
    /// by side.
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails.
    pub fn restart(&self, ip: &str) -> SimulationResult<()> {
        let ip_addr = parse_ip(ip)?;
        if self.retired(ip_addr) {
            return Ok(());
        }
        assert_reachable!("restart: explicit restart path");
        self.sim
            .schedule_process_restart(ip_addr, Duration::from_nanos(1));
        tracing::info!("Explicitly restarting process at IP {}", ip);
        Ok(())
    }

    /// Reboot a random alive server process.
    ///
    /// Picks a random process among those not currently dead and reboots it.
    /// Returns `Ok(None)` if every process is dead (or there are none).
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails or the operation is rejected by the simulator.
    pub fn reboot_random(&self, kind: RebootKind) -> SimulationResult<Option<String>> {
        let alive: Vec<String> = self
            .process_ips()
            .into_iter()
            .filter(|ip| !self.is_dead(ip))
            .collect();
        if alive.is_empty() {
            return Ok(None);
        }
        let idx = crate::sim::sim_random_range(0..alive.len());
        let ip = alive[idx].clone();
        self.reboot(&ip, kind)?;
        Ok(Some(ip))
    }

    /// Reboot all processes matching a tag key=value pair. Processes already
    /// dead are skipped (see [`reboot`](Self::reboot)).
    ///
    /// # Errors
    ///
    /// Returns an error if IP parsing fails or the operation is rejected by the simulator.
    pub fn reboot_tagged(
        &self,
        key: &str,
        value: &str,
        kind: RebootKind,
    ) -> SimulationResult<Vec<String>> {
        let matching_ips: Vec<String> = self
            .process_info
            .membership
            .ips_tagged(key, value)
            .into_iter()
            .map(|ip| ip.to_string())
            .collect();

        for ip in &matching_ips {
            self.reboot(ip, kind)?;
        }

        Ok(matching_ips)
    }

    /// A copy of the live machine registry, for failure-domain queries
    /// during fault injection.
    #[must_use]
    pub fn machine_registry(&self) -> MachineRegistry {
        self.process_info.membership.machine_registry()
    }

    /// Whether `ip` was retired: faults leave it alone.
    fn retired(&self, ip: std::net::IpAddr) -> bool {
        let retired = self.process_info.membership.is_retired(ip);
        if retired {
            assert_reachable!("deployment: a fault aimed at a retired process is dropped");
        }
        retired
    }

    /// Reboot every process collocated on a single machine — modeling correlated
    /// (shared-fate) failure.
    ///
    /// Returns the IPs that were rebooted (empty if the machine is unknown).
    ///
    /// # Errors
    ///
    /// Returns an error if the operation is rejected by the simulator.
    pub fn reboot_machine(
        &self,
        machine_id: &str,
        kind: RebootKind,
    ) -> SimulationResult<Vec<String>> {
        self.reboot_domain(DomainLevel::Machine, machine_id, kind)
    }

    /// Reboot every process in a failure domain (`level` + `id`) together.
    /// Processes already dead are skipped (see [`reboot`](Self::reboot)).
    ///
    /// Returns the IPs that were rebooted (empty if the domain is unknown).
    ///
    /// # Errors
    ///
    /// Returns an error if the operation is rejected by the simulator.
    pub fn reboot_domain(
        &self,
        level: DomainLevel,
        id: &str,
        kind: RebootKind,
    ) -> SimulationResult<Vec<String>> {
        let ips: Vec<String> = self
            .process_info
            .membership
            .machine_registry()
            .ips_in_domain(level, id)
            .into_iter()
            .map(|ip| ip.to_string())
            .collect();

        for ip in &ips {
            self.reboot(ip, kind)?;
        }

        Ok(ips)
    }
}

/// The force-kill cause for a crash of `kind`.
fn kill_cause(kind: RebootKind) -> ProcessKillKind {
    match kind {
        RebootKind::KillKeepCache => ProcessKillKind::KillKeepCache,
        RebootKind::CrashAndWipe => ProcessKillKind::CrashAndWipe,
        RebootKind::Graceful | RebootKind::Crash => ProcessKillKind::Crash,
    }
}

/// A fault injector that introduces failures during the chaos phase.
///
/// A chaos window after the first one
/// ([`SimulationBuilder::chaos_rounds`](crate::SimulationBuilder::chaos_rounds)):
/// the quiet gap before it and its own fresh injectors.
pub(crate) struct LaterWindow {
    /// How long the quiet gap before the window lasts.
    pub(crate) gap_before: Duration,
    /// The window's injectors, started when it starts.
    pub(crate) injectors: Vec<Box<dyn FaultInjector>>,
}

/// Fault injectors run concurrently with workloads when `chaos_duration` is set.
/// They are signaled to stop via `ctx.chaos_shutdown()` when the chaos duration
/// elapses. After all workloads complete, the system settles before checks run.
#[async_trait]
pub trait FaultInjector: Send + Sync + 'static {
    /// Name of this fault injector for reporting.
    fn name(&self) -> &str;

    /// Inject faults using the provided context.
    ///
    /// Should respect `ctx.chaos_shutdown()` to allow graceful termination.
    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()>;

    /// The attrition regime this injector runs, if it is the built-in
    /// attrition injector: the regime that decides a process's
    /// [reboot hints](moonpool_buggify::hint) too. Custom injectors keep
    /// the default `None`.
    #[doc(hidden)]
    fn hint_regime(&self) -> Option<super::process::Attrition> {
        None
    }
}

/// The pressure one seed puts on its shards, drawn once per run from the
/// simulation stream: there is no setting.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Pressure {
    /// How likely a round aims at a fault that leaves a shard no room:
    /// how much of the run the shards spend at the limit.
    edge: f64,
    /// How likely a round takes a quorum of one shard down by reboots.
    quorum: f64,
    /// How likely a process round strikes its victim again just after it
    /// restarts, while it replays its state or joins again.
    recovering: f64,
}

impl Pressure {
    /// The chances a seed draws from: from no pressure to near the limit.
    const EDGE: [f64; 4] = [0.0, 0.3, 0.6, 0.9];
    const QUORUM: [f64; 4] = [0.0, 0.05, 0.15, 0.3];
    const RECOVERING: [f64; 4] = [0.0, 0.1, 0.3, 0.6];

    /// Draw one seed's pressure.
    fn draw() -> Self {
        let edge = crate::sim::sim_random_range(0..Self::EDGE.len());
        let quorum = crate::sim::sim_random_range(0..Self::QUORUM.len());
        let recovering = crate::sim::sim_random_range(0..Self::RECOVERING.len());
        assert_sometimes_each!(
            "attrition_pressure",
            [
                ("edge", i64::try_from(edge).unwrap_or(i64::MAX)),
                ("quorum", i64::try_from(quorum).unwrap_or(i64::MAX)),
                ("recovering", i64::try_from(recovering).unwrap_or(i64::MAX))
            ]
        );
        Self {
            edge: Self::EDGE[edge],
            quorum: Self::QUORUM[quorum],
            recovering: Self::RECOVERING[recovering],
        }
    }

    /// Whether this round takes a chance of `probability`. Draws once.
    fn roll(probability: f64) -> bool {
        f64::from(crate::sim::sim_random_range(0..10000)) / 10000.0 < probability
    }
}

/// The weight of a target the rule allows. In a round that aims at the
/// edge, a fault that costs a shard a copy weighs more, and one that
/// leaves a shard no room more still. In another round, a machine that
/// already has a fault weighs more: faults pile up there for free. A
/// machine that holds a shard in a move always weighs more.
fn weight(aim: crate::engine::Aim, at_edge: bool) -> usize {
    let moving = 2 * usize::from(aim.moving);
    if at_edge {
        1 + moving
            + match aim.cost {
                crate::engine::Cost::Free => 0,
                crate::engine::Cost::Copy => 4,
                crate::engine::Cost::Edge => 20,
            }
    } else {
        1 + moving + 3 * usize::from(aim.faulted)
    }
}

/// The weaker kind a reboot falls back to when no target takes `kind`: a
/// wipe becomes a crash, a crash keeps the page cache. `None` after the
/// kinds that lose nothing.
fn weaker(kind: RebootKind) -> Option<RebootKind> {
    match kind {
        RebootKind::CrashAndWipe => Some(RebootKind::Crash),
        RebootKind::Crash => Some(RebootKind::KillKeepCache),
        RebootKind::Graceful | RebootKind::KillKeepCache => None,
    }
}

/// Built-in fault injector that reboots server processes.
///
/// Active only during the chaos phase. Each round draws a reboot kind by
/// weighted probability from the [`Attrition`](super::process::Attrition)
/// config, then the fault engine (see [`shard`](super::shard)) lists the
/// targets whose rule allows it, and the round draws one of them: a machine
/// that already has a fault, holds a shard in a move, or (on a share of
/// the rounds the seed draws) whose fault leaves a shard no room weighs
/// more. When no target takes the kind, the round tries the weaker kind
/// (a wipe becomes a crash, a crash keeps the page cache). On a share of
/// the rounds the seed draws, the round instead reboots enough machines of
/// one shard to take its quorum down for a while.
pub(crate) struct AttritionInjector {
    config: super::process::Attrition,
    pressure: Option<Pressure>,
}

impl AttritionInjector {
    /// Create a new attrition injector from the given configuration.
    pub(crate) fn new(config: super::process::Attrition) -> Self {
        Self {
            config,
            pressure: None,
        }
    }

    /// Whether this regime reboots at all: a regime whose reboot kinds all
    /// weigh zero is the never-reboot regime.
    fn reboots(&self) -> bool {
        self.config.prob_graceful + self.config.prob_crash + self.config.prob_wipe > 0.0
    }

    /// Draw a reboot kind by weighted probability and record coverage.
    fn choose_kind(&self) -> RebootKind {
        let rand_val = f64::from(crate::sim::sim_random_range(0..10000)) / 10000.0;
        let kind = self.config.choose_kind(rand_val);
        assert_sometimes_each!("attrition_reboot_kind", [("kind", kind as i64)]);
        kind
    }

    /// Configured recovery / grace-period delay ranges, with defaults.
    fn delay_ranges(&self) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
        (
            self.config.recovery_delay_ms.clone().unwrap_or(1000..10000),
            self.config.grace_period_ms.clone().unwrap_or(2000..5000),
        )
    }

    /// Record a chosen victim for coverage.
    fn note_victim(ctx: &FaultContext, ip: &str) {
        if ip.parse().is_ok_and(|ip| ctx.membership().was_spawned(ip)) {
            assert_reachable!("deployment: attrition picks a process spawned mid-run");
        }
    }

    /// Reboot `ip` at its own [hint](moonpool_buggify::hint), under this
    /// regime: with a kind and delays drawn as for a timed reboot, except
    /// that a graceful kind becomes [`RebootKind::Crash`], and the kind
    /// falls back to a weaker one as far as the rule needs. Returns whether
    /// the reboot was scheduled. The hinting process alone is rebooted,
    /// whatever the regime's failure scope.
    pub(crate) fn reboot_on_hint(&self, ctx: &FaultContext, ip: &str) -> SimulationResult<bool> {
        if ctx.is_dead(ip) || !self.reboots() {
            return Ok(false);
        }
        // A hint names a moment, and the hinting task never resumes: a
        // graceful reboot would let the other tasks drain and then force-kill
        // with no crash physics, so the moment would get no crash. A hint
        // draws a crash kind only. The draw stays the same.
        let kind = match self.choose_kind() {
            RebootKind::Graceful => {
                assert_reachable!("attrition: a graceful draw on a hint becomes a crash");
                RebootKind::Crash
            }
            kind => kind,
        };
        let Some(kind) = Self::strongest_allowed(ctx, ip, kind) else {
            return Ok(false);
        };
        Self::note_victim(ctx, ip);
        self.reboot(ctx, ip, kind)?;
        Ok(true)
    }

    /// The fault the engine judges for a reboot of `ip` of `kind`, if any:
    /// a graceful reboot and a kill that keeps the page cache keep every
    /// byte, and are judged on the group's kinds, the machine being up and
    /// the declarations the end of the boot abandons
    /// ([`exit_allowed`](crate::SimWorld::exit_allowed)).
    fn engine_fault(ip: std::net::IpAddr, kind: RebootKind) -> Option<Fault> {
        match kind {
            RebootKind::CrashAndWipe => Some(Fault::Wipe(ip)),
            RebootKind::Crash => Some(Fault::Reboot(ip)),
            RebootKind::Graceful | RebootKind::KillKeepCache => None,
        }
    }

    /// What a reboot of `ip` of `kind` would strike, if the rule allows it
    /// now: the group takes reboots, the engine knows the machine up, and
    /// the rule allows the fault. Draws nothing, counts nothing.
    fn aim(ctx: &FaultContext, ip: &str, kind: RebootKind) -> Option<crate::engine::Aim> {
        let addr: std::net::IpAddr = ip.parse().ok()?;
        if ctx.is_dead(ip)
            || !ctx
                .sim
                .fault_kind_allowed(addr, crate::engine::Kind::Reboot)
            || !ctx.sim.fault_machine_up(addr)
        {
            return None;
        }
        match Self::engine_fault(addr, kind) {
            Some(fault) => ctx.sim.aim_fault(&fault).ok(),
            None => ctx
                .sim
                .exit_allowed(addr, false)
                .then(crate::engine::Aim::default),
        }
    }

    /// The strongest kind, from `kind` down through the weaker ones, that
    /// the rule allows on `ip`; `None` when none is.
    fn strongest_allowed(ctx: &FaultContext, ip: &str, kind: RebootKind) -> Option<RebootKind> {
        let mut kind = Some(kind);
        while let Some(this) = kind {
            if Self::aim(ctx, ip, this).is_some() {
                return Some(this);
            }
            kind = weaker(this);
        }
        None
    }

    /// Reboot `ip` with this regime's delays. The engine judges the reboot
    /// again and counts it. Draws only the delays.
    fn reboot(&self, ctx: &FaultContext, ip: &str, kind: RebootKind) -> SimulationResult<()> {
        let (recovery_range, grace_range) = self.delay_ranges();
        ctx.reboot_with_delays(ip, kind, &recovery_range, &grace_range)
    }

    /// Choose a target among `live` for a reboot of `kind`. Each live
    /// machine offers the strongest kind, from `kind` down through the
    /// weaker ones, that the rule allows on it; a machine that takes `kind`
    /// itself weighs four times more, so a wipe finds a target whenever one
    /// exists, and a machine whose group takes only weaker kinds is still
    /// reachable. Draws once to choose.
    fn choose_target(
        ctx: &FaultContext,
        live: &[String],
        kind: RebootKind,
        at_edge: bool,
    ) -> Option<(String, RebootKind, crate::engine::Aim)> {
        let offers: Vec<(&String, RebootKind, crate::engine::Aim, usize)> = live
            .iter()
            .filter_map(|ip| {
                let mut this = Some(kind);
                while let Some(offer) = this {
                    if let Some(aim) = Self::aim(ctx, ip, offer) {
                        let full = if offer == kind { 4 } else { 1 };
                        return Some((ip, offer, aim, full * weight(aim, at_edge)));
                    }
                    this = weaker(offer);
                }
                None
            })
            .collect();
        let total: usize = offers.iter().map(|offer| offer.3).sum();
        if total == 0 {
            return None;
        }
        let mut at = crate::sim::sim_random_range(0..total);
        for (ip, offer, aim, weight) in offers {
            if at < weight {
                if offer != kind {
                    assert_sometimes_each!("attrition_weaker_kind", [("to", offer as i64)]);
                }
                return Some((ip.clone(), offer, aim));
            }
            at -= weight;
        }
        None
    }

    /// Reboot one allowed live process, chosen by the engine's weights.
    /// Returns the victim, if the round had one.
    fn inject_process(
        &self,
        ctx: &FaultContext,
        pressure: Pressure,
    ) -> SimulationResult<Option<String>> {
        // Only a live process can be killed: drawing a dead one would schedule
        // a second restart for it.
        let live: Vec<String> = ctx
            .process_ips()
            .into_iter()
            .filter(|ip| !ctx.is_dead(ip))
            .collect();
        if live.is_empty() {
            assert_reachable!("attrition: no live victim");
            return Ok(None);
        }
        let at_edge = Pressure::roll(pressure.edge);
        let mut kind = self.choose_kind();
        // A round that aims at the edge takes the strongest kind the
        // regime has: the one that costs a copy.
        if at_edge && self.config.prob_wipe > 0.0 {
            kind = RebootKind::CrashAndWipe;
        }
        let Some((ip, kind, aim)) = Self::choose_target(ctx, &live, kind, at_edge) else {
            assert_reachable!("attrition: the rule allows no reboot now");
            return Ok(None);
        };
        if aim.faulted {
            assert_reachable!("attrition: a fault piles up on a machine already faulted");
        }
        if aim.moving {
            assert_reachable!("attrition: a fault strikes a shard in a move");
        }
        if at_edge && aim.cost == crate::engine::Cost::Edge {
            assert_reachable!("attrition: a fault leaves a shard no room");
        }
        Self::note_victim(ctx, &ip);
        self.reboot(ctx, &ip, kind)?;
        Ok(Some(ip))
    }

    /// Strike `victim` again a drawn 0 to 500 ms after it restarts (plus up
    /// to 10 ms of polling): a crash during recovery, while it replays its
    /// state or joins again. Waits for the restart in steps of 10 ms; gives
    /// up when the chaos window closes first, when the victim leaves the
    /// run, or when it stays down past this regime's longest grace and
    /// recovery (another injector holds it down), so the regime never goes
    /// quiet. The fault engine judges the strike like any round, at
    /// the strongest kind the rule allows there. Draws the delay first,
    /// then the kind and the weights.
    async fn strike_recovering(&self, ctx: &FaultContext, victim: &str) -> SimulationResult<()> {
        let after = Duration::from_millis(
            u64::try_from(crate::sim::sim_random_range(0..500)).expect("a delay is non-negative"),
        );
        let (recovery, grace) = self.delay_ranges();
        let longest = Duration::from_millis(
            u64::try_from(recovery.end.saturating_add(grace.end)).unwrap_or(u64::MAX),
        );
        let gone = |ctx: &FaultContext| !ctx.process_ips().iter().any(|ip| ip == victim);
        let since = ctx.time().now();
        while ctx.is_dead(victim) {
            if ctx.chaos_shutdown().is_cancelled() || gone(ctx) {
                return Ok(());
            }
            if ctx.time().now().saturating_sub(since) > longest {
                assert_reachable!("attrition: a victim stays down past its recovery");
                return Ok(());
            }
            ctx.sleep(Duration::from_millis(10)).await?;
        }
        ctx.sleep(after).await?;
        if ctx.chaos_shutdown().is_cancelled() || ctx.is_dead(victim) || gone(ctx) {
            return Ok(());
        }
        let kind = self.choose_kind();
        let Some((ip, kind, _)) = Self::choose_target(ctx, &[victim.to_string()], kind, false)
        else {
            assert_reachable!("attrition: the rule spares a process in its recovery");
            return Ok(());
        };
        assert_reachable!("attrition: a fault strikes a process during its recovery");
        Self::note_victim(ctx, &ip);
        tracing::info!(%ip, ?kind, ?after, "attrition: striking a process just after its restart");
        self.reboot(ctx, &ip, kind)
    }

    /// Take one shard's quorum down for a while: reboot all but
    /// `needs - 1` of the machines of one of its sets that are up. A reboot
    /// is a pause, so the rule allows it while the copies it strikes hold
    /// no unsynced writes, and a crash it refuses keeps the page cache.
    /// Returns whether a quorum was taken. Draws to choose the set and the
    /// machines.
    fn take_quorum(&self, ctx: &FaultContext) -> SimulationResult<bool> {
        let quorums: Vec<crate::engine::Quorum> = ctx
            .sim
            .fault_quorums()
            .into_iter()
            .map(|mut quorum| {
                quorum.up.retain(|ip| {
                    let ip = ip.to_string();
                    !ctx.is_dead(&ip) && Self::aim(ctx, &ip, RebootKind::KillKeepCache).is_some()
                });
                quorum
            })
            .filter(|quorum| quorum.up.len() >= quorum.needs)
            .collect();
        if quorums.is_empty() {
            return Ok(false);
        }
        let quorum = &quorums[crate::sim::sim_random_range(0..quorums.len())];
        let mut up = quorum.up.clone();
        let take = up.len() + 1 - quorum.needs;
        for _ in 0..take {
            let ip = up.swap_remove(crate::sim::sim_random_range(0..up.len()));
            let ip = ip.to_string();
            Self::note_victim(ctx, &ip);
            // The regime's own kinds: a graceful-only regime takes its
            // quorums down gracefully.
            let drawn = self.choose_kind();
            let kind =
                Self::strongest_allowed(ctx, &ip, drawn).unwrap_or(RebootKind::KillKeepCache);
            self.reboot(ctx, &ip, kind)?;
        }
        assert_reachable!("attrition: a quorum goes down by reboots");
        tracing::info!(shard = %quorum.shard, take, "attrition: taking a quorum down by reboots");
        Ok(true)
    }

    /// Reboot every live process in a random failure domain *together*. A
    /// no-op when no locality topology is configured (`domains` empty).
    /// Domains holding no live process are never drawn, so earlier kills
    /// cannot make a round silently pick an empty group.
    fn inject_domain(
        &self,
        ctx: &FaultContext,
        level: DomainLevel,
        domains: &[String],
    ) -> SimulationResult<()> {
        let domain_ips = |domain: &String| -> Vec<String> {
            ctx.machine_registry()
                .ips_in_domain(level, domain)
                .into_iter()
                .map(|ip| ip.to_string())
                .filter(|ip| !ctx.is_dead(ip))
                .collect()
        };
        let domains: Vec<&String> = domains
            .iter()
            .filter(|domain| !domain_ips(domain).is_empty())
            .collect();
        if domains.is_empty() {
            return Ok(());
        }
        let di = crate::sim::sim_random_range(0..domains.len());
        let ips = domain_ips(domains[di]);
        let kind = self.choose_kind();
        assert_sometimes_each!(
            "attrition_domain_targeted",
            [("group_size", i64::try_from(ips.len()).unwrap_or(i64::MAX))]
        );
        // One at a time: the engine applies each admitted fault before it
        // judges the next, so the group is judged all together.
        for ip in &ips {
            // Each process at the strongest kind the rule allows there,
            // as a process round does.
            let Some(kind) = Self::strongest_allowed(ctx, ip, kind) else {
                continue;
            };
            Self::note_victim(ctx, ip);
            self.reboot(ctx, ip, kind)?;
        }
        Ok(())
    }
}

#[async_trait]
impl FaultInjector for AttritionInjector {
    fn name(&self) -> &'static str {
        "attrition"
    }

    fn hint_regime(&self) -> Option<super::process::Attrition> {
        Some(self.config.clone())
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        if !self.reboots() {
            assert_reachable!("attrition: the never-reboot regime");
        }
        let pressure = *self.pressure.get_or_insert_with(Pressure::draw);
        let interval = self.config.interval_ms.clone().unwrap_or(1000..5000);
        // An empty range is one value.
        let interval = interval.start..interval.end.max(interval.start + 1);
        while !ctx.chaos_shutdown().is_cancelled() {
            // Random delay between reboot attempts.
            let delay = Duration::from_millis(
                u64::try_from(crate::sim::sim_random_range(interval.clone()))
                    .expect("delay_ms is non-negative"),
            );
            ctx.sleep(delay).await?;
            if ctx.chaos_shutdown().is_cancelled() {
                break;
            }

            if ctx.process_ips().is_empty() || !self.reboots() {
                continue;
            }

            // A quorum round reboots processes one by one: a regime with a
            // correlated scope keeps its own rounds.
            if self.config.scope == AttritionScope::PerProcess
                && Pressure::roll(pressure.quorum)
                && self.take_quorum(ctx)?
            {
                continue;
            }
            match self.config.scope {
                AttritionScope::PerProcess => {
                    if let Some(victim) = self.inject_process(ctx, pressure)?
                        && Pressure::roll(pressure.recovering)
                    {
                        self.strike_recovering(ctx, &victim).await?;
                    }
                }
                AttritionScope::PerMachine => {
                    let machines = ctx.machine_registry().all_machines();
                    self.inject_domain(ctx, DomainLevel::Machine, &machines)?;
                }
                AttritionScope::PerZone => {
                    let zones = ctx.machine_registry().all_zones();
                    self.inject_domain(ctx, DomainLevel::Zone, &zones)?;
                }
                AttritionScope::PerDatacenter => {
                    let datacenters = ctx.machine_registry().all_datacenters();
                    self.inject_domain(ctx, DomainLevel::Datacenter, &datacenters)?;
                }
            }
        }
        Ok(())
    }
}

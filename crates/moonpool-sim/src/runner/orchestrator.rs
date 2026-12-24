//! Workload orchestration and iteration management.
//!
//! This module provides utilities for orchestrating workload execution
//! and managing simulation iterations.

use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures::FutureExt as _;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use crate::chaos::fault_events::SimFaultEvent;
use crate::chaos::state_handle::StateHandle;
use crate::observability::SimulationLayerHandle;
use crate::providers::{SimTaskProvider, TaskPanicTracker};
use crate::runner::app_metrics::{MetricsHandle, SourceFactory};
use crate::runner::builder::WorkloadClientInfo;
use crate::runner::context::{ProviderBundle, ProviderEnv, ProviderFactory, SimContext};
use crate::runner::deployment::{Deployment, SpawnFactories};
use crate::runner::fault_injector::{FaultContext, FaultInjector, LaterWindow};
use crate::runner::membership::Membership;
use crate::runner::tags::ProcessTags;
use crate::runner::topology::{TopologyFactory, TopologyInputs};
use crate::runner::workload::Workload;
use crate::sim::{ProcessKillKind, SimWorld};
use crate::{SimulationResult, assert_reachable};

use super::process_manager::{PendingGrace, ProcessConfig, ProcessEnv, ProcessManager};
use super::report::SimulationMetrics;
use super::stall::{RunStallGuard, StallOutcome};

/// How many events the settle phase may step before it fails the seed with
/// [`SettleTimeout`](crate::SimulationError::SettleTimeout). With every
/// process aborted and no task polled, only the engines' own chains of
/// events (deliveries, buffered sends, storage completions) remain, and they
/// end; a queue that is still busy after this many steps leaks work.
const SETTLE_EVENT_LIMIT: u64 = 1_000_000;

/// Orchestrates workload execution and event processing.
pub(crate) struct WorkloadOrchestrator<P>(std::marker::PhantomData<P>);

/// Result of a completed workload task.
type WorkloadResult<P> = (Box<dyn Workload<P>>, SimulationResult<()>);

/// Workloads returned from one phase alongside their results.
type CompletedWorkloads<P> = (Vec<Box<dyn Workload<P>>>, Vec<SimulationResult<()>>);

/// Workloads, contexts and results returned by the setup phase, plus whether
/// any `setup()` failed.
type SetupOutput<P> = (
    Vec<Box<dyn Workload<P>>>,
    Vec<SimContext<P>>,
    Vec<SimulationResult<()>>,
    bool,
);

/// Result returned by a spawned `setup()` task: the workload, its context,
/// and the setup result.
type SetupTaskOutput<P> = (Box<dyn Workload<P>>, SimContext<P>, SimulationResult<()>);

/// Workloads paired with their contexts, in the same order.
type WorkloadsWithContexts<P> = (Vec<Box<dyn Workload<P>>>, Vec<SimContext<P>>);

/// The workloads and fault injectors of one iteration.
type Actors<P> = (
    Vec<Box<dyn Workload<P>>>,
    Vec<Box<dyn FaultInjector>>,
    Vec<LaterWindow>,
);

/// Result of a completed fault injector task.
type InjectorResult = SimulationResult<()>;

/// Per-injector join handles (in option slots so they can be drained).
type InjectorHandleSlots = Vec<Option<crate::executor::JoinHandle<InjectorResult>>>;

/// Per-workload join handles (in option slots so they can be drained).
type WorkloadHandleSlots<P> = Vec<Option<crate::executor::JoinHandle<WorkloadResult<P>>>>;

/// An iteration that ended with no results: a workload task was lost, or a
/// stall guard gave up.
#[derive(Debug)]
pub(crate) struct Deadlock {
    /// The stall guard that breached last, if any did.
    pub(crate) stall: Option<&'static str>,
}

/// The per-iteration shared borrows and scalars every phase threads through.
struct IterationEnv<'a, P: ProviderBundle> {
    metrics: &'a MetricsHandle,
    state: &'a StateHandle,
    obs: &'a SimulationLayerHandle,
    shutdown_signal: &'a CancellationToken,
    task_panics: &'a TaskPanicTracker,
    /// `(name, ip)` pairs for the workloads.
    workload_info: &'a [(String, String)],
    /// Per-workload client identity info parallel to `workload_info`.
    client_info: &'a [WorkloadClientInfo],
    topology: &'a TopologyMetadata,
    /// Factories of the groups workloads start mid-run.
    spawn_factories: &'a SpawnFactories<P>,
    /// Builds each actor's providers bundle.
    providers: &'a ProviderFactory<P>,
    /// The application-metrics factory, to give a spawned node its source.
    metrics_factory: Option<&'a SourceFactory>,
    seed: u64,
    iteration_count: usize,
    run_time_budget: Duration,
    /// The stall guards that breached in this iteration, by reason. Each one
    /// fails the seed, also when the shutdown it triggered let the seed end.
    stalls: &'a std::sync::Mutex<Vec<&'static str>>,
}

impl<P: ProviderBundle> IterationEnv<'_, P> {
    /// The deadlock verdict for this iteration.
    fn deadlock(&self) -> Deadlock {
        Deadlock {
            stall: self.lock_stalls().last().copied(),
        }
    }

    fn lock_stalls(&self) -> std::sync::MutexGuard<'_, Vec<&'static str>> {
        self.stalls
            .lock()
            .expect("Mutex poisoned: prior task panicked")
    }

    /// The environment a booted or restarted process builds its context from.
    fn process_env<'b>(&'b self, sim: &'b crate::sim::WeakSimWorld) -> ProcessEnv<'b, P> {
        ProcessEnv {
            sim,
            state: self.state,
            obs: self.obs,
            metrics: self.metrics,
            shutdown_signal: self.shutdown_signal,
            membership: &self.topology.membership,
            spawn_factories: self.spawn_factories,
            providers: self.providers,
        }
    }

    /// The deployment handle of a workload context.
    fn workload_deployment(&self, sim: &SimWorld) -> Deployment<P> {
        Deployment::new(
            self.topology.membership.clone(),
            sim.downgrade(),
            self.spawn_factories.clone(),
            false,
        )
    }
}

/// A phase's stall guards, plus whether the phase already asked its actors
/// to shut down.
struct PhaseStall {
    guard: RunStallGuard,
    shutdown_triggered: bool,
}

impl PhaseStall {
    /// Arm the guards at the current simulation time.
    fn new<P: ProviderBundle>(sim: &SimWorld, env: &IterationEnv<'_, P>) -> Self {
        Self {
            guard: RunStallGuard::new(
                sim.current_time(),
                env.run_time_budget,
                env.seed,
                env.iteration_count,
            ),
            shutdown_triggered: false,
        }
    }

    /// Evaluate both stall guards (virtual-time budget + classic no-progress
    /// detector) after one loop pass and act on the most severe verdict: a
    /// first breach triggers shutdown and is recorded, so the seed fails.
    /// Returns `true` on deadlock.
    fn deadlocked<P: ProviderBundle>(
        &mut self,
        sim: &mut SimWorld,
        env: &IterationEnv<'_, P>,
        current_active: usize,
        initial_active: usize,
        initial_event_count: usize,
    ) -> bool {
        match self.guard.evaluate(
            sim,
            self.shutdown_triggered,
            current_active,
            initial_active,
            initial_event_count,
        ) {
            StallOutcome::Ok => false,
            StallOutcome::Breached(reason) => {
                env.lock_stalls().push(reason);
                trigger_shutdown(sim, env);
                self.shutdown_triggered = true;
                self.guard.reset_after_shutdown();
                false
            }
            StallOutcome::Deadlock(reason) => {
                env.lock_stalls().push(reason);
                true
            }
        }
    }
}

/// The chaos windows of one run
/// ([`SimulationBuilder::chaos_rounds`](crate::SimulationBuilder::chaos_rounds)).
struct Windows {
    /// The token that stops the injectors of the window that runs.
    current: CancellationToken,
    /// The windows still to come, in order.
    later: std::collections::VecDeque<LaterWindow>,
    /// While the run is in a quiet gap: the injectors of the window after it.
    gap_injectors: Option<Vec<Box<dyn FaultInjector>>>,
    /// While the run is in a quiet gap: the latest time at which the next
    /// window starts, when a new shard still waits for its first records.
    latest_start: Duration,
}

/// How often the end of a quiet gap looks again at a shard that still waits
/// for its first records.
const FIRST_RECORDS_POLL: Duration = Duration::from_millis(10);

impl Windows {
    fn new(current: CancellationToken, later: Vec<LaterWindow>) -> Self {
        Self {
            current,
            later: later.into(),
            gap_injectors: None,
            latest_start: Duration::ZERO,
        }
    }
}

/// Aggregated borrows needed to drive the run phase.
struct RunPhaseInputs<'a, P: ProviderBundle> {
    chaos_shutdown: &'a CancellationToken,
    /// The chaos windows still to run, and the token of the current one.
    windows: Windows,
    chaos_duration: Option<Duration>,
    chaos_until_run_ends: bool,
    workload_handles: &'a mut WorkloadHandleSlots<P>,
    workload_collected: &'a mut [Option<WorkloadResult<P>>],
    workload_ips: &'a [String],
    injector_handles: &'a mut InjectorHandleSlots,
    /// The errors of the injectors that returned `Err` during the run.
    injector_errors: &'a mut Vec<SimulationResult<()>>,
}

/// Inputs to [`WorkloadOrchestrator::orchestrate_workloads`].
pub(crate) struct OrchestrateInputs<'a, P: ProviderBundle> {
    /// Workloads to drive through setup/run/check.
    pub(crate) workloads: Vec<Box<dyn Workload<P>>>,
    /// Fault injectors to spawn during the chaos phase (its first window).
    pub(crate) fault_injectors: Vec<Box<dyn FaultInjector>>,
    /// The later chaos windows of a run with
    /// [`SimulationBuilder::chaos_rounds`](crate::SimulationBuilder::chaos_rounds).
    pub(crate) later_windows: Vec<LaterWindow>,
    /// Shared observability handle for the simulation.
    pub(crate) obs: SimulationLayerHandle,
    /// `(name, ip)` pairs for the workloads.
    pub(crate) workload_info: &'a [(String, String)],
    /// Per-workload client identity info parallel to `workload_info`.
    pub(crate) client_info: &'a [WorkloadClientInfo],
    /// Optional process configuration (booted server processes).
    pub(crate) process_config: Option<ProcessConfig<'a, P>>,
    /// Iteration seed.
    pub(crate) seed: u64,
    /// Simulation world (consumed and driven through phases).
    pub(crate) sim: SimWorld,
    /// Optional chaos duration; `None` disables fault injection.
    pub(crate) chaos_duration: Option<Duration>,
    /// Whether chaos ends with the run phase, `chaos_duration` its cap, and
    /// `check()` runs on the live processes
    /// ([`SimulationBuilder::chaos_until_run_ends`](crate::SimulationBuilder::chaos_until_run_ends)).
    pub(crate) chaos_until_run_ends: bool,
    /// Builds one application-metrics source per node IP, or `None` when the
    /// simulation registered no metrics factory.
    pub(crate) metrics_factory: Option<&'a SourceFactory>,
    /// Iteration count (used for diagnostics on deadlock).
    pub(crate) iteration_count: usize,
    /// Virtual-time budget for the run phase. If simulated time advances past
    /// this bound while workloads are still running, the run is declared a
    /// deadlock. See [`DEFAULT_RUN_TIME_BUDGET`](super::stall::DEFAULT_RUN_TIME_BUDGET).
    pub(crate) run_time_budget: Duration,
    /// How many processes workloads may spawn in this run.
    pub(crate) max_spawns: usize,
    /// The values the seed plan publishes in the run's state
    /// ([`SeedPlan::publish`](crate::SeedPlan::publish)).
    pub(crate) seed_values: &'a [(String, u64)],
    /// Per-iteration accounting for detached task panics.
    pub(crate) task_panics: TaskPanicTracker,
    /// Builds each actor's providers bundle.
    pub(crate) providers: &'a ProviderFactory<P>,
}

/// Successful output of [`WorkloadOrchestrator::orchestrate_workloads`].
pub(crate) struct OrchestrateOutput<P: ProviderBundle> {
    /// Workloads returned to the caller for reuse.
    pub(crate) workloads: Vec<Box<dyn Workload<P>>>,
    /// Per-workload results from setup + run + check.
    pub(crate) results: Vec<SimulationResult<()>>,
    /// Simulation metrics extracted from `sim`.
    pub(crate) metrics: SimulationMetrics,
}

/// Topology metadata derived from a workload/process configuration: the
/// per-iteration registries every workload and process context is built from.
struct TopologyMetadata {
    /// The run's live membership, starting from the boot shape.
    membership: Membership,
    all_entities: Vec<(String, String)>,
}

/// Result of [`WorkloadOrchestrator::boot_and_setup`]: continue running or
/// early-exit because setup failed.
enum BootAndSetupOutcome<'pm, P: ProviderBundle> {
    /// Setup succeeded; continue into the chaos + run phase.
    ///
    /// `process_manager` is boxed to keep this variant from dwarfing
    /// `SetupFailed` (it carries the tag + machine registries).
    Continue {
        workloads: Vec<Box<dyn Workload<P>>>,
        contexts: Vec<SimContext<P>>,
        process_manager: Box<ProcessManager<'pm, P>>,
    },
    /// Setup failed; surface the partial results to the caller.
    SetupFailed {
        workloads: Vec<Box<dyn Workload<P>>>,
        results: Vec<SimulationResult<()>>,
    },
}

impl<P: ProviderBundle> WorkloadOrchestrator<P> {
    /// Execute all workloads using the unified lifecycle:
    /// boot → setup → run (with optional chaos) → settle → check.
    ///
    /// Setup and check run inside the cooperative event loop so network
    /// RPCs don't deadlock. When `chaos_duration` is set, fault injectors
    /// run concurrently with workloads and stop when the duration elapses.
    /// After all workloads complete, a settle phase drains remaining events.
    ///
    /// Returns the workloads back to the caller for reuse across iterations;
    /// fault injectors are consumed by the run.
    pub(crate) async fn orchestrate_workloads(
        inputs: OrchestrateInputs<'_, P>,
    ) -> Result<OrchestrateOutput<P>, Deadlock> {
        let OrchestrateInputs {
            workloads,
            fault_injectors,
            later_windows,
            obs,
            workload_info,
            client_info,
            process_config,
            seed,
            mut sim,
            chaos_duration,
            chaos_until_run_ends,
            metrics_factory,
            iteration_count,
            run_time_budget,
            max_spawns,
            seed_values,
            task_panics,
            providers,
        } = inputs;
        crate::chaos::window::set_chaos_ended_at(None);
        crate::chaos::window::set_chaos_window(0);

        Self::log_orchestration_start(&workloads, &fault_injectors, process_config.as_ref());

        let topology =
            Self::build_topology_metadata(workload_info, process_config.as_ref(), max_spawns);
        let spawn_factories = SpawnFactories::default();

        // Shared state for cross-workload publish/get communication. Event
        // timelines and invariants live on `obs` (SimulationLayer).
        let state = StateHandle::new();
        for (key, value) in seed_values {
            state.publish(key, *value);
        }
        // The run's shard book, around the fault engine: every `shard!`
        // declaration lands in it, each process group adds its machines
        // with its fault configuration, and every reboot, wipe and storage
        // fault asks it.
        let shard_book = crate::runner::shard::ShardBook::new();
        if let Some(config) = process_config.as_ref() {
            for (group, faults) in &config.faults {
                let ips = config.group_registry.ips_in_group(group);
                shard_book.add_group(group, &ips, faults);
            }
        }
        sim.set_storage_immune(shard_book.immune());
        state.publish(crate::runner::shard::SHARD_BOOK_KEY, shard_book.clone());
        sim.set_shard_book(Some(shard_book.clone()));
        moonpool_buggify::shard::set_sink(Box::new(crate::runner::shard::ShardSink::new(
            shard_book,
            sim.downgrade(),
        )));
        let metrics = Self::build_metrics(metrics_factory, &topology.all_entities, &obs);
        let shutdown_signal = CancellationToken::new();
        let stalls = std::sync::Mutex::new(Vec::new());
        let env = &IterationEnv {
            metrics: &metrics,
            state: &state,
            obs: &obs,
            shutdown_signal: &shutdown_signal,
            task_panics: &task_panics,
            workload_info,
            client_info,
            topology: &topology,
            spawn_factories: &spawn_factories,
            providers,
            metrics_factory,
            seed,
            iteration_count,
            run_time_budget,
            stalls: &stalls,
        };

        let mut output = Self::run_phases(
            &mut sim,
            env,
            process_config,
            (workloads, fault_injectors, later_windows),
            (chaos_duration, chaos_until_run_ends),
        )
        .await?;
        // A stall fails the seed. The shutdown it triggered only lets the
        // seed end: a workload that obeys `ctx.shutdown()` returns `Ok`.
        for reason in stalls
            .into_inner()
            .expect("Mutex poisoned: prior task panicked")
        {
            output
                .results
                .push(Err(crate::SimulationError::Stall(reason.to_string())));
        }
        Ok(output)
    }

    /// Boot, set up, run and check one iteration in `env`.
    async fn run_phases(
        sim: &mut SimWorld,
        env: &IterationEnv<'_, P>,
        process_config: Option<ProcessConfig<'_, P>>,
        (workloads, fault_injectors, later_windows): Actors<P>,
        (chaos_duration, chaos_until_run_ends): (Option<Duration>, bool),
    ) -> Result<OrchestrateOutput<P>, Deadlock> {
        let (workloads, contexts, mut process_manager) =
            match Self::boot_and_setup(sim, env, process_config, workloads).await? {
                BootAndSetupOutcome::Continue {
                    workloads,
                    contexts,
                    process_manager,
                } => (workloads, contexts, *process_manager),
                BootAndSetupOutcome::SetupFailed { workloads, results } => {
                    return Ok(OrchestrateOutput {
                        workloads,
                        results,
                        metrics: Self::extract_metrics(sim, env.metrics, &env.topology.membership),
                    });
                }
            };

        // `check()` gets the context `setup()` and `run()` had: the bundle is
        // built once per workload, and a clone shares its handles.
        let check_contexts = contexts.clone();
        let ((returned_workloads, mut results), injectors) = Self::do_chaos_and_run_phase(
            sim,
            &mut process_manager,
            env,
            (workloads, contexts),
            (fault_injectors, later_windows),
            (chaos_duration, chaos_until_run_ends),
        )
        .await?;

        if chaos_until_run_ends {
            return Self::finalize_live_check(
                sim,
                &mut process_manager,
                env,
                (returned_workloads, results),
                check_contexts,
                injectors,
            )
            .await;
        }
        results.extend(Self::stop_injectors(injectors).await);
        Self::finalize_orchestration(
            sim,
            &mut process_manager,
            env,
            (returned_workloads, check_contexts),
            results,
        )
        .await
    }

    /// The end of a run whose chaos ended with its run phase
    /// ([`SimulationBuilder::chaos_until_run_ends`](crate::SimulationBuilder::chaos_until_run_ends)):
    /// `check()` runs on the live processes in the quiet tail, and only then
    /// are the injectors stopped, the processes aborted and the scheduler
    /// settled.
    async fn finalize_live_check(
        sim: &mut SimWorld,
        process_manager: &mut ProcessManager<'_, P>,
        env: &IterationEnv<'_, P>,
        (returned_workloads, mut results): CompletedWorkloads<P>,
        check_contexts: Vec<SimContext<P>>,
        injectors: InjectorHandleSlots,
    ) -> Result<OrchestrateOutput<P>, Deadlock> {
        assert_reachable!("phase: check runs on live processes");
        let (final_workloads, check_results) = Self::do_check_phase(
            sim,
            (returned_workloads, check_contexts),
            env,
            Some(&mut *process_manager),
        )
        .await
        .map_err(|()| env.deadlock())?;
        // The quiet tail ran in `check()`, on the live processes: every
        // shard must be able to advance again.
        sim.check_shards_settled();
        results.extend(check_results);
        trigger_shutdown(sim, env);
        results.extend(Self::stop_injectors(injectors).await);
        process_manager.abort_all();
        for panic in process_manager.take_panics() {
            results.push(Err(crate::SimulationError::InvalidState(format!(
                "process at {} panicked: {}",
                panic.ip, panic.message
            ))));
        }
        if let Some(settle_err) = Self::settle_phase(sim) {
            // Flush the settle faults into the timeline for the seed's
            // report, then keep the workload and check errors beside the
            // settle error.
            Self::pump_observability(sim, env.obs);
            results.push(Err(settle_err));
            return Ok(OrchestrateOutput {
                workloads: final_workloads,
                results,
                metrics: Self::extract_metrics(sim, env.metrics, &env.topology.membership),
            });
        }
        Self::pump_observability(sim, env.obs);
        let metrics = Self::extract_metrics(sim, env.metrics, &env.topology.membership);
        Ok(OrchestrateOutput {
            workloads: final_workloads,
            results,
            metrics,
        })
    }

    /// Build topology metadata (process IPs, tag registry, combined entity
    /// list) from the workload info and optional process config.
    fn build_topology_metadata(
        workload_info: &[(String, String)],
        process_config: Option<&ProcessConfig<'_, P>>,
        max_spawns: usize,
    ) -> TopologyMetadata {
        let membership = process_config.map_or_else(
            || {
                Membership::new(
                    crate::runner::groups::GroupRegistry::new(),
                    crate::runner::tags::TagRegistry::new(),
                    crate::runner::locality::MachineRegistry::new(),
                    std::collections::BTreeMap::new(),
                    Vec::new(),
                    max_spawns,
                )
            },
            |pc| pc.membership(max_spawns),
        );
        let all_entities = workload_info
            .iter()
            .chain(process_config.map_or(&[][..], |pc| pc.info.as_slice()))
            .cloned()
            .collect();
        TopologyMetadata {
            membership,
            all_entities,
        }
    }

    /// Boot processes, build per-workload contexts, and run the setup phase.
    /// Returns either the state needed to continue into the run phase, or an
    /// early-exit signal if setup failed.
    async fn boot_and_setup<'pm>(
        sim: &mut SimWorld,
        env: &IterationEnv<'_, P>,
        process_config: Option<ProcessConfig<'pm, P>>,
        workloads: Vec<Box<dyn Workload<P>>>,
    ) -> Result<BootAndSetupOutcome<'pm, P>, Deadlock> {
        let mut process_manager =
            Self::boot_process_manager(process_config, sim, env).map_err(|()| env.deadlock())?;

        let contexts = Self::build_workload_contexts(sim, env).map_err(|()| env.deadlock())?;

        let (workloads, contexts, setup_results, setup_failed) =
            Self::do_setup_phase(workloads, contexts, sim, &mut process_manager, env)
                .await
                .map_err(|()| env.deadlock())?;
        if setup_failed {
            process_manager.abort_all();
            return Ok(BootAndSetupOutcome::SetupFailed {
                workloads,
                results: setup_results,
            });
        }
        Ok(BootAndSetupOutcome::Continue {
            workloads,
            contexts,
            process_manager: Box::new(process_manager),
        })
    }

    /// Start the fault injectors, then drive the cooperative run loop, and
    /// collect the per-workload results.
    async fn do_chaos_and_run_phase(
        sim: &mut SimWorld,
        process_manager: &mut ProcessManager<'_, P>,
        env: &IterationEnv<'_, P>,
        (workloads, contexts): WorkloadsWithContexts<P>,
        (fault_injectors, later_windows): (Vec<Box<dyn FaultInjector>>, Vec<LaterWindow>),
        (chaos_duration, chaos_until_run_ends): (Option<Duration>, bool),
    ) -> Result<(CompletedWorkloads<P>, InjectorHandleSlots), Deadlock> {
        let chaos_shutdown = CancellationToken::new();
        // Each window but the last stops its injectors with its own token, a
        // child of the run's: the run's token still stops every window.
        let first_window = if later_windows.is_empty() {
            chaos_shutdown.clone()
        } else {
            chaos_shutdown.child_token()
        };
        sim.start_buggified_delay_window(chaos_duration);
        let mut injector_handles = Self::start_fault_injectors(
            fault_injectors,
            chaos_duration,
            sim,
            process_manager,
            env,
            &first_window,
        );

        let total_workloads = workloads.len();
        let (handles, workload_ips) =
            Self::spawn_workload_tasks("run", workloads, contexts, |mut w, ctx| async move {
                let result = w.run(&ctx).await;
                (w, result)
            });
        let mut workload_handles: WorkloadHandleSlots<P> = handles.into_iter().map(Some).collect();
        let mut workload_collected: Vec<Option<WorkloadResult<P>>> =
            (0..total_workloads).map(|_| None).collect();
        let mut injector_errors = Vec::new();
        Self::drive_run_phase(
            sim,
            process_manager,
            env,
            RunPhaseInputs {
                chaos_shutdown: &chaos_shutdown,
                windows: Windows::new(first_window, later_windows),
                chaos_duration,
                chaos_until_run_ends,
                workload_handles: &mut workload_handles,
                workload_collected: &mut workload_collected,
                workload_ips: &workload_ips,
                injector_handles: &mut injector_handles,
                injector_errors: &mut injector_errors,
            },
        )
        .await?;

        let (returned, mut results) =
            Self::collect_workload_results(workload_collected, total_workloads, &workload_ips)
                .map_err(|()| env.deadlock())?;
        // An injector that failed ran less chaos than its author asked for:
        // the seed fails.
        results.extend(injector_errors);
        Ok(((returned, results), injector_handles))
    }

    /// Abort every process, settle the world, and run the check phase.
    /// Returns the final orchestration output.
    async fn finalize_orchestration(
        sim: &mut SimWorld,
        process_manager: &mut ProcessManager<'_, P>,
        env: &IterationEnv<'_, P>,
        (returned_workloads, check_contexts): WorkloadsWithContexts<P>,
        mut results: Vec<SimulationResult<()>>,
    ) -> Result<OrchestrateOutput<P>, Deadlock> {
        // === 5. ABORT ALL PROCESSES ===
        process_manager.abort_all();
        // A process that panicked is a failed run, whether or not a workload
        // noticed the dead server: the panic was recorded where it happened
        // (`spawn_process`), and here it becomes part of the seed's verdict.
        for panic in process_manager.take_panics() {
            results.push(Err(crate::SimulationError::InvalidState(format!(
                "process at {} panicked: {}",
                panic.ip, panic.message
            ))));
        }

        // === 6. SETTLE ===
        if let Some(settle_err) = Self::settle_phase(sim) {
            // Flush the settle faults into the timeline for the seed's
            // report, then keep the workload errors beside the settle error.
            Self::pump_observability(sim, env.obs);
            results.push(Err(settle_err));
            return Ok(OrchestrateOutput {
                workloads: returned_workloads,
                results,
                metrics: Self::extract_metrics(sim, env.metrics, &env.topology.membership),
            });
        }
        // Faults recorded during settle carry their own timestamps; one pump
        // suffices to flush them into the timeline.
        Self::pump_observability(sim, env.obs);

        // === 7. CHECK PHASE (executor spawn + cooperative stepping) ===
        // The quiet tail ended with the run phase: every shard must be able
        // to advance again.
        sim.check_shards_settled();
        let (final_workloads, check_results) =
            Self::do_check_phase(sim, (returned_workloads, check_contexts), env, None)
                .await
                .map_err(|()| env.deadlock())?;
        // A `check()` verdict is part of the iteration's result: a workload
        // whose `run()` succeeded but whose final validation returned `Err`
        // (or panicked) fails the seed exactly as a failing `run()` does.
        results.extend(check_results);
        // Scraped last, after `check()` has run: a workload that drives its
        // final requests from `check()` still has them counted.
        let sim_metrics = Self::extract_metrics(sim, env.metrics, &env.topology.membership);

        Ok(OrchestrateOutput {
            workloads: final_workloads,
            results,
            metrics: sim_metrics,
        })
    }

    /// Run the entire check phase: spawn `check()` futures on the contexts
    /// the workloads had in setup and run, drive the cooperative loop, and collect the
    /// resulting workloads beside each one's `check()` verdict.
    ///
    /// A `check()` that does not return its owned workload stops the campaign,
    /// because later seeds cannot safely recreate an instance workload.
    ///
    /// # Errors
    ///
    /// Returns `Err(())` if a check task is lost.
    async fn do_check_phase(
        sim: &mut SimWorld,
        (workloads, check_contexts): WorkloadsWithContexts<P>,
        env: &IterationEnv<'_, P>,
        process_manager: Option<&mut ProcessManager<'_, P>>,
    ) -> Result<CompletedWorkloads<P>, ()> {
        let (check_handles, check_ips) = Self::spawn_workload_tasks(
            "check",
            workloads,
            check_contexts,
            |mut w, ctx| async move {
                let result = w.check(&ctx).await;
                if let Err(ref e) = result {
                    tracing::error!("Workload '{}' check failed: {}", w.name(), e);
                }
                (w, result)
            },
        );

        if !Self::cooperative_loop_until_done(sim, process_manager, env, &check_handles).await {
            for handle in &check_handles {
                handle.abort();
            }
        }
        Self::pump_observability(sim, env.obs);

        // Collect check results.
        let mut final_workloads = Vec::with_capacity(check_handles.len());
        let mut check_results = Vec::with_capacity(check_handles.len());
        for (index, handle) in check_handles.into_iter().enumerate() {
            match handle.await {
                Ok((workload, result)) => {
                    final_workloads.push(workload);
                    check_results.push(result);
                }
                Err(error) => {
                    Self::log_lost_workload_task("check", &check_ips[index], &error);
                    return Err(());
                }
            }
        }
        Ok((final_workloads, check_results))
    }

    /// Run the entire setup phase: spawn `setup()` futures, drive the
    /// cooperative loop, and collect results.
    async fn do_setup_phase(
        workloads: Vec<Box<dyn Workload<P>>>,
        contexts: Vec<SimContext<P>>,
        sim: &mut SimWorld,
        process_manager: &mut ProcessManager<'_, P>,
        env: &IterationEnv<'_, P>,
    ) -> Result<SetupOutput<P>, ()> {
        let (setup_handles, setup_ips) =
            Self::spawn_workload_tasks("setup", workloads, contexts, |mut w, ctx| async move {
                let result = w.setup(&ctx).await;
                (w, ctx, result)
            });
        let done =
            Self::cooperative_loop_until_done(sim, Some(process_manager), env, &setup_handles)
                .await;
        Self::pump_observability(sim, env.obs);
        if !done {
            for handle in &setup_handles {
                handle.abort();
            }
        }
        Self::collect_setup_results(setup_handles, &setup_ips).await
    }

    /// Spawn one task per workload running `task(workload, context)` inside
    /// the workload's span, named `workload-{phase}@{ip}`. Returns the join
    /// handles and the workload IPs, both in workload order.
    fn spawn_workload_tasks<T, Fut>(
        phase: &str,
        workloads: Vec<Box<dyn Workload<P>>>,
        contexts: Vec<SimContext<P>>,
        task: impl Fn(Box<dyn Workload<P>>, SimContext<P>) -> Fut,
    ) -> (Vec<crate::executor::JoinHandle<T>>, Vec<String>)
    where
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let mut handles = Vec::with_capacity(workloads.len());
        let mut ips = Vec::with_capacity(workloads.len());
        for (workload, ctx) in workloads.into_iter().zip(contexts) {
            let ip = ctx.my_ip().to_string();
            let handle = crate::executor::spawn(
                &format!("workload-{phase}@{ip}"),
                task(workload, ctx).instrument(tracing::info_span!("workload", ip = %ip)),
            );
            handles.push(handle);
            ips.push(ip);
        }
        (handles, ips)
    }

    /// Drive the unified cooperative run-phase loop until every workload
    /// task has completed (or a deadlock forces the loop to bail out).
    async fn drive_run_phase(
        sim: &mut SimWorld,
        process_manager: &mut ProcessManager<'_, P>,
        env: &IterationEnv<'_, P>,
        inputs: RunPhaseInputs<'_, P>,
    ) -> Result<(), Deadlock> {
        let RunPhaseInputs {
            chaos_shutdown,
            mut windows,
            chaos_duration,
            chaos_until_run_ends,
            workload_handles,
            workload_collected,
            workload_ips,
            injector_handles,
            injector_errors,
        } = inputs;

        let run_start = sim.current_time();
        // The end of the chaos window that runs, or of the quiet gap after it.
        let mut chaos_cutoff = chaos_duration.map(|window| run_start.saturating_add(window));
        // Virtual-time origin for the run-phase budget. Both this and the
        // running `sim.current_time()` are pure functions of the event
        // schedule, so the budget trip point is bit-for-bit deterministic
        // across replays (no wall clock, no RNG).
        let mut chaos_ended = false;
        let mut stall = PhaseStall::new(sim, env);
        let mut loop_count: u64 = 0;

        loop {
            // Collect first: a workload that returned in the last executor
            // pass ends the loop now, before the next step can move time to
            // a far event (a scheduled restart, a kill) after the run ended.
            let initial_handle_count = workload_handles.iter().filter(|h| h.is_some()).count();
            let any_finished = Self::collect_finished_workloads(
                workload_handles,
                workload_collected,
                workload_ips,
            )
            .await
            .map_err(|()| env.deadlock())?;

            // A workload done early shuts its siblings down, unless chaos
            // lasts until the last one returns.
            if any_finished && !stall.shutdown_triggered && !chaos_until_run_ends {
                trigger_shutdown(sim, env);
                stall.shutdown_triggered = true;
                // While a sibling still runs, let every task see the
                // cancelled token before the next step runs the `Shutdown`
                // event: that event closes every listener and fails every
                // pending accept, so a process that retries `accept` ahead
                // of its shutdown check (a `biased` select) would spin on
                // the error and never yield. Then collect again, since a
                // sibling may have returned now. With no workload left the
                // loop ends below and the processes are aborted unpolled.
                if workload_handles.iter().any(Option::is_some) {
                    crate::executor::until_stalled().await;
                    continue;
                }
            }

            Self::reap_finished_injectors(injector_handles, injector_errors).await;

            let active_workloads = workload_handles.iter().filter(|h| h.is_some()).count();
            if active_workloads == 0 {
                break;
            }

            loop_count += 1;
            if loop_count.is_multiple_of(100) {
                tracing::debug!(
                    "Cooperative loop iteration {}, {} handles active, {} pending events",
                    loop_count,
                    active_workloads,
                    sim.pending_event_count()
                );
            }

            let initial_event_count = sim.pending_event_count();

            if !chaos_ended && let (Some(cutoff), Some(window)) = (chaos_cutoff, chaos_duration) {
                chaos_ended = Self::step_windows(
                    sim,
                    process_manager,
                    env,
                    (chaos_shutdown, &mut windows),
                    (injector_handles, injector_errors),
                    (&mut chaos_cutoff, cutoff, window),
                    stall.shutdown_triggered,
                )
                .await;
            }

            Self::step_and_pump(sim, Some(&mut *process_manager), env);

            if stall.deadlocked(
                sim,
                env,
                active_workloads,
                initial_handle_count,
                initial_event_count,
            ) {
                return Err(env.deadlock());
            }

            crate::executor::until_stalled().await;
        }
        // Chaos ends before `check()` in every mode: with the run when it
        // lasts until the run ends, and also when every workload returned
        // before `chaos_duration` elapsed, or when no duration was set. So
        // `check()` runs with no fault injection, no partition, no
        // disruptive buggify site and no hint sink. `end_chaos` only stops
        // fault sources, so a run with no chaos loses nothing.
        if !chaos_ended {
            if chaos_duration.is_none() {
                Self::stop_fault_sources(sim, chaos_shutdown, process_manager);
            } else if windows.gap_injectors.is_some() {
                Self::end_in_gap(chaos_shutdown);
            } else {
                if chaos_until_run_ends {
                    assert_reachable!("phase: chaos ends with the run");
                } else {
                    assert_reachable!("phase: chaos ends early, every workload returned");
                }
                Self::end_chaos(sim, chaos_shutdown, process_manager);
            }
        }
        // Final pump: capture events emitted after the last step.
        Self::pump_observability(sim, env.obs);
        Ok(())
    }

    /// Start a quiet gap between two chaos windows: stop every source of new
    /// faults as [`end_chaos`](Self::end_chaos) does, but keep the world's
    /// fault configuration to start again with the next window
    /// ([`SimWorld::pause_chaos`]). Only this window's injectors stop.
    fn start_gap(
        sim: &mut SimWorld,
        window: &CancellationToken,
        process_manager: &ProcessManager<'_, P>,
    ) {
        tracing::debug!("Quiet gap between two chaos windows");
        window.cancel();
        sim.pause_chaos();
        Self::cut_pending_graces(sim, process_manager);
        moonpool_buggify::buggify_enter_recovery();
        moonpool_buggify::hint::clear_sink();
        crate::chaos::window::set_chaos_ended_at(Some(sim.current_time()));
        assert_reachable!("phase: a quiet gap between two chaos windows");
    }

    /// Move the chaos windows on at the cutoff of the window or gap that
    /// runs: open the next gap or window, or end the chaos phase. Returns
    /// whether the chaos phase ended.
    async fn step_windows(
        sim: &mut SimWorld,
        process_manager: &ProcessManager<'_, P>,
        env: &IterationEnv<'_, P>,
        (chaos_shutdown, windows): (&CancellationToken, &mut Windows),
        (injector_handles, injector_errors): (
            &mut InjectorHandleSlots,
            &mut Vec<SimulationResult<()>>,
        ),
        (chaos_cutoff, cutoff, window): (&mut Option<Duration>, Duration, Duration),
        winding_down: bool,
    ) -> bool {
        if sim.current_time() < cutoff {
            // In a quiet run the next event may be hours away.
            sim.stop_at_chaos_end(cutoff);
        } else if winding_down && windows.gap_injectors.is_some() {
            // The run winds down in a gap: no later window starts,
            // and the faults stopped already at the window's end.
            Self::end_in_gap(chaos_shutdown);
            return true;
        } else if windows.gap_injectors.is_some()
            && sim.current_time() < windows.latest_start
            && sim.shards_wait_for_first_records()
        {
            // The code declared a shard so late that its first records are
            // not on the disks yet. No fault took anything, so there is
            // nothing to judge before they are, or before the bound.
            assert_reachable!("phase: a chaos window waits for the first records of a shard");
            let next = sim.current_time().saturating_add(FIRST_RECORDS_POLL);
            let next = next.min(windows.latest_start);
            sim.stop_at_chaos_end(next);
            *chaos_cutoff = Some(next);
        } else if let Some(injectors) = windows.gap_injectors.take() {
            // An injector of an earlier window had the whole gap to
            // wind down; one still running would strike in the new
            // window beside its own fresh copy.
            Self::reap_finished_injectors(injector_handles, injector_errors).await;
            for handle in injector_handles.iter_mut().filter_map(Option::take) {
                handle.abort();
            }
            Self::start_window(
                sim,
                process_manager,
                env,
                (injectors, window),
                (chaos_shutdown, windows),
                injector_handles,
            );
            *chaos_cutoff = Some(sim.current_time().saturating_add(window));
        } else if let Some(next) = windows.later.pop_front().filter(|_| !winding_down) {
            Self::start_gap(sim, &windows.current, process_manager);
            windows.gap_injectors = Some(next.injectors);
            let gap_ends = sim.current_time().saturating_add(next.gap_before);
            windows.latest_start = gap_ends.saturating_add(next.gap_before);
            *chaos_cutoff = Some(gap_ends);
        } else {
            Self::end_chaos(sim, chaos_shutdown, process_manager);
            return true;
        }
        false
    }

    /// End the chaos phase inside a quiet gap, when the run winds down
    /// before the gap ends. The gap stopped every fault source already, and
    /// [`chaos_ended_at`](crate::chaos_ended_at) keeps the window's end.
    fn end_in_gap(chaos_shutdown: &CancellationToken) {
        tracing::debug!("The run winds down in a quiet gap: no later window");
        chaos_shutdown.cancel();
        assert_reachable!("phase: the run winds down in a quiet gap");
    }

    /// End a quiet gap and start the next chaos window. The fault engine
    /// first judges the gap: every shard must be back within its rule, as
    /// after the last quiet tail. Then every fault source starts again, with
    /// the window's fresh injectors.
    fn start_window(
        sim: &mut SimWorld,
        process_manager: &ProcessManager<'_, P>,
        env: &IterationEnv<'_, P>,
        (injectors, window): (Vec<Box<dyn FaultInjector>>, Duration),
        (chaos_shutdown, windows): (&CancellationToken, &mut Windows),
        injector_handles: &mut InjectorHandleSlots,
    ) {
        sim.check_shards_settled();
        tracing::debug!("A later chaos window starts");
        sim.resume_chaos();
        moonpool_buggify::buggify_exit_recovery();
        crate::chaos::window::set_chaos_ended_at(None);
        crate::chaos::window::set_chaos_window(crate::chaos::window::chaos_window() + 1);
        sim.start_buggified_delay_window(Some(window));
        windows.current = if windows.later.is_empty() {
            chaos_shutdown.clone()
        } else {
            chaos_shutdown.child_token()
        };
        injector_handles.extend(Self::start_fault_injectors(
            injectors,
            Some(window),
            sim,
            process_manager,
            env,
            &windows.current,
        ));
        assert_reachable!("phase: a later chaos window starts");
    }

    /// End the chaos phase. Stop the two sources of new faults together: the
    /// explicit injector loops (token) and the configuration-driven network,
    /// storage, and block-device families (recovery mode, which also heals
    /// the partitions the simulator is holding). Damage already done stays
    /// done — the quiet tail that follows is where the system under test has
    /// to recover from it, while its processes are still alive.
    fn end_chaos(
        sim: &mut SimWorld,
        chaos_shutdown: &CancellationToken,
        process_manager: &ProcessManager<'_, P>,
    ) {
        tracing::debug!("Chaos phase ended");
        Self::stop_fault_sources(sim, chaos_shutdown, process_manager);
        assert_reachable!("phase: chaos ended");
    }

    /// Stop every source of new faults; the work of
    /// [`end_chaos`](Self::end_chaos) without its coverage gate, for a run
    /// that set no chaos duration.
    fn stop_fault_sources(
        sim: &mut SimWorld,
        chaos_shutdown: &CancellationToken,
        process_manager: &ProcessManager<'_, P>,
    ) {
        chaos_shutdown.cancel();
        sim.enter_recovery_mode();
        Self::cut_pending_graces(sim, process_manager);
        // Disruptive buggify sites (`buggify_fault_with_prob!`) stop with the
        // rest of the chaos; ordinary sites keep firing.
        moonpool_buggify::buggify_enter_recovery();
        moonpool_buggify::hint::clear_sink();
        crate::chaos::window::set_chaos_ended_at(Some(sim.current_time()));
    }

    /// Force-kill now every process whose graceful reboot still waits out
    /// its grace period. Its restart then follows after the reboot's own
    /// recovery delay, as after a crash, so a graceful reboot decided just
    /// before the chaos end is not down for `grace + recovery` into the
    /// quiet tail. `FoundationDB` has no grace period at all: its
    /// `rebootProcess` reboots at once (`sim2.actor.cpp`, `doReboot`).
    /// The grace's own kill, when it arrives later, finds the grace ended
    /// and is dropped. This draws nothing.
    fn cut_pending_graces(sim: &SimWorld, process_manager: &ProcessManager<'_, P>) {
        for (ip, grace) in process_manager.pending_graces() {
            tracing::debug!(%ip, "chaos end: the grace period of a graceful reboot is cut short");
            sim.schedule_event(
                crate::sim::Event::ProcessForceKill {
                    ip,
                    recovery_delay_ms: Some(grace.recovery_delay_ms),
                    cause: ProcessKillKind::GracePeriodExpired,
                    generation: grace.generation,
                },
                Duration::ZERO,
            );
        }
    }

    /// Spawn the fault injectors for the chaos phase. When `chaos_duration`
    /// is `None`, the injectors are dropped unrun.
    fn start_fault_injectors(
        fault_injectors: Vec<Box<dyn FaultInjector>>,
        chaos_duration: Option<Duration>,
        sim: &SimWorld,
        process_manager: &ProcessManager<'_, P>,
        env: &IterationEnv<'_, P>,
        chaos_shutdown: &CancellationToken,
    ) -> InjectorHandleSlots {
        let mut injector_handles: InjectorHandleSlots = Vec::new();
        if chaos_duration.is_none() {
            return injector_handles;
        }
        let new_fault_ctx = || {
            FaultContext::new(
                SimWorld {
                    inner: std::sync::Arc::clone(&sim.inner),
                },
                process_manager.process_info(),
                crate::SimRandomProvider::new(),
                sim.time_provider(),
                env.state.clone(),
                chaos_shutdown.clone(),
            )
        };
        // Reboot hints from code under test are decided by the same attrition
        // regimes, for the chaos window only (cleared when it ends).
        let regimes: Vec<_> = fault_injectors
            .iter()
            .filter_map(|injector| injector.hint_regime())
            .map(crate::runner::fault_injector::AttritionInjector::new)
            .collect();
        moonpool_buggify::hint::set_sink(Box::new(crate::runner::hint::HintSink::new(
            new_fault_ctx(),
            regimes,
        )));
        for mut injector in fault_injectors {
            let fault_ctx = new_fault_ctx();
            let reporter = env.task_panics.reporter("fault-injector");
            let handle = crate::executor::spawn("fault-injector", async move {
                let outcome = AssertUnwindSafe(injector.inject(&fault_ctx))
                    .catch_unwind()
                    .await;
                match outcome {
                    // The run ends (see `FaultContext::sleep`): kept as is,
                    // so the reaper does not take it for a failure.
                    Ok(Err(crate::SimulationError::SimulationShutdown)) => {
                        Err(crate::SimulationError::SimulationShutdown)
                    }
                    Ok(result) => result.map_err(|error| {
                        crate::SimulationError::InvalidState(format!(
                            "fault injector '{}' failed: {error}",
                            injector.name()
                        ))
                    }),
                    Err(payload) => {
                        reporter.record("root", payload.as_ref());
                        Ok(())
                    }
                }
            });
            injector_handles.push(Some(handle));
        }
        injector_handles
    }

    /// Boot the configured processes under a [`ProcessManager`] for lifecycle
    /// management. Returns an empty manager when `process_config` is `None`.
    ///
    /// # Errors
    ///
    /// Returns `Err(())` if a process IP fails to parse during boot.
    fn boot_process_manager<'pm>(
        process_config: Option<ProcessConfig<'pm, P>>,
        sim: &SimWorld,
        env: &IterationEnv<'_, P>,
    ) -> Result<ProcessManager<'pm, P>, ()> {
        let Some(pc) = process_config else {
            return Ok(ProcessManager::empty(
                env.topology.membership.clone(),
                env.topology.all_entities.clone(),
                env.task_panics.clone(),
            ));
        };
        let mut process_manager = ProcessManager::new(
            pc,
            env.topology.membership.clone(),
            env.topology.all_entities.clone(),
            env.task_panics.clone(),
        );
        process_manager.boot_all(&env.process_env(&sim.downgrade()))?;
        Ok(process_manager)
    }

    /// Build per-workload [`SimContext`]s, once per iteration: setup, run and
    /// check share them.
    ///
    /// # Errors
    ///
    /// Returns `Err(())` if a workload IP fails to parse.
    fn build_workload_contexts(
        sim: &SimWorld,
        env: &IterationEnv<'_, P>,
    ) -> Result<Vec<SimContext<P>>, ()> {
        let mut contexts = Vec::with_capacity(env.workload_info.len());
        for (i, (_, ip)) in env.workload_info.iter().enumerate() {
            let WorkloadClientInfo {
                client_id,
                client_count,
            } = env.client_info[i];
            let ip_addr: std::net::IpAddr = ip.parse().map_err(|_| ())?;
            let topology = TopologyFactory::create_topology_with_processes(TopologyInputs {
                ip,
                workload_rank: Some((client_id, client_count)),
                all_entities: &env.topology.all_entities,
                my_tags: ProcessTags::default(),
                my_locality: None,
                membership: env.topology.membership.clone(),
                shutdown_signal: env.shutdown_signal.clone(),
            });
            let task = SimTaskProvider::default()
                .with_panic_reporter(env.task_panics.reporter(format!("workload@{ip}")));
            let provider_env = ProviderEnv::new(sim.downgrade(), ip_addr).with_task(task);
            let ctx = SimContext::new(
                (env.providers)(&provider_env),
                provider_env,
                topology,
                env.state.clone(),
                env.obs.clone(),
                env.metrics.clone(),
            )
            .with_deployment(env.workload_deployment(sim));
            contexts.push(ctx);
        }
        Ok(contexts)
    }

    /// Move every finished workload handle out of `workload_handles` into
    /// `workload_collected`. Returns `true` if at least one handle finished
    /// during this call.
    async fn collect_finished_workloads(
        workload_handles: &mut [Option<crate::executor::JoinHandle<WorkloadResult<P>>>],
        workload_collected: &mut [Option<WorkloadResult<P>>],
        workload_ips: &[String],
    ) -> Result<bool, ()> {
        let mut any_finished = false;
        for i in 0..workload_handles.len() {
            let finished = workload_handles[i]
                .as_ref()
                .is_some_and(crate::executor::JoinHandle::is_finished);
            if finished {
                let handle = workload_handles[i]
                    .take()
                    .expect("workload handle is finished");
                match handle.await {
                    Ok((workload, result)) => {
                        tracing::debug!("Workload '{}' completed", workload.name());
                        workload_collected[i] = Some((workload, result));
                    }
                    Err(error) => {
                        Self::log_lost_workload_task("run", &workload_ips[i], &error);
                        return Err(());
                    }
                }
                any_finished = true;
            }
        }
        Ok(any_finished)
    }

    /// Reap any fault-injector handles that have finished, dropping the
    /// injectors with them, and keep the `Err` of each one that failed in
    /// `errors`. The remaining live handles stay in place.
    async fn reap_finished_injectors(
        injector_handles: &mut InjectorHandleSlots,
        errors: &mut Vec<SimulationResult<()>>,
    ) {
        for handle_opt in injector_handles {
            let finished = handle_opt
                .as_ref()
                .is_some_and(crate::executor::JoinHandle::is_finished);
            if finished {
                let handle = handle_opt.take().expect("injector handle is finished");
                match handle.await {
                    Ok(Ok(())) => tracing::debug!("Fault injector completed"),
                    // A sleep the `Shutdown` event cut: the run ends.
                    Ok(Err(crate::SimulationError::SimulationShutdown)) => {
                        tracing::debug!("Fault injector stopped: the run ends");
                    }
                    Ok(Err(error)) => {
                        tracing::error!(%error, "fault injector failed");
                        errors.push(Err(error));
                    }
                    // The task's panic reporter recorded the panic.
                    Err(_) => tracing::error!("Fault injector task panicked"),
                }
            }
        }
    }

    /// Stop the fault injectors once the run phase is over: reap the ones
    /// that finished (their errors are returned) and abort the others.
    async fn stop_injectors(
        mut injector_handles: InjectorHandleSlots,
    ) -> Vec<SimulationResult<()>> {
        let mut errors = Vec::new();
        Self::reap_finished_injectors(&mut injector_handles, &mut errors).await;
        for handle in injector_handles.into_iter().flatten() {
            handle.abort();
        }
        errors
    }

    /// Build the final workload return list when every task returned its
    /// workload. A missing slot ends the campaign before compacting can shift
    /// a later workload into an earlier entry's identity.
    fn collect_workload_results(
        workload_collected: Vec<Option<WorkloadResult<P>>>,
        total_workloads: usize,
        workload_ips: &[String],
    ) -> Result<CompletedWorkloads<P>, ()> {
        let mut returned_workloads = Vec::with_capacity(total_workloads);
        let mut results = Vec::with_capacity(total_workloads);

        for (index, item) in workload_collected.into_iter().enumerate() {
            if let Some((workload, result)) = item {
                returned_workloads.push(workload);
                results.push(result);
            } else {
                Self::log_lost_workload_task(
                    "run",
                    &workload_ips[index],
                    &moonpool_core::JoinError::Cancelled,
                );
                return Err(());
            }
        }
        Ok((returned_workloads, results))
    }

    /// Drive the simulation cooperatively until every handle in `handles`
    /// reports finished. Returns `false` when the phase deadlocked first; the
    /// caller does the final observability pump and aborts the stragglers.
    ///
    /// With a `process_manager`, the process lifecycle events of every step
    /// are handled (setup); without one (check, after every process was
    /// aborted) they are not.
    async fn cooperative_loop_until_done<T: 'static>(
        sim: &mut SimWorld,
        mut process_manager: Option<&mut ProcessManager<'_, P>>,
        env: &IterationEnv<'_, P>,
        handles: &[crate::executor::JoinHandle<T>],
    ) -> bool {
        let active = || {
            handles
                .iter()
                .filter(|handle| !handle.is_finished())
                .count()
        };
        let mut stall = PhaseStall::new(sim, env);
        loop {
            let active_handles = active();
            if active_handles == 0 {
                return true;
            }
            let initial_event_count = sim.pending_event_count();
            Self::step_and_pump(sim, process_manager.as_deref_mut(), env);
            if stall.deadlocked(sim, env, active(), active_handles, initial_event_count) {
                return false;
            }
            crate::executor::until_stalled().await;
        }
    }

    /// Process one simulation event when any is pending: step, handle the
    /// process lifecycle event it produced (when processes are live), and
    /// pump observability.
    fn step_and_pump(
        sim: &mut SimWorld,
        process_manager: Option<&mut ProcessManager<'_, P>>,
        env: &IterationEnv<'_, P>,
    ) {
        if sim.pending_event_count() > 0 {
            sim.step();
            if let Some(process_manager) = process_manager {
                Self::handle_process_events(sim, process_manager, env);
            }
            Self::pump_observability(sim, env.obs);
        }
    }

    /// Collect results from spawned `setup()` tasks.
    async fn collect_setup_results(
        setup_handles: Vec<crate::executor::JoinHandle<SetupTaskOutput<P>>>,
        setup_ips: &[String],
    ) -> Result<SetupOutput<P>, ()> {
        let mut workloads = Vec::with_capacity(setup_handles.len());
        let mut contexts = Vec::with_capacity(setup_handles.len());
        let mut setup_failed = false;
        let mut setup_results: Vec<SimulationResult<()>> = Vec::new();
        for (index, handle) in setup_handles.into_iter().enumerate() {
            match handle.await {
                Ok((workload, context, result)) => {
                    if let Err(ref error) = result {
                        tracing::error!("Workload '{}' setup failed: {error}", workload.name());
                        setup_failed = true;
                    }
                    setup_results.push(result);
                    workloads.push(workload);
                    contexts.push(context);
                }
                Err(error) => {
                    Self::log_lost_workload_task("setup", &setup_ips[index], &error);
                    return Err(());
                }
            }
        }
        Ok((workloads, contexts, setup_results, setup_failed))
    }

    /// Record why a workload task cannot return the instance it owns.
    fn log_lost_workload_task(phase: &'static str, ip: &str, error: &moonpool_core::JoinError) {
        let span = tracing::info_span!("workload", ip = %ip);
        span.in_scope(|| {
            tracing::error!(
                phase,
                cause = %error,
                "workload_task_lost"
            );
        });
    }

    /// Current simulation time in milliseconds, saturating at `u64::MAX`.
    fn sim_now_ms(sim: &SimWorld) -> u64 {
        u64::try_from(sim.current_time().as_millis()).unwrap_or(u64::MAX)
    }

    /// Pump the observability pipeline after a simulation step.
    ///
    /// Pushes the sim clock into the layer (stamping subsequently captured
    /// trace events), drains engine-recorded faults into the timeline, and
    /// runs registered invariants over everything captured so far.
    fn pump_observability(sim: &SimWorld, obs: &SimulationLayerHandle) {
        obs.set_sim_time_ms(Self::sim_now_ms(sim));
        crate::chaos::assertions::set_violation_clock_ms(Self::sim_now_ms(sim));
        for record in sim.take_faults() {
            obs.record_sim_fault_as(record.time_ms, &record.event, record.scripted);
        }
        // A violation in a task poll happened before this drain: the faults
        // of that same poll are now in the timeline.
        crate::chaos::assertions::close_violation_window(crate::observability::TraceQuery::total(
            obs,
        ));
        crate::chaos::assertions::set_in_checks(true);
        sim.check_shard_rule();
        obs.run_invariants();
        crate::chaos::assertions::set_in_checks(false);
    }

    /// Drain remaining simulation events synchronously after all workloads
    /// have completed.
    ///
    /// This is **not** a recovery window. `abort_all()` has already killed
    /// every process by the time settle runs, so no protocol work can happen
    /// here — it only surfaces cleanup bugs in what the run left behind. The
    /// window in which the system under test can actually recover from chaos
    /// is the quiet tail between the `chaos_duration` cutoff and workload
    /// completion, while the processes are still alive.
    ///
    /// The pending process lifecycle events (a scheduled restart, a
    /// grace-period kill) are cancelled first: no process is left for them
    /// to act on. The drain stops when only infrastructure events remain
    /// (partition heals with no bytes held), because stepping them only
    /// moves time. The limit counts events, not simulated time, so a single
    /// far event does not fail a healthy seed.
    ///
    /// Returns `Some(SettleTimeout)` if the queue does not converge within
    /// [`SETTLE_EVENT_LIMIT`] events, otherwise `None` on a clean drain.
    fn settle_phase(sim: &mut SimWorld) -> Option<crate::SimulationError> {
        // Synchronous drain: process all remaining events without yielding.
        // No yield means no tasks can schedule new events, so the queue
        // converges to empty.
        let settle_start = sim.current_time();
        let cancelled = sim.cancel_process_lifecycle_events();
        if cancelled > 0 {
            tracing::debug!(
                cancelled,
                "settle: dropped pending process lifecycle events"
            );
        }

        let mut steps: u64 = 0;
        while sim.has_pending_events() && !sim.only_infrastructure_events_remain() {
            if steps >= SETTLE_EVENT_LIMIT {
                let elapsed = sim.current_time().saturating_sub(settle_start);
                tracing::error!(
                    "Settle timeout: {} events still pending after {} settle steps ({:?})",
                    sim.pending_event_count(),
                    steps,
                    elapsed
                );
                return Some(crate::SimulationError::SettleTimeout {
                    pending_events: sim.pending_event_count(),
                    elapsed,
                });
            }
            sim.step();
            steps += 1;
        }
        None
    }

    /// Log the shape of the iteration about to run.
    fn log_orchestration_start(
        workloads: &[Box<dyn Workload<P>>],
        fault_injectors: &[Box<dyn FaultInjector>],
        process_config: Option<&ProcessConfig<'_, P>>,
    ) {
        tracing::debug!(
            "Orchestrating {} workload(s), {} fault injector(s), {} process(es)",
            workloads.len(),
            fault_injectors.len(),
            process_config.map_or(0, |pc| pc.ips.len()),
        );
    }

    /// Build this iteration's application-metrics handle: one source per node,
    /// rebuilt per iteration so counters start at zero for every seed, and
    /// armed against the simulated clock. Empty when no factory was
    /// registered, which is the no-metrics-configured case.
    fn build_metrics(
        factory: Option<&SourceFactory>,
        all_entities: &[(String, String)],
        obs: &SimulationLayerHandle,
    ) -> MetricsHandle {
        factory.map_or_else(MetricsHandle::new, |factory| {
            MetricsHandle::from_factory(
                factory,
                all_entities.iter().map(|(_, ip)| ip.as_str()),
                obs,
            )
        })
    }

    /// Snapshot engine metrics and scrape every node's application metrics
    /// into one [`SimulationMetrics`].
    ///
    /// The scrape happens once per iteration rather than per step: reading a
    /// registry is an observation, and doing it on every step would cost more
    /// than it reveals while producing a timeline nothing consumes.
    fn extract_metrics(
        sim: &SimWorld,
        metrics: &MetricsHandle,
        membership: &Membership,
    ) -> SimulationMetrics {
        let mut out = sim.extract_metrics();
        out.deployment = membership.changes();
        out.app_metrics = metrics.collect_all();
        out.app_series = metrics.collect_series();
        out.dropped_metric_points = metrics.dropped_points();
        out.shards = sim.shard_reports();
        out
    }

    /// Handle process lifecycle events from the last simulation step.
    fn handle_process_events(
        sim: &mut SimWorld,
        process_manager: &mut ProcessManager<'_, P>,
        env: &IterationEnv<'_, P>,
    ) {
        let obs = env.obs;
        match sim.last_processed_event() {
            Some(crate::sim::Event::ProcessGracefulShutdown {
                ip,
                grace_period_ms,
                recovery_delay_ms,
                generation,
            }) => {
                if Self::is_stale(sim, ip, generation) {
                    return;
                }
                assert_reachable!("event: ProcessGracefulShutdown");
                let event = SimFaultEvent::ProcessGracefulShutdown {
                    ip: ip.to_string(),
                    grace_period_ms,
                };
                obs.record_sim_fault(Self::sim_now_ms(sim), &event);
                process_manager.signal_graceful_shutdown(ip);
                process_manager.begin_grace(
                    ip,
                    PendingGrace {
                        generation,
                        recovery_delay_ms,
                    },
                );
                // A graceful reboot decided at the instant the chaos ended
                // signals one tick later, after the chaos end cut the
                // graces that were pending (`cut_pending_graces`): its
                // grace is cut short here, the same way.
                let grace = if crate::chaos::window::in_chaos() {
                    Duration::from_millis(grace_period_ms)
                } else {
                    assert_reachable!("chaos end: a grace that starts after it is cut short");
                    Duration::ZERO
                };
                sim.schedule_event(
                    crate::sim::Event::ProcessForceKill {
                        ip,
                        recovery_delay_ms: Some(recovery_delay_ms),
                        cause: ProcessKillKind::GracePeriodExpired,
                        generation,
                    },
                    grace,
                );
            }
            Some(crate::sim::Event::ProcessForceKill {
                ip,
                recovery_delay_ms,
                cause,
                generation,
            }) => {
                if Self::is_stale(sim, ip, generation) {
                    return;
                }
                // Any kill ends a pending grace of this boot. The grace's
                // own kill is dropped when another kill ended it or is
                // decided: the chaos end cut the grace short, or a crash
                // came first.
                if cause == ProcessKillKind::GracePeriodExpired && !process_manager.is_draining(ip)
                {
                    tracing::debug!(%ip, generation, "dropped the kill of a grace already ended");
                    return;
                }
                assert_reachable!("event: ProcessForceKill");
                let cause = Self::landing_cause(env.state, ip, cause);
                let event = SimFaultEvent::ProcessForceKill {
                    ip: ip.to_string(),
                    cause,
                };
                obs.record_sim_fault(Self::sim_now_ms(sim), &event);
                // Abort the task *first*: aborting connections and crashing
                // storage wake the process, and a dead process must not run
                // application work during its recovery delay.
                process_manager.abort_process(ip);
                // Its parked runnables die with it, and its CPU slot starts
                // over: a free core and zero counters for the next boot.
                sim.reset_cpu_owner(ip);
                sim.kill_connections_for_ip(ip, Self::death_notice(cause));
                Self::apply_kill_to_storage(sim, env.state, ip, cause);
                // A held-down crash (None) schedules no restart: the process
                // stays dead until a fault injector explicitly restarts it.
                if let Some(recovery_delay_ms) = recovery_delay_ms {
                    sim.schedule_event(
                        crate::sim::Event::ProcessRestart { ip, generation },
                        Duration::from_millis(recovery_delay_ms),
                    );
                }
            }
            Some(crate::sim::Event::ProcessSpawn { ip }) => {
                Self::handle_spawn(sim, process_manager, env, ip);
            }
            Some(crate::sim::Event::ProcessRetire { ip }) => {
                assert_reachable!("event: ProcessRetire");
                obs.record_sim_fault(
                    Self::sim_now_ms(sim),
                    &SimFaultEvent::ProcessRetire { ip: ip.to_string() },
                );
                // Kill first, as a force kill does: a dead process must not
                // run again. No crash physics and no wipe: its disk keeps
                // what it held, for a checker to read.
                process_manager.retire(ip);
                // Down with no time to come back: it leaves its group's
                // shard, and its copies of the code's shards are lost. The
                // workload decided it, so the engine records it unjudged.
                if let Some(book) = crate::runner::shard::ShardBook::of(env.state) {
                    book.retired(ip);
                }
                sim.reset_cpu_owner(ip);
                sim.kill_connections_for_ip(ip, crate::network::sim::DeathNotice::Reset);
                sim.set_slowness(ip, crate::Slowness::HEALTHY);
            }
            Some(crate::sim::Event::ProcessRestart { ip, generation }) => {
                Self::handle_restart(sim, process_manager, env, ip, generation);
            }
            _ => {}
        }
    }

    /// Handle a `ProcessRestart` of `generation`: boot the process at `ip`
    /// again, or, when it still runs, kill it now and boot it one tick later.
    fn handle_restart(
        sim: &mut SimWorld,
        process_manager: &mut ProcessManager<'_, P>,
        env: &IterationEnv<'_, P>,
        ip: std::net::IpAddr,
        generation: u64,
    ) {
        let obs = env.obs;
        if Self::is_stale(sim, ip, generation) {
            return;
        }
        assert_reachable!("event: ProcessRestart");
        if process_manager.is_retired(ip) {
            // A process retired while down stays down: its pending restart
            // boots nothing, and the timeline shows no restart.
            assert_reachable!("deployment: a restart of a retired process is dropped");
            return;
        }
        if process_manager.is_running(ip) {
            // Restarting a running process is a kill, then a boot.
            // Killing cancels the root task, but the executor drops
            // a cancelled future only when it next runs it; booting
            // the replacement in the same step could poll it first,
            // beside the old boot's live state (a listener, a
            // registry, open connections). Kill now, like a force
            // kill, and boot one tick later, after the executor
            // has drained the old boot: two boots of one process
            // never overlap.
            // Recorded as a force kill so the aborted connections
            // have a cause in the fault timeline.
            obs.record_sim_fault(
                Self::sim_now_ms(sim),
                &SimFaultEvent::ProcessForceKill {
                    ip: ip.to_string(),
                    cause: ProcessKillKind::RestartInPlace,
                },
            );
            process_manager.abort_process(ip);
            sim.reset_cpu_owner(ip);
            sim.kill_connections_for_ip(ip, crate::network::sim::DeathNotice::Reset);
            Self::apply_kill_to_storage(sim, env.state, ip, ProcessKillKind::RestartInPlace);
            sim.schedule_event(
                crate::sim::Event::ProcessRestart { ip, generation },
                Duration::from_nanos(1),
            );
            assert_reachable!("process_manager: running process stopped before its restart");
            return;
        }
        let event = SimFaultEvent::ProcessRestart { ip: ip.to_string() };
        obs.record_sim_fault(Self::sim_now_ms(sim), &event);
        let weak_sim = sim.downgrade();
        // The restarted process keeps its node's metrics source: the
        // IP is unchanged, so counters survive the reboot exactly as a
        // real node's do across a process restart on the same host.
        sim.boot_starts(ip);
        process_manager.restart(ip, &env.process_env(&weak_sim));
        if let Some(book) = crate::runner::shard::ShardBook::of(env.state) {
            book.restarted(ip);
        }
    }

    /// Whether a lifecycle event decided in `generation` is stale: the
    /// process at `ip` booted again, or was held down, after the decision.
    /// A stale event is dropped, so a grace-period kill or a recovery
    /// restart of an old boot never hits a newer boot.
    fn is_stale(sim: &SimWorld, ip: std::net::IpAddr, generation: u64) -> bool {
        let current = sim.process_generation(ip);
        if generation == current {
            return false;
        }
        tracing::debug!(%ip, generation, current, "dropped a stale process lifecycle event");
        true
    }

    /// What the peers of a process killed by `cause` learn: a host that
    /// lost power sends nothing, a host that lives on resets each
    /// connection of the dead process.
    fn death_notice(cause: ProcessKillKind) -> crate::network::sim::DeathNotice {
        match cause {
            ProcessKillKind::Crash | ProcessKillKind::CrashAndWipe => {
                crate::network::sim::DeathNotice::Silent
            }
            ProcessKillKind::GracePeriodExpired
            | ProcessKillKind::RestartInPlace
            | ProcessKillKind::KillKeepCache => crate::network::sim::DeathNotice::Reset,
        }
    }

    /// The kill that lands for one decided with `cause`: a wipe that a
    /// declaration cancelled after the engine admitted it (it would land on
    /// a copy the code now needs) lands as a crash, or as a kill that keeps
    /// the page cache when a crash would tear a copy. Either keeps the disk.
    fn landing_cause(
        state: &StateHandle,
        ip: std::net::IpAddr,
        cause: ProcessKillKind,
    ) -> ProcessKillKind {
        if cause != ProcessKillKind::CrashAndWipe {
            return cause;
        }
        match crate::runner::shard::ShardBook::of(state).and_then(|book| book.cancelled_wipe(ip)) {
            Some(landing) => {
                tracing::debug!(%ip, ?landing, "a declaration cancelled the wipe");
                landing
            }
            None => cause,
        }
    }

    /// What a force kill of `cause` does to `ip`'s disk, and what the fault
    /// engine records of it: a crash or a wipe lands, and every other kill
    /// is a pause that loses nothing.
    fn apply_kill_to_storage(
        sim: &SimWorld,
        state: &StateHandle,
        ip: std::net::IpAddr,
        cause: ProcessKillKind,
    ) {
        let book = crate::runner::shard::ShardBook::of(state);
        match cause {
            // The disk stays as the boot left it, but the boot's I/O in
            // flight ends with it: it never lands in the next boot.
            ProcessKillKind::GracePeriodExpired | ProcessKillKind::RestartInPlace => {
                sim.simulate_exit_for_process(ip);
                if let Some(book) = book {
                    book.paused(ip);
                }
            }
            ProcessKillKind::KillKeepCache => {
                sim.simulate_kill_keep_cache_for_process(ip);
                if let Some(book) = book {
                    book.paused(ip);
                }
            }
            ProcessKillKind::Crash => {
                sim.simulate_crash_for_process(ip, true);
                sim.crash_landed_in_shards(ip);
            }
            ProcessKillKind::CrashAndWipe => {
                sim.simulate_crash_for_process(ip, true);
                sim.wipe_storage_for_process(ip);
                sim.crash_landed_in_shards(ip);
            }
        }
    }

    /// Boot a process a workload spawned: it joins the live membership, its
    /// node gets a metrics source and its locality reaches the network, then
    /// it boots from its group's factory.
    fn handle_spawn(
        sim: &mut SimWorld,
        process_manager: &mut ProcessManager<'_, P>,
        env: &IterationEnv<'_, P>,
        ip: std::net::IpAddr,
    ) {
        let membership = &env.topology.membership;
        let Some(group) = membership.activate(ip) else {
            tracing::warn!(%ip, "ProcessSpawn for an IP no spawn reserved");
            return;
        };
        assert_reachable!("event: ProcessSpawn");
        let ip_string = ip.to_string();
        if let Some(book) = crate::runner::shard::ShardBook::of(env.state) {
            book.spawned(&group, ip);
            sim.set_storage_immune(book.immune());
        }
        if let Some(factory) = env.metrics_factory {
            env.metrics.register_node(factory, &ip_string, env.obs);
        }
        if membership.locality_for(ip).is_some() {
            sim.set_localities(membership.machine_registry().locality_map());
        }
        env.obs.record_sim_fault(
            Self::sim_now_ms(sim),
            &SimFaultEvent::ProcessSpawn {
                ip: ip_string,
                group,
            },
        );
        let weak_sim = sim.downgrade();
        process_manager.add(ip, &env.process_env(&weak_sim));
    }
}

/// Trigger shutdown and let each simulation engine drain its own waiters.
fn trigger_shutdown<P: ProviderBundle>(sim: &mut SimWorld, env: &IterationEnv<'_, P>) {
    tracing::debug!("Triggering shutdown signal");
    env.shutdown_signal.cancel();

    sim.schedule_event(crate::sim::Event::Shutdown, Duration::from_nanos(1));
}

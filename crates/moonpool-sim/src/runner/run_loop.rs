//! The run loop behind [`SimulationBuilder::run`]: iteration orchestration,
//! convergence and plateau checks, exploration totals and the final report.

use super::builder::{
    ProcessEntry, SimulationBuilder, WorkloadClientInfo, WorkloadEntry, process_ip,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::wall_clock::Instant;
use tracing::instrument;

use crate::SimulationError;
use crate::observability::{InstallGuard, SimulationLayer, SimulationLayerHandle};
use crate::providers::TaskPanicTracker;
use crate::runner::context::{ProviderBundle, ProviderFactory};
use crate::runner::fault_injector::{FaultInjector, LaterWindow};
use crate::runner::groups::GroupRegistry;
use crate::runner::locality::MachineRegistry;
use crate::runner::process::Attrition;
use crate::runner::workload::Workload;

use super::app_metrics::SourceFactory;
use super::config::{ChaosMode, IterationControl};
use super::iteration::{Iteration, SeedSequence};
use super::metrics::{GenerateReportInputs, SeedRun, generate_report, seeds_of};
use super::orchestrator::{Deadlock, OrchestrateInputs, OrchestrateOutput, WorkloadOrchestrator};

/// Inputs to `run_orchestrator_blocking`.
pub(super) struct RunOrchestratorInputs<'a, P: ProviderBundle> {
    seed: u64,
    metrics_factory: Option<SourceFactory>,
    iteration_count: usize,
    workloads: Vec<Box<dyn Workload<P>>>,
    workload_info: Vec<(String, String)>,
    client_info: Vec<WorkloadClientInfo>,
    process_config: Option<super::process_manager::ProcessConfig<'a, P>>,
    sim: crate::sim::SimWorld,
    fault_injectors: Vec<Box<dyn FaultInjector>>,
    later_windows: Vec<LaterWindow>,
    chaos_duration: Option<Duration>,
    chaos_until_run_ends: bool,
    obs_handle: SimulationLayerHandle,
    run_time_budget: Duration,
    max_spawns: usize,
    seed_values: Vec<(String, u64)>,
    providers: Arc<ProviderFactory<P>>,
}

impl<P: ProviderBundle> RunOrchestratorInputs<'_, P> {
    /// The iteration's world.
    pub(super) fn sim(&self) -> &crate::sim::SimWorld {
        &self.sim
    }
}

/// Outcome of an orchestration attempt.
pub(super) type OrchestrationOutcome<P> = Result<OrchestrateOutput<P>, Deadlock>;

/// Whether an iteration let the run loop continue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IterationOutcome {
    /// The seed ran to completion (successfully or not).
    Completed,
    /// The seed deadlocked and lost an instance workload: the campaign stops
    /// and reports what it gathered. A deadlocked seed whose workloads all
    /// come from factories is [`Self::Completed`] (a failed seed).
    Deadlocked,
}

/// Per-run outcomes passed into the final-report builder.
struct FinalReportInputs {
    reach: SeedReach,
    run_id: u64,
    jobs: usize,
    elapsed: Duration,
    converged: bool,
    /// The run stopped on a deadlocked seed rather than its iteration cap.
    deadlocked: bool,
    /// The wall-clock budget stopped the run.
    budget_spent: bool,
    /// The seeds that grew coverage, in run order.
    corpus_seeds: Vec<u64>,
    /// Saturation outcome captured during the last scan (`UntilCoverageStable`).
    saturation: Option<super::report::SaturationReport>,
    /// The exploration summary, when exploration was configured.
    exploration: Option<super::report::ExplorationReport>,
}

/// Exploration totals accumulated across seeds for the final report.
#[cfg(feature = "exploration")]
#[derive(Default)]
struct ExplorationTotals {
    timelines: u64,
    expansions: u64,
    edge_expansions: u64,
    discoveries: u64,
    bugs: u64,
    max_active_workers: usize,
    bug_recipes: Vec<super::report::BugRecipe>,
    per_seed_timelines: Vec<u64>,
    tree: Vec<super::report::ExploredTimeline>,
}

#[cfg(feature = "exploration")]
impl ExplorationTotals {
    /// Read the controller's per-seed exploration stats and accumulate them
    /// into the run totals. Captures the bug recipes produced this seed.
    fn accumulate(&mut self, explorer: Option<&moonpool_explorer::Explorer>, seed: u64) {
        let Some(explorer) = explorer else {
            self.per_seed_timelines.push(0);
            return;
        };
        let seed_stats = explorer.seed_stats();
        self.per_seed_timelines.push(seed_stats.total_timelines);
        self.timelines += seed_stats.total_timelines;
        self.expansions += seed_stats.expansions;
        self.edge_expansions += seed_stats.edge_expansions;
        self.discoveries += seed_stats.discoveries;
        self.bugs += seed_stats.bug_found;
        self.max_active_workers = self.max_active_workers.max(seed_stats.max_active_workers);
        for recipe in explorer.bug_recipes() {
            self.bug_recipes.push(super::report::BugRecipe {
                seed,
                recipe: recipe.clone(),
            });
        }
        if !explorer.timelines().is_empty() {
            // A sometimes discovery's state is its assertion's message hash.
            let slots = moonpool_assertions::assertion_read_all();
            let names: std::collections::BTreeMap<u64, String> = slots
                .iter()
                .map(|slot| slot.msg_hash)
                .zip(crate::chaos::assertions::slot_names(&slots))
                .collect();
            for timeline in explorer.timelines() {
                self.tree.push(super::report::ExploredTimeline {
                    seed,
                    recipe: timeline.recipe.clone(),
                    failed: timeline.failed,
                    discoveries: timeline
                        .discoveries
                        .iter()
                        .map(|d| super::report::ExploredDiscovery {
                            call_count: d.call_count,
                            kind: discovery_kind_name(d.kind).to_string(),
                            assertion: names.get(&d.state_id).cloned(),
                        })
                        .collect(),
                });
            }
        }
    }

    /// Build the final `ExplorationReport` from the running totals.
    ///
    /// `sancov_edges` is `(covered, total)`, read before the explorer (which
    /// owns the sancov shared memory) is dropped.
    fn into_report(
        self,
        sancov_edges: (usize, usize),
        converged: bool,
    ) -> super::report::ExplorationReport {
        super::report::ExplorationReport {
            total_timelines: self.timelines,
            expansions: self.expansions,
            edge_expansions: self.edge_expansions,
            discoveries: self.discoveries,
            bugs_found: self.bugs,
            bug_recipes: self.bug_recipes,
            max_active_workers: self.max_active_workers,
            sancov_edges_covered: sancov_edges.0,
            sancov_edges_total: sancov_edges.1,
            converged,
            per_seed_timelines: self.per_seed_timelines,
            timelines: self.tree,
        }
    }
}

/// The `snake_case` name of a discovery kind, for
/// [`ExploredDiscovery::kind`](super::report::ExploredDiscovery::kind).
#[cfg(feature = "exploration")]
fn discovery_kind_name(kind: moonpool_assertions::DiscoveryKind) -> &'static str {
    use moonpool_assertions::DiscoveryKind;
    match kind {
        DiscoveryKind::SometimesPass => "sometimes_pass",
        DiscoveryKind::WatermarkImprovement => "watermark_improvement",
        DiscoveryKind::FrontierAdvance => "frontier_advance",
        DiscoveryKind::BucketFirst => "bucket_first",
        DiscoveryKind::BucketQuality => "bucket_quality",
        DiscoveryKind::BooleanCombination => "boolean_combination",
    }
}

/// Aggregated state passed into the convergence / plateau check helper.
struct ConvergenceState<'a> {
    iteration_control: &'a IterationControl,
    iteration_count: usize,
    reached_sometimes: &'a std::collections::BTreeSet<u64>,
    all_sometimes_count: usize,
    /// Whether fork-based exploration is active (selects sancov history vs
    /// the live BSS counter reader for the code-coverage signal).
    exploration_active: bool,
    prev_signal: &'a mut usize,
    plateau_count: &'a mut usize,
    /// Captures the saturation outcome (signal source + coverage numbers).
    saturation: &'a mut Option<super::report::SaturationReport>,
    already_converged: bool,
}

/// What the threads of one campaign share.
struct Campaign {
    sequence: SeedSequence,
    start: Instant,
    /// Wall-clock length of the campaign
    /// ([`SimulationBuilder::wall_clock_budget`]).
    budget: Option<Duration>,
    budget_spent: AtomicBool,
}

impl Campaign {
    /// Stop the campaign once its wall-clock budget is spent.
    fn check_budget(&self) {
        if self
            .budget
            .is_some_and(|budget| self.start.elapsed() >= budget)
        {
            // Every thread stops the sequence itself: the first one to see
            // the budget spent may not have stopped it yet.
            self.sequence.stop();
            if !self.budget_spent.swap(true, Ordering::Relaxed) {
                tracing::warn!("the wall-clock budget is spent: the run stops");
            }
        }
    }
}

/// Stops the campaign when its thread unwinds, so that the other threads
/// finish their seed and the panic comes out.
struct StopOnPanic<'a>(&'a Campaign);

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.sequence.stop();
        }
    }
}

/// Names the seed of a run that panics, before the panic leaves the run: a
/// panic in the simulator itself stops the campaign before its report, and
/// without this line nothing says which seed to replay.
struct SeedOnPanic(u64);

impl Drop for SeedOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "seed {} panicked: replay it with --seed {} (or .set_debug_seeds(vec![{}]))",
                self.0, self.0, self.0
            );
        }
    }
}

/// Resets every piece of per-run thread-local state on every exit path of a
/// run (normal, early return, panic): the select! offset override (or later
/// selects on this thread keep drawing from a stale sim stream instead of the
/// entropy fallback), the determinism canary (or the next run on this thread
/// records into this run's fingerprints), buggify with its sinks and knob
/// values (or code outside a run keeps firing faults), and the record of the
/// sites that a seed reached (or code outside a run keeps adding to it).
struct PerRunStateReset;

impl Drop for PerRunStateReset {
    fn drop(&mut self) {
        crate::sim::uninstall_select_offset();
        crate::sim::stop_determinism_canary();
        crate::chaos::buggify_reset();
        let _ = moonpool_assertions::reach::finish_run();
    }
}

/// Drops this thread's assertion region on every exit path, including a
/// panic: otherwise the next run on this thread would inherit this run's
/// counts and discovery latches. The thread that made the region frees it.
/// Idempotent, so the explicit cleanup in `build_final_report` is unaffected.
struct AssertionRegionCleanup;

impl Drop for AssertionRegionCleanup {
    fn drop(&mut self) {
        crate::chaos::exploration_glue::cleanup_assertion_region();
    }
}

/// The stack of a thread that runs seeds: the size of the main thread's
/// stack on Linux, so a seed has the same room on every thread.
const THREAD_STACK: usize = 8 << 20;

impl RunState {
    /// Initialise the accumulators of one thread of `campaign`.
    fn new(campaign: &Campaign) -> Self {
        Self {
            runs: Vec::new(),
            reach: SeedReach::default(),
            progress_milestone: std::cmp::max(campaign.sequence.limit() / 10, 1),
            pending_return_map: Vec::new(),
            #[cfg(feature = "exploration")]
            explorer: None,
            #[cfg(feature = "exploration")]
            exploration_totals: ExplorationTotals::default(),
            reached_sometimes: std::collections::BTreeSet::new(),
            prev_signal: 0,
            converged: false,
            plateau_count: 0,
            saturation: None,
            corpus_progress: (0, 0),
            corpus_seeds: Vec::new(),
        }
    }
}

impl RunState {
    /// Fail the iteration this thread runs, for `reason` ([`SeedRun::fail`]).
    fn fail_current_run(&mut self, reason: &str) {
        if let Some(run) = self.runs.last_mut() {
            run.fail(reason);
        }
    }

    /// Count what the seed reached, at the end of its own runs.
    fn count_reach(&mut self) {
        self.reach
            .add_seed(moonpool_assertions::reach::finish_run());
    }
}

/// Accumulated mutable state of one thread, threaded through
/// [`SimulationBuilder::run`].
struct RunState {
    /// The iterations this thread ran, in order.
    runs: Vec<SeedRun>,
    /// How many of these iterations reached each assertion site.
    reach: SeedReach,
    /// Iteration interval at which progress is logged.
    progress_milestone: usize,
    /// Map for routing iteration-resolved workloads back to their entry slots,
    /// stashed between [`SimulationBuilder::run_orchestrator_for_iteration`]
    /// and [`SimulationBuilder::handle_orchestration_result`].
    pending_return_map: Vec<Option<usize>>,
    // Exploration state (only populated/read with the `exploration` feature).
    /// The frontier controller; lives across iterations so cumulative novelty
    /// (discovery latches, sancov history) spans the whole run.
    #[cfg(feature = "exploration")]
    explorer: Option<moonpool_explorer::Explorer>,
    #[cfg(feature = "exploration")]
    exploration_totals: ExplorationTotals,
    // Saturation tracking (`UntilCoverageStable`).
    reached_sometimes: std::collections::BTreeSet<u64>,
    /// Previous progress-signal value (code edges, or reached-assertion count
    /// in the no-sancov fallback). Both signals are monotonic non-decreasing.
    prev_signal: usize,
    converged: bool,
    plateau_count: usize,
    /// Saturation outcome captured during the last scan, surfaced in the report.
    saturation: Option<super::report::SaturationReport>,
    /// Coverage after the last seed: `(code edges, reached assertions)`.
    corpus_progress: (usize, usize),
    /// The seeds that grew coverage, in run order.
    corpus_seeds: Vec<u64>,
}

/// Resolved workload entries for a single iteration.
struct ResolvedEntries<P: ProviderBundle> {
    workloads: Vec<Box<dyn Workload<P>>>,
    /// `return_map[i] = Some(entry_idx)` means `workloads[i]` should be
    /// returned to `entries[entry_idx]` after the iteration.
    return_map: Vec<Option<usize>>,
    /// Client identity info parallel to `workloads`.
    client_info: Vec<WorkloadClientInfo>,
}

use super::report::SimulationReport;
use super::seed_reach::SeedReach;

impl<P: ProviderBundle> SimulationBuilder<P> {
    /// Resolve all entries into a flat workload list for one iteration.
    fn resolve_entries(&mut self) -> ResolvedEntries<P> {
        let mut workloads = Vec::new();
        let mut return_map = Vec::new();
        let mut client_info = Vec::new();

        for (entry_idx, entry) in self.entries.iter_mut().enumerate() {
            match entry {
                WorkloadEntry::Instance(opt) => {
                    if let Some(w) = opt.take() {
                        return_map.push(Some(entry_idx));
                        client_info.push(WorkloadClientInfo {
                            client_id: 0,
                            client_count: 1,
                        });
                        workloads.push(w);
                    }
                }
                WorkloadEntry::Factory { count, factory } => {
                    let n = count.resolve();
                    for i in 0..n {
                        return_map.push(None);
                        client_info.push(WorkloadClientInfo {
                            client_id: i,
                            client_count: n,
                        });
                        workloads.push(factory(i));
                    }
                }
            }
        }

        ResolvedEntries {
            workloads,
            return_map,
            client_info,
        }
    }

    /// Return instance-based workloads to their entry slots after an
    /// iteration, following the `return_map` stashed in `state` when the
    /// entries were resolved.
    fn return_entries(&mut self, state: &mut RunState, workloads: Vec<Box<dyn Workload<P>>>) {
        let return_map = std::mem::take(&mut state.pending_return_map);
        for (w, slot) in workloads.into_iter().zip(return_map) {
            if let Some(entry_idx) = slot
                && let WorkloadEntry::Instance(opt) = &mut self.entries[entry_idx]
            {
                *opt = Some(w);
            }
            // Factory-created workloads are dropped
        }
    }

    /// Spin up a fresh deterministic executor, run the orchestrator on it,
    /// and return its outcome.
    fn run_orchestrator_blocking(inputs: RunOrchestratorInputs<'_, P>) -> OrchestrationOutcome<P> {
        // Fresh executor per iteration: dropping it cancels every task that
        // leaked past the settle phase, so no state crosses into the next seed
        // (the same contract dropping the per-iteration tokio runtime gave).
        let mut executor = crate::executor::Executor::new(inputs.seed);
        let task_panics = TaskPanicTracker::default();
        let diagnostics = inputs.obs_handle.clone();
        let outcome = executor.block_on(Self::orchestrator_future(inputs, task_panics.clone()));
        drop(executor);
        Self::finish_orchestration(outcome, &task_panics, &diagnostics)
    }

    /// The orchestrator of one iteration, as a future the caller drives on
    /// its own executor: to completion ([`Self::run_orchestrator_blocking`])
    /// or in steps (a live simulation, `super::live`).
    pub(super) fn orchestrator_future(
        inputs: RunOrchestratorInputs<'_, P>,
        tracker: TaskPanicTracker,
    ) -> impl std::future::Future<Output = OrchestrationOutcome<P>> + '_ {
        let RunOrchestratorInputs {
            seed,
            metrics_factory,
            iteration_count,
            workloads,
            workload_info,
            client_info,
            process_config,
            sim,
            fault_injectors,
            later_windows,
            chaos_duration,
            chaos_until_run_ends,
            obs_handle,
            run_time_budget,
            max_spawns,
            seed_values,
            providers,
        } = inputs;
        async move {
            WorkloadOrchestrator::orchestrate_workloads(OrchestrateInputs {
                workloads,
                fault_injectors,
                later_windows,
                obs: obs_handle,
                workload_info: &workload_info,
                client_info: &client_info,
                process_config,
                seed,
                sim,
                chaos_duration,
                chaos_until_run_ends,
                metrics_factory: metrics_factory.as_ref(),
                iteration_count,
                run_time_budget,
                max_spawns,
                seed_values: &seed_values,
                task_panics: tracker,
                providers: &*providers,
            })
            .await
        }
    }

    /// Report the task panics no one observed, once the orchestrator's
    /// executor is gone, and fold them into the outcome.
    pub(super) fn finish_orchestration(
        outcome: OrchestrationOutcome<P>,
        task_panics: &TaskPanicTracker,
        diagnostics: &SimulationLayerHandle,
    ) -> OrchestrationOutcome<P> {
        let panics = task_panics.take();
        for panic in &panics {
            tracing::error!(
                target: "moonpool_sim::runner",
                actor = %panic.actor,
                task = %panic.task,
                panic = %panic.message,
                "unobserved_task_panic"
            );
            diagnostics.record_task_panic(&panic.actor, &panic.task, &panic.message);
        }
        // A fatal outcome can skip the orchestrator's usual final step pass.
        // Let invariants see post-teardown diagnostics before the report is made.
        if outcome.is_err() || !panics.is_empty() {
            diagnostics.run_invariants();
        }
        if panics.is_empty() {
            return outcome;
        }
        outcome.map(|mut output| {
            output.results.extend(panics.into_iter().map(|panic| {
                Err(SimulationError::InvalidState(format!(
                    "{} task '{}' panicked: {}",
                    panic.actor, panic.task, panic.message
                )))
            }));
            output
        })
    }

    /// Build a `SimWorld` for the iteration, picking each chaos surface's config
    /// from its [`ChaosMode`]: `None` ⇒ off (default latencies, no fault),
    /// `Random` ⇒ `random_for_seed`,
    /// `Swarm` ⇒ `swarm_for_seed`.
    ///
    /// The Swarm network subset (if any) draws from the simulation stream
    /// before the storage subset, and the datagram subset after both, keeping
    /// the per-seed draw order fixed and reproducible (see the draw-order
    /// contract on [`ChaosMode::resolve`]).
    /// The caller's tunes, then its
    /// [`NetworkFaultMask`](crate::NetworkFaultMask) and
    /// [`StorageFaultMask`](crate::StorageFaultMask), are applied
    /// afterward and consume no draws.
    pub(super) fn build_sim_for_iteration(&self, seed: u64) -> crate::sim::SimWorld {
        let network_chaos = self.network_chaos;
        let storage_chaos = self.storage_chaos;
        // Network before storage, both on the configuration stream, before
        // the world reseeds the stream for the run (the draw-order contract
        // on `ChaosMode::resolve`).
        let mut network_config = ChaosMode::resolve(
            network_chaos,
            crate::NetworkConfiguration::without_chaos,
            crate::NetworkConfiguration::random_for_seed,
            crate::NetworkConfiguration::swarm_for_seed,
        );
        let mut storage_config = ChaosMode::resolve(
            storage_chaos,
            crate::storage::StorageConfiguration::default,
            crate::storage::StorageConfiguration::random_for_seed,
            crate::storage::StorageConfiguration::swarm_for_seed,
        );
        // Buggify value-perturbation is a modifier layered on top of an enabled
        // surface — only spike knobs where chaos is actually on, so it never
        // silently switches on a fault family that wasn't enabled. Draws from
        // `SIM_RNG` (buggify is live by now; see `reset_per_iteration_state`).
        if self.buggify_knobs {
            if network_chaos.is_some() {
                network_config.chaos.apply_buggify_knobs();
            }
            if storage_chaos.is_some() {
                storage_config.apply_buggify_knobs();
            }
        }
        // Last on this stream: no draw follows that these could move.
        network_config.chaos.datagrams = ChaosMode::resolve(
            network_chaos,
            crate::network::DatagramChaos::disabled,
            crate::network::DatagramChaos::random_for_seed,
            crate::network::DatagramChaos::swarm_for_seed,
        );
        // The caller's tunes edit an enabled surface's sampled profile. They
        // draw nothing, so replay does not change.
        if network_chaos.is_some() {
            for tune in &self.network_tunes {
                tune(&mut network_config.chaos);
            }
        }
        if storage_chaos.is_some() {
            for tune in &self.storage_tunes {
                tune(&mut storage_config);
            }
        }
        // A caller mask is the final fault-family decision. It consumes no RNG,
        // so adding or omitting it cannot shift config sampling or replay.
        self.network_fault_mask.apply_to(&mut network_config.chaos);
        self.storage_fault_mask.apply_to(&mut storage_config);
        // Distance latency is deployment shape, not a per-seed fault: it is
        // applied verbatim, whatever the chaos mode.
        network_config.link_latency.clone_from(&self.link_latency);
        if let Some(window) = self.tcp_send_window_bytes {
            network_config.tcp_send_window_bytes = Some(window);
        }
        if let Some(capacity) = self.accept_backlog_capacity {
            network_config.accept_backlog_capacity = capacity;
        }
        if let Some(bytes) = self.udp_receive_buffer_bytes {
            network_config.udp_receive_buffer_bytes = bytes;
        }
        // Read-only: the families this seed can fire, after Swarm and the
        // masks. It draws nothing. The network engine records the datagram
        // families itself, with the first datagram.
        let families = (network_chaos.is_some() || storage_chaos.is_some()).then(|| {
            let (network, _) = crate::NetworkFaultMask::of(&network_config.chaos).split_datagrams();
            crate::SimFaultEvent::ChaosFamilies {
                network: network.names(),
                storage: crate::StorageFaultMask::of(&storage_config).names(),
            }
        });
        let mut sim = crate::sim::SimWorld::new_with_network_config_and_seed(network_config, seed);
        // Unlike raw `SimWorld` use, a builder campaign has explicit phases.
        // Setup and the post-chaos quiet tail must not inherit the global sleep
        // delay fault merely because the sampled network config enabled it.
        sim.prepare_buggified_delay_campaign();
        sim.set_storage_config(storage_config);
        if let Some(event) = families {
            sim.note_fault(event);
        }
        sim
    }

    /// This seed's attrition regimes and outages, in registration order,
    /// with the seed plan applied: an outage it calms makes no draw.
    fn regimes_for_seed(
        &self,
        plan: &super::SeedPlan,
        process_config: Option<&super::process_manager::ProcessConfig<'static, P>>,
    ) -> (Vec<Attrition>, Vec<crate::runner::outage::Outage>) {
        // Derive the per-seed attrition regimes, in registration order: `Swarm`
        // draws a fresh reboot regime from the simulation stream (after the
        // reset and the breakpoints — the draw-order contract on
        // `ChaosMode::resolve`); `Random` uses the configured weights as
        // written. An attrition entry is always enabled, so `off` never runs.
        let attritions: Vec<Attrition> = self
            .attritions
            .iter()
            .map(|(base, mode)| {
                ChaosMode::resolve(
                    Some(*mode),
                    || base.clone(),
                    || base.clone(),
                    || {
                        base.swarm_for_seed_with_topology(
                            process_config.map(|config| &config.machine_registry),
                        )
                    },
                )
            })
            .collect();
        // Then the outages, in registration order: `Swarm` keeps or drops each
        // one (and its straggler) with two draws; `Random` keeps it as written.
        let outages: Vec<crate::runner::outage::Outage> = self
            .outages
            .iter()
            .filter_map(|(base, mode)| {
                // An outage the plan calms is dropped before its draws: it
                // makes none on this seed.
                if !plan.strikes(&base.groups) {
                    return None;
                }
                ChaosMode::resolve(
                    Some(*mode),
                    || Some(base.clone()),
                    || Some(base.clone()),
                    || base.swarm_for_seed(),
                )
            })
            .collect();
        (attritions, outages)
    }

    /// Resolve this seed's CPU model (installed on `sim`), gray-failure,
    /// clock and pause regimes, then build every fault injector of the
    /// timeline. The CPU model, then the gray failures, then the clock model,
    /// then the pauses draw last of all: a campaign without them makes none
    /// of these draws, so opting in shifts no other surface's sample (the
    /// draw-order contract).
    fn fault_injectors_for_seed(
        &self,
        sim: &crate::SimWorld,
        attritions: &[Attrition],
        outages: &[crate::runner::outage::Outage],
    ) -> (Vec<Box<dyn FaultInjector>>, Vec<LaterWindow>) {
        let cpu_model = self.cpu_chaos.and_then(|mode| {
            ChaosMode::resolve(
                Some(mode),
                || None,
                || Some(crate::CpuModel::random_for_seed()),
                crate::CpuModel::swarm_for_seed,
            )
        });
        if cpu_model.is_some() {
            crate::assert_reachable!("cpu: a seed runs with the CPU model on");
        } else if self.cpu_chaos.is_some() {
            crate::assert_reachable!("cpu: a seed runs with the CPU model off");
        }
        sim.set_cpu_model(cpu_model);
        let gray_failures: Vec<crate::runner::gray_failure::GrayFailure> = self
            .gray_failures
            .iter()
            .map(|(base, mode)| {
                ChaosMode::resolve(
                    Some(*mode),
                    || base.clone(),
                    || base.clone(),
                    || base.swarm_for_seed(),
                )
            })
            .collect();
        // The clock model draws after every other surface but the pauses.
        let clock_model = self.clock_chaos.and_then(|mode| {
            ChaosMode::resolve(
                Some(mode),
                || None,
                || Some(crate::ClockModel::random_for_seed()),
                crate::ClockModel::swarm_for_seed,
            )
        });
        if clock_model.is_some() {
            crate::assert_reachable!("clocks: a seed runs with per-process clocks");
        } else if self.clock_chaos.is_some() {
            crate::assert_reachable!("clocks: a seed runs with the world clock");
        }
        let clocks_on = clock_model.is_some();
        sim.set_clock_model(clock_model);
        // The pauses draw after the clock model.
        let pauses: Vec<crate::runner::pause::Pause> = self
            .pauses
            .iter()
            .filter_map(|(base, mode)| {
                ChaosMode::resolve(
                    Some(*mode),
                    || None,
                    || Some(base.clone()),
                    || base.swarm_for_seed(),
                )
            })
            .collect();
        // The quiet gaps draw last of all, and only with `chaos_rounds`.
        let gaps = self
            .chaos_rounds
            .as_ref()
            .map_or_else(Vec::new, super::builder::ChaosRounds::draw_gaps);
        let mut regimes = Self::regimes_description(
            attritions,
            outages,
            cpu_model.is_some(),
            &gray_failures,
            clocks_on,
            &pauses,
            self.fault_factories.len(),
        );
        if !gaps.is_empty() {
            regimes.push(format!("windows({})", gaps.len() + 1));
        }
        if !regimes.is_empty() {
            sim.note_fault(crate::SimFaultEvent::ChaosRegimes {
                regimes: regimes.join(","),
            });
        }
        // One fresh set of injectors per chaos window, built from the same
        // regimes: building draws nothing.
        let window_injectors = || {
            let mut injectors = Self::collect_fault_injectors(
                &self.fault_factories,
                attritions.to_vec(),
                outages.to_vec(),
                gray_failures.clone(),
                pauses.clone(),
                &self.spawnable_groups,
                self.chaos_duration,
            );
            // The clock model steps wall clocks during the chaos window.
            if clocks_on && self.chaos_duration.is_some() {
                injectors.push(Box::new(crate::runner::clock_step::ClockStepInjector));
            }
            injectors
        };
        // The first window's set first: a factory that counts sees the
        // windows in order.
        let first = window_injectors();
        let later = gaps
            .into_iter()
            .map(|gap_before| LaterWindow {
                gap_before,
                injectors: window_injectors(),
            })
            .collect();
        (first, later)
    }

    /// The seed-level regimes a run has on, in draw order, for the
    /// [`ChaosRegimes`](crate::SimFaultEvent::ChaosRegimes) event. Reads
    /// only; it draws nothing.
    fn regimes_description(
        attritions: &[Attrition],
        outages: &[crate::runner::outage::Outage],
        cpu: bool,
        gray_failures: &[crate::runner::gray_failure::GrayFailure],
        clocks: bool,
        pauses: &[crate::runner::pause::Pause],
        custom: usize,
    ) -> Vec<String> {
        let mut regimes = Vec::new();
        for attrition in attritions {
            let kinds: Vec<&str> = [
                ("graceful", attrition.prob_graceful),
                ("crash", attrition.prob_crash),
                ("wipe", attrition.prob_wipe),
            ]
            .into_iter()
            .filter(|(_, weight)| *weight > 0.0)
            .map(|(name, _)| name)
            .collect();
            regimes.push(if kinds.is_empty() {
                "attrition(never)".to_owned()
            } else {
                format!("attrition({})", kinds.join("+"))
            });
        }
        regimes.extend(outages.iter().map(|_| "outage".to_owned()));
        if cpu {
            regimes.push("cpu".to_owned());
        }
        for gray in gray_failures {
            let kinds: Vec<&str> = [
                ("cpu", gray.kinds.cpu && cpu),
                ("disk", gray.kinds.disk),
                ("network", gray.kinds.network),
            ]
            .into_iter()
            .filter(|(_, on)| *on)
            .map(|(name, _)| name)
            .collect();
            if !kinds.is_empty() {
                regimes.push(format!("gray({} max {})", kinds.join("+"), gray.max_slow));
            }
        }
        if clocks {
            regimes.push("clocks".to_owned());
        }
        regimes.extend(
            pauses
                .iter()
                .map(|pause| format!("pause(max {})", pause.max_paused)),
        );
        if custom > 0 {
            regimes.push(format!("custom injectors x{custom}"));
        }
        regimes
    }

    /// Build one fresh injector per registered factory and one built-in
    /// attrition injector per resolved attrition regime. Every injector is
    /// rebuilt for every timeline and dropped with it (mirroring factory
    /// workloads); nothing comes back to the builder.
    fn collect_fault_injectors(
        fault_factories: &[Box<dyn Fn() -> Box<dyn FaultInjector> + 'static>],
        attritions: Vec<Attrition>,
        outages: Vec<crate::runner::outage::Outage>,
        gray_failures: Vec<crate::runner::gray_failure::GrayFailure>,
        pauses: Vec<crate::runner::pause::Pause>,
        spawnable_groups: &[String],
        chaos_duration: Option<Duration>,
    ) -> Vec<Box<dyn FaultInjector>> {
        let mut fault_injectors: Vec<Box<dyn FaultInjector>> =
            fault_factories.iter().map(|factory| factory()).collect();
        for attrition in attritions {
            fault_injectors.push(Box::new(
                crate::runner::fault_injector::AttritionInjector::new(attrition),
            ));
        }
        for outage in outages {
            fault_injectors.push(Box::new(crate::runner::outage::OutageInjector::new(outage)));
        }
        for pause in pauses {
            fault_injectors.push(Box::new(crate::runner::pause::PauseInjector::new(pause)));
        }
        // Without a chaos window no injector runs (validated up front).
        if let Some(chaos_duration) = chaos_duration {
            for gray in gray_failures {
                // A regime on a group spawned mid-run picks its victims late.
                let late = matches!(
                    &gray.victims,
                    crate::GrayVictims::Group(group) if spawnable_groups.contains(group)
                );
                fault_injectors.push(Box::new(
                    crate::runner::gray_failure::GrayFailureInjector::new(
                        gray,
                        chaos_duration,
                        late,
                    ),
                ));
            }
        }
        fault_injectors
    }

    /// Refuse a [`Self::buggify_activation`] that is no probability.
    fn validate_buggify_activation(&self) -> Result<(), SimulationError> {
        if (0.0..=1.0).contains(&self.buggify_activation) {
            return Ok(());
        }
        Err(SimulationError::InvalidConfiguration(format!(
            "SimulationBuilder::buggify_activation takes a chance from 0.0 to 1.0, not {}",
            self.buggify_activation
        )))
    }

    /// Refuse fault injectors that could never run: injectors (custom
    /// factories, attrition regimes and outages) only run inside the chaos
    /// window, so without [`Self::chaos_duration`] they would be dropped
    /// unrun while the campaign reports success. Also refuse an outage that
    /// names no registered group or carries a malformed range, and an
    /// attrition regime that can never reboot a process
    /// ([`Self::attrition_invalid`]), and what
    /// [`Self::validate_buggify_activation`] refuses.
    pub(super) fn validate_fault_injectors(&self) -> Result<(), SimulationError> {
        self.validate_buggify_activation()?;
        // A group spawned mid-run counts once it is declared.
        let registered: Vec<&str> = self
            .process_entries
            .iter()
            .map(|entry| entry.name.as_str())
            .chain(self.spawnable_groups.iter().map(String::as_str))
            .collect();
        if let Some(reason) = self
            .outages
            .iter()
            .find_map(|(outage, _)| outage.invalid(&registered))
        {
            return Err(SimulationError::InvalidConfiguration(reason));
        }
        if let Some(reason) = self
            .gray_failures
            .iter()
            .find_map(|(gray, _)| gray.invalid(&registered))
        {
            return Err(SimulationError::InvalidConfiguration(reason));
        }
        if let Some(reason) = self
            .pauses
            .iter()
            .find_map(|(pause, _)| pause.invalid(&registered))
        {
            return Err(SimulationError::InvalidConfiguration(reason));
        }
        if let Some(reason) = self
            .attritions
            .iter()
            .find_map(|(attrition, _)| self.attrition_invalid(attrition))
        {
            return Err(SimulationError::InvalidConfiguration(reason));
        }
        if self.chaos_end == super::builder::ChaosEnd::WithRun && self.chaos_duration.is_none() {
            return Err(SimulationError::InvalidConfiguration(
                "SimulationBuilder::chaos_until_run_ends needs SimulationBuilder::chaos_duration: \
                 the cap of the chaos phase and the reference length of a gray failure's window"
                    .into(),
            ));
        }
        if let Some(rounds) = &self.chaos_rounds {
            if let Some(reason) = rounds.invalid() {
                return Err(SimulationError::InvalidConfiguration(reason));
            }
            if self.chaos_duration.is_none() {
                return Err(SimulationError::InvalidConfiguration(
                    "SimulationBuilder::chaos_rounds needs SimulationBuilder::chaos_duration: \
                     the length of each chaos window"
                        .into(),
                ));
            }
            if self.chaos_end == super::builder::ChaosEnd::WithRun {
                return Err(SimulationError::InvalidConfiguration(
                    "SimulationBuilder::chaos_rounds cannot go with \
                     SimulationBuilder::chaos_until_run_ends: that chaos phase has no fixed \
                     length to repeat"
                        .into(),
                ));
            }
        }
        if self.chaos_duration.is_some() {
            return Ok(());
        }
        let mut unrun = Vec::new();
        if !self.fault_factories.is_empty() {
            unrun.push(format!(
                "{} fault_factory injector(s)",
                self.fault_factories.len()
            ));
        }
        if !self.attritions.is_empty() {
            unrun.push(format!(
                "{} Chaos::Attrition regime(s)",
                self.attritions.len()
            ));
        }
        if !self.outages.is_empty() {
            unrun.push(format!("{} Chaos::Outage regime(s)", self.outages.len()));
        }
        if !self.gray_failures.is_empty() {
            unrun.push(format!(
                "{} Chaos::GrayFailure regime(s)",
                self.gray_failures.len()
            ));
        }
        if !self.pauses.is_empty() {
            unrun.push(format!("{} Chaos::Pause regime(s)", self.pauses.len()));
        }
        if unrun.is_empty() {
            return Ok(());
        }
        Err(SimulationError::InvalidConfiguration(format!(
            "{} registered without SimulationBuilder::chaos_duration: fault injectors only run \
             inside the chaos window, so they would never fire; set chaos_duration",
            unrun.join(" and ")
        )))
    }

    /// Whether every workload comes from a factory, so that a seed whose
    /// workload task was lost does not stop the campaign.
    fn workloads_rebuilt_each_seed(&self) -> bool {
        self.entries
            .iter()
            .all(|entry| matches!(entry, WorkloadEntry::Factory { .. }))
    }

    /// Why an attrition regime can never reboot a process, if it cannot:
    /// its failure-domain scope has no `.cluster()` topology.
    fn attrition_invalid(&self, attrition: &Attrition) -> Option<String> {
        use crate::runner::process::AttritionScope;
        if attrition.scope == AttritionScope::PerProcess {
            return None;
        }
        let scope = attrition.scope;
        let clustered = self
            .process_entries
            .iter()
            .any(|entry| entry.locality.is_some());
        (!clustered).then(|| {
            format!(
                "a Chaos::Attrition with scope {scope:?} reboots whole failure domains, but no \
                 process group has a SimulationBuilder::cluster topology: it would never reboot"
            )
        })
    }

    /// Refuse a builder with no workload: no seed would run, and the report
    /// would be green.
    pub(super) fn validate_workloads(&self) -> Result<(), SimulationError> {
        if self.entries.is_empty() {
            return Err(SimulationError::InvalidConfiguration(
                "a simulation needs a workload: without one no seed runs".into(),
            ));
        }
        Ok(())
    }

    /// Enforce the fresh-state boundary required by exploration recipes.
    ///
    /// Factory entries are reconstructed by `resolve_entries` for every root
    /// and continuation. The rejected inputs are opaque mutable values whose
    /// pristine state cannot be recovered after one timeline has run.
    pub(super) fn validate_rerun_lifecycle(&self) -> Result<(), SimulationError> {
        let feature = if self.exploration_config.is_some() {
            "exploration"
        } else if self.check_determinism {
            "check_determinism"
        } else {
            return Ok(());
        };

        if self
            .entries
            .iter()
            .any(|entry| matches!(entry, WorkloadEntry::Instance(..)))
        {
            return Err(SimulationError::InvalidConfiguration(format!(
                "{feature} runs a seed more than once and requires fresh workloads for every run; \
                 use SimulationBuilder::workload_factory or SimulationBuilder::workloads instead \
                 of SimulationBuilder::workload"
            )));
        }
        Ok(())
    }

    /// Check whether the `UntilCoverageStable` saturation condition has been
    /// met this iteration. Returns the new `converged` flag.
    ///
    /// Saturation = every observed sometimes/reachable assertion has fired AND
    /// the progress signal (real code coverage when sancov is available, else
    /// the reached-assertion count) has not grown for `plateau_seeds`
    /// consecutive seeds. Both signals are monotonic non-decreasing, so
    /// `current == prev` marks a quiet seed. A run that observes no coverage
    /// assertion at all is vacuously "all reached" and stops on the plateau.
    fn check_convergence_or_plateau(state: ConvergenceState<'_>) -> bool {
        let ConvergenceState {
            iteration_control,
            iteration_count,
            reached_sometimes,
            all_sometimes_count,
            exploration_active,
            prev_signal,
            plateau_count,
            saturation,
            already_converged,
        } = state;
        if already_converged {
            return true;
        }
        let IterationControl::UntilCoverageStable { plateau_seeds, .. } = iteration_control else {
            return false;
        };

        // Pick the progress signal: real code coverage when instrumented, else
        // the count of distinct reached sometimes/reachable slots.
        let edges = crate::chaos::exploration_glue::code_coverage_edges(exploration_active);
        let (signal, current) = match edges {
            Some(n) => (super::report::SaturationSignal::CodeCoverage, n),
            None => (
                super::report::SaturationSignal::AssertionCoverage,
                reached_sometimes.len(),
            ),
        };

        if iteration_count == 1 {
            *prev_signal = current;
        } else if current == *prev_signal {
            *plateau_count += 1;
        } else {
            *plateau_count = 0;
            *prev_signal = current;
        }

        // With no coverage assertion observed there is nothing left to reach:
        // the plateau alone decides (otherwise such a run could never converge).
        let all_reached = reached_sometimes.len() >= all_sometimes_count;

        let edges_total = crate::chaos::exploration_glue::code_coverage_total().unwrap_or_default();
        *saturation = Some(super::report::SaturationReport {
            signal,
            edges_covered: edges.unwrap_or_default(),
            edges_total,
            sometimes_hit: reached_sometimes.len(),
            sometimes_total: all_sometimes_count,
            plateau_seeds: *plateau_seeds,
        });

        tracing::warn!(
            "saturation: seed={} sometimes={}/{} signal={:?}={} quiet_seeds={}/{}",
            iteration_count,
            reached_sometimes.len(),
            all_sometimes_count,
            signal,
            current,
            *plateau_count,
            plateau_seeds,
        );
        if *plateau_count >= *plateau_seeds && all_reached {
            if all_sometimes_count == 0 {
                tracing::warn!(
                    "no assert_sometimes!/assert_reachable! was observed: saturation was judged \
                     on the {:?} plateau alone",
                    signal,
                );
            }
            tracing::info!(
                "Saturated after {} seeds: all {} sometimes reached, {:?} stable ({}) for {} seeds",
                iteration_count,
                all_sometimes_count,
                signal,
                current,
                *plateau_count,
            );
            return true;
        }
        false
    }

    /// Emit a milestone `info!` every `progress_milestone` iterations.
    fn log_progress_milestone(progress_milestone: usize, iteration_count: usize, max: usize) {
        if iteration_count.is_multiple_of(progress_milestone) {
            let iteration_f64 = super::report::usize_to_f64(iteration_count);
            let max_f64 = super::report::usize_to_f64(max);
            let pct = (iteration_f64 / max_f64) * 100.0;
            tracing::info!(
                iteration = iteration_count,
                total = max,
                "[{}/{}] {:.0}% complete",
                iteration_count,
                max,
                pct,
            );
        }
    }

    /// Reset per-iteration state: capture buffers, RNG, buggify, and chaos.
    fn reset_per_iteration_state(&self, seed: u64, obs_handle: &SimulationLayerHandle) {
        obs_handle.reset_for_seed();
        crate::sim::reset_sim_rng();
        // The configuration draws (process counts, network and storage
        // profiles) read their own stream; `SimWorld` construction reseeds
        // the stream with `seed` for the run (#452).
        crate::sim::rng::set_sim_config_seed(seed);
        // Route moonpool_core::select!'s branch offsets through the simulation
        // stream for this iteration.
        crate::sim::install_select_offset();
        crate::chaos::reset_always_violations();
        crate::chaos::buggify_init(self.buggify_activation);
    }

    /// Resolve the process groups into one `ProcessConfig` for the current
    /// iteration, sampling each group's count/topology/tags from the sim RNG
    /// (already seeded) in registration order. Returns `None` when no group
    /// was registered.
    ///
    /// Group *g* lands on `10.0.{g + 1}.{1..=N}` (see [`process_ip`]), so a
    /// group's members are contiguous and a single-group builder keeps its
    /// historical `10.0.1.x` addresses.
    fn resolve_process_config(
        entries: &[ProcessEntry<P>],
        plan: &super::SeedPlan,
    ) -> Option<super::process_manager::ProcessConfig<'static, P>> {
        for group in plan.counted_groups() {
            assert!(
                entries
                    .iter()
                    .any(|entry| entry.name == group && entry.locality.is_none()),
                "a seed plan sets the count of {group:?}, which is not a .processes() group"
            );
        }
        if entries.is_empty() {
            return None;
        }
        let mut factories = std::collections::BTreeMap::new();
        let mut plans = std::collections::BTreeMap::new();
        let mut faults = std::collections::BTreeMap::new();
        let mut registry = crate::runner::tags::TagRegistry::new();
        let mut machine_registry = MachineRegistry::new();
        let mut group_registry = GroupRegistry::new();
        let mut ips = Vec::new();
        let mut info = Vec::new();
        for (group, entry) in entries.iter().enumerate() {
            let (count, localities) = plan
                .count(&entry.name)
                .map_or_else(|| entry.resolve_shape(), |count| (count, None));
            let base_name = &entry.name;
            // Listed even when this seed drew zero members.
            group_registry.declare(base_name);
            factories.insert(base_name.clone(), entry.factory.clone());
            faults.insert(base_name.clone(), entry.faults.clone());
            plans.insert(
                base_name.clone(),
                crate::runner::membership::GroupPlan {
                    tags: entry.tags.clone(),
                    cluster: entry.locality.is_some(),
                    next_host: count + 1,
                },
            );
            for i in 0..count {
                let ip = process_ip(group, i);
                let ip_addr: std::net::IpAddr = ip.parse().expect("valid process IP");
                registry.register(ip_addr, entry.tags.resolve(i));
                if let Some(localities) = &localities {
                    machine_registry.register(ip_addr, localities[i].clone());
                }
                group_registry.register(ip_addr, base_name);
                ips.push(ip.clone());
                let name = if count == 1 {
                    base_name.clone()
                } else {
                    format!("{base_name}-{i}")
                };
                info.push((name, ip));
            }
        }
        Some(super::process_manager::ProcessConfig {
            factories,
            info,
            ips,
            tag_registry: registry,
            machine_registry,
            group_registry,
            plans,
            faults,
        })
    }

    /// Initialise the assertion region (heap, or `MAP_SHARED` + explorer), and
    /// create the frontier controller when an exploration config is present.
    #[cfg(feature = "exploration")]
    pub(super) fn init_assertions_and_exploration(&self) -> Option<moonpool_explorer::Explorer> {
        crate::chaos::exploration_glue::init_assertion_region();
        let config = self.exploration_config.as_ref()?;
        moonpool_explorer::set_rng_count_hook(crate::sim::rng_call_count);
        match moonpool_explorer::Explorer::new(config.clone()) {
            Ok(mut explorer) => {
                explorer.record_timelines(
                    self.exploration_tree == super::builder::ExplorationTree::Record,
                );
                Some(explorer)
            }
            Err(e) => {
                tracing::error!("Failed to initialize exploration: {}", e);
                None
            }
        }
    }

    /// Scan all assertion slots from shared memory: insert the message hash
    /// of every satisfied coverage assertion into `reached`, warn for
    /// incomplete sites, and return the number of unique observed coverage
    /// contracts.
    ///
    /// The key is the hash of the full message, not the stored text: two
    /// sites whose messages share their first 63 bytes stay two sites.
    fn scan_assertion_slots(reached: &mut std::collections::BTreeSet<u64>) -> usize {
        use moonpool_assertions::AssertKind;

        let slots = moonpool_assertions::assertion_read_all();
        let names = crate::chaos::assertions::slot_names(&slots);
        let mut observed = std::collections::BTreeSet::new();
        for (slot, name) in slots.iter().zip(&names) {
            let Some(kind) = AssertKind::from_u8(slot.kind) else {
                continue;
            };
            if !matches!(
                kind,
                AssertKind::Sometimes
                    | AssertKind::NumericSometimes
                    | AssertKind::Reachable
                    | AssertKind::BooleanSometimesAll
            ) {
                continue;
            }
            observed.insert(slot.msg_hash);
            let satisfied = match kind {
                AssertKind::BooleanSometimesAll => {
                    slot.frontier_target > 0 && slot.frontier >= slot.frontier_target
                }
                _ => slot.pass_count > 0,
            };
            if satisfied {
                reached.insert(slot.msg_hash);
            } else if !reached.contains(&slot.msg_hash) {
                tracing::warn!(
                    "INCOMPLETE coverage slot: kind={:?} msg={:?} pass={} fail={} frontier={}/{}",
                    kind,
                    name,
                    slot.pass_count,
                    slot.fail_count,
                    slot.frontier,
                    slot.frontier_target
                );
            }
        }
        observed.len()
    }

    #[instrument(skip_all)]
    /// Run the simulation and generate a report.
    ///
    /// Creates a fresh deterministic [`Executor`](crate::executor::Executor)
    /// per iteration for full isolation — all tasks are killed when the
    /// executor is dropped at iteration end.
    ///
    /// Failing seeds are not errors: they are in the report. An `Err` means
    /// the builder cannot run as configured, and no seed ran.
    ///
    /// # Errors
    ///
    /// Returns [`SimulationError::InvalidConfiguration`] when exploration or
    /// [`Self::check_determinism`] is combined with an instance workload (its
    /// state cannot be reconstructed for each rerun), or when fault injectors
    /// ([`Self::fault_factory`], [`Chaos::Attrition`](super::config::Chaos::Attrition)) are registered without
    /// [`Self::chaos_duration`]. [`SimulationError::InvalidState`] while this
    /// thread holds a [`LiveSimulation`](super::live::LiveSimulation).
    ///
    /// # Panics
    ///
    /// Panics if a simulation invariant fails or a workload panics. Also
    /// panics when a process group draws more than 255 processes, the most its
    /// `10.0.{group}.x` range can address.
    pub fn run(self) -> Result<SimulationReport, SimulationError> {
        super::live::check_no_live_run()?;
        self.run_campaign(1, None)
    }

    /// [`Self::run`] on `jobs` threads: this builder on the calling thread,
    /// and one that `build` makes on each other thread
    /// ([`campaign::run`](crate::campaign::run), which refuses what cannot
    /// run on several threads).
    pub(super) fn run_on_threads(
        self,
        jobs: usize,
        build: &(dyn Fn() -> Self + Sync),
    ) -> Result<SimulationReport, SimulationError> {
        super::live::check_no_live_run()?;
        self.run_campaign(jobs, Some(build))
    }

    fn run_campaign(
        mut self,
        jobs: usize,
        build: Option<&(dyn Fn() -> Self + Sync)>,
    ) -> Result<SimulationReport, SimulationError> {
        self.validate_workloads()?;
        self.validate_rerun_lifecycle()?;
        self.validate_fault_injectors()?;

        let _per_run_reset = PerRunStateReset;
        let _region_cleanup = AssertionRegionCleanup;
        let (obs_handle, _obs_guard) = self.install_observability();

        #[cfg(feature = "exploration")]
        let explorer = self.init_assertions_and_exploration();
        #[cfg(not(feature = "exploration"))]
        crate::chaos::exploration_glue::init_assertion_region();
        // Declared sites get their slots before the first seed, so a site
        // that no seed reaches is reported (#383).
        let declared = crate::chaos::assertions::declare_sites(
            &self.declared_site_modules,
            &self.exempt_declared_sites,
        );
        if !self.declared_site_modules.is_empty() {
            tracing::info!(declared, "assertion sites declared at link time");
        }

        let loaded_corpus = self.load_corpus();
        let campaign = Campaign {
            sequence: SeedSequence::new(
                &self.iteration_control,
                std::mem::take(&mut self.seeds),
                self.base_seed,
            ),
            start: Instant::now(),
            budget: self.wall_clock_budget,
            budget_spent: AtomicBool::new(false),
        };
        // More threads than seeds would only build a simulation each.
        let jobs = jobs.clamp(1, campaign.sequence.limit().max(1));
        let mut state = RunState::new(&campaign);
        #[cfg(feature = "exploration")]
        {
            state.explorer = explorer;
        }

        let deadlocked = match build {
            Some(build) if jobs > 1 => {
                self.run_seeds_on_threads(jobs, build, &mut state, &obs_handle, &campaign)
            }
            _ => self.run_seeds(&mut state, &obs_handle, &campaign),
        };
        self.store_corpus(&loaded_corpus, &seeds_of(&state.runs), &state.corpus_seeds);

        // Read the sancov totals while the controller (which owns the sancov
        // shared memory) is still alive, then drop it — freeing the worker
        // slots and coverage buffers. Without the `exploration` feature there
        // is no exploration data — the report's `exploration` field is simply
        // `None`, keeping the public report shape identical.
        #[cfg(feature = "exploration")]
        let exploration = {
            let sancov_edges = (
                moonpool_explorer::sancov_edges_covered(),
                moonpool_explorer::sancov_edge_count(),
            );
            state.explorer = None;
            let totals = std::mem::take(&mut state.exploration_totals);
            self.exploration_config
                .is_some()
                .then(|| totals.into_report(sancov_edges, state.converged))
        };
        #[cfg(not(feature = "exploration"))]
        let exploration = None;

        Ok(Self::build_final_report(
            state.runs,
            &self.iteration_control,
            FinalReportInputs {
                reach: state.reach,
                run_id: campaign.sequence.run_id(),
                jobs,
                elapsed: campaign.start.elapsed(),
                converged: state.converged,
                deadlocked,
                budget_spent: campaign.budget_spent.load(Ordering::Relaxed),
                corpus_seeds: state.corpus_seeds,
                saturation: state.saturation,
                exploration,
            },
        ))
    }

    /// Install the observability layer on this thread, for its whole run.
    /// All registered invariants live on the layer handle. The guard restores
    /// the previous subscriber when it drops.
    fn install_observability(&mut self) -> (SimulationLayerHandle, InstallGuard) {
        let layer = SimulationLayer::new()
            .with_level(self.trace_level)
            .with_capture(self.timeline == super::builder::TimelineCapture::On);
        let (obs_handle, guard) = layer.install();
        for invariant in self.invariants.drain(..) {
            obs_handle.register(invariant);
        }
        (obs_handle, guard)
    }

    /// Run seeds on this thread until the campaign gives no more. Returns
    /// whether a deadlocked seed that lost an instance workload aborted it;
    /// the report still carries everything gathered so far.
    fn run_seeds(
        &mut self,
        state: &mut RunState,
        obs_handle: &SimulationLayerHandle,
        campaign: &Campaign,
    ) -> bool {
        while let Some(iteration) = campaign.sequence.next() {
            let outcome =
                self.execute_iteration(state, obs_handle, iteration, campaign.sequence.limit());
            if outcome == IterationOutcome::Deadlocked {
                return true;
            }
            if state.converged {
                break;
            }
            campaign.check_budget();
        }
        false
    }

    /// Run the seeds of `campaign` on this thread and on `jobs - 1` helpers,
    /// each with a builder that `build` makes, and collect every run in
    /// `state`. Returns what [`Self::run_seeds`] returns.
    fn run_seeds_on_threads(
        &mut self,
        jobs: usize,
        build: &(dyn Fn() -> Self + Sync),
        state: &mut RunState,
        obs_handle: &SimulationLayerHandle,
        campaign: &Campaign,
    ) -> bool {
        let table = moonpool_assertions::RegionView::current()
            .expect("the run made its assertion region before the first seed");
        let _shared = crate::chaos::assertions::share_table();
        std::thread::scope(|scope| {
            let _stop = StopOnPanic(campaign);
            let helpers: Vec<_> = (1..jobs)
                .map(|job| {
                    std::thread::Builder::new()
                        .name(format!("seeds-{job}"))
                        .stack_size(THREAD_STACK)
                        .spawn_scoped(scope, move || {
                            let _stop = StopOnPanic(campaign);
                            build().run_helper(campaign, table)
                        })
                        .expect("the system starts a thread for the campaign")
                })
                .collect();
            let deadlocked = self.run_seeds(state, obs_handle, campaign);
            for helper in helpers {
                match helper.join() {
                    Ok((runs, reach)) => {
                        state.runs.extend(runs);
                        state.reach.absorb(&reach);
                    }
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
            deadlocked
        })
    }

    /// Run seeds of `campaign` on a helper thread, which accounts its
    /// assertions into `table`.
    fn run_helper(
        mut self,
        campaign: &Campaign,
        table: moonpool_assertions::RegionView,
    ) -> (Vec<SeedRun>, SeedReach) {
        let _per_run_reset = PerRunStateReset;
        let _region_cleanup = AssertionRegionCleanup;
        // Safety: the calling thread of the campaign owns the regions. It
        // frees them after the scope of this thread, and `share_table` on
        // each thread keeps the per-run reset off them.
        unsafe { table.install() };
        let _shared = crate::chaos::assertions::share_table();
        let (obs_handle, _obs_guard) = self.install_observability();
        let mut state = RunState::new(campaign);
        self.run_seeds(&mut state, &obs_handle, campaign);
        (state.runs, state.reach)
    }

    /// Execute one iteration of the run loop, of at most `limit`. Returns
    /// [`IterationOutcome::Deadlocked`] when the loop must stop early.
    fn execute_iteration(
        &mut self,
        state: &mut RunState,
        obs_handle: &SimulationLayerHandle,
        iteration: Iteration,
        limit: usize,
    ) -> IterationOutcome {
        let Iteration {
            number: iteration_count,
            seed,
        } = iteration;

        let _named = SeedOnPanic(seed);
        moonpool_assertions::reach::start_run();
        self.prepare_iteration(obs_handle, seed, iteration_count);

        #[cfg(feature = "exploration")]
        if let Some(explorer) = state.explorer.as_mut() {
            explorer.begin_seed(seed);
        }

        let (orchestration_result, start_time) =
            self.run_orchestrator_for_iteration(state, obs_handle, seed, iteration_count);

        #[cfg(feature = "exploration")]
        let root_failed = match &orchestration_result {
            Ok(output) => Self::run_failed(output),
            Err(_) => true,
        };

        let wall_time = start_time.elapsed();
        let (mut run, outcome) = match orchestration_result {
            Ok(OrchestrateOutput {
                workloads,
                results,
                metrics,
            }) => {
                self.return_entries(state, workloads);
                let violations = crate::chaos::always_violations();
                let run = SeedRun::completed(iteration, wall_time, &results, violations, metrics);
                Self::log_progress_milestone(state.progress_milestone, iteration_count, limit);
                (run, IterationOutcome::Completed)
            }
            Err(Deadlock { stall }) => (
                SeedRun::lost_workload(iteration, stall),
                IterationOutcome::Deadlocked,
            ),
        };
        let census = crate::runner::fault_census::seed_census(obs_handle);
        if run.failed() {
            run.tell(crate::runner::fault_summary::failed_seed_report(
                obs_handle,
                &census,
                crate::chaos::assertions::first_always_violation(),
                crate::chaos::assertions::violation_cut(),
            ));
        }
        run.count_faults(census);
        state.runs.push(run);
        if outcome == IterationOutcome::Deadlocked {
            state.count_reach();
            crate::sim::stop_determinism_canary();
            // Keep the per-seed exploration series aligned with seeds_used.
            #[cfg(feature = "exploration")]
            if self.exploration_config.is_some() {
                state
                    .exploration_totals
                    .accumulate(state.explorer.as_ref(), seed);
            }
            crate::chaos::buggify_reset();
            // A lost instance workload cannot run the next seed. Workloads
            // built by a factory are built again, so the campaign goes on and
            // the seed counts as failed.
            if self.workloads_rebuilt_each_seed() {
                return IterationOutcome::Completed;
            }
            return IterationOutcome::Deadlocked;
        }

        if self.check_determinism {
            self.run_determinism_check(state, obs_handle, seed, iteration_count);
        }
        // The canary replays the same seed. The timelines of the exploration
        // are no seeds, so the count ends before them.
        state.count_reach();

        #[cfg(feature = "exploration")]
        self.run_exploration_phase(state, obs_handle, seed, iteration_count, root_failed);

        self.finish_iteration(state, seed, iteration_count);
        IterationOutcome::Completed
    }

    /// The determinism canary's second pass (see
    /// [`SimulationBuilder::check_determinism`]): replay the seed exactly as
    /// the root run was set up, compare every draw's fingerprint against the
    /// record, and fail the iteration on the first divergence, an extra draw,
    /// or an unconsumed tail.
    fn run_determinism_check(
        &mut self,
        state: &mut RunState,
        obs_handle: &SimulationLayerHandle,
        seed: u64,
        iteration_count: usize,
    ) {
        crate::sim::begin_determinism_check();
        // The replay's assertion evaluations accumulate beside the root run's:
        // the first run's counts are part of the report and must survive.
        crate::chaos::assertions::skip_next_assertion_reset();
        self.reset_per_iteration_state(seed, obs_handle);
        self.stage_replay_recipe();
        let (outcome, _start) =
            self.run_orchestrator_for_iteration(state, obs_handle, seed, iteration_count);
        // The replay is a full run of the seed and is judged like one: a
        // workload error, an always-violation or a deadlock fails the seed even
        // when the draw fingerprints matched.
        let replay_failure = match outcome {
            Ok(output) => {
                let errors = output.results.iter().filter(|r| r.is_err()).count();
                self.return_entries(state, output.workloads);
                if errors > 0 {
                    Some(format!(
                        "determinism canary: the replay's workloads failed ({errors} error(s))"
                    ))
                } else if crate::chaos::has_always_violations() {
                    Some("determinism canary: the replay violated an always-assertion".to_string())
                } else {
                    None
                }
            }
            Err(_) => Some("determinism canary: the replay deadlocked".to_string()),
        };
        let verdict = crate::sim::finish_determinism_check();
        let matched = verdict.is_ok();
        let detail = match &verdict {
            Ok(draws) => format!("{draws} draws replayed identically"),
            Err(violation) => violation.to_string(),
        };
        crate::assert_always!(
            matched,
            "determinism canary: replay matched the recorded draw sequence",
            { "seed" => seed, "verdict" => detail }
        );
        let failure = if matched {
            replay_failure
        } else {
            Some("determinism canary: the replay diverged".to_string())
        };
        if let Some(reason) = failure {
            state.fail_current_run(&reason);
        }
    }

    /// Run the frontier exploration loop for this seed: hand the root run's
    /// discovery journal to the controller, then execute exploration jobs
    /// through the bounded worker pool. A worker (or the controller itself
    /// with `workers == 0`) replays a job's recipe via RNG breakpoints, runs
    /// one full orchestration, and reports failure; only the controller
    /// decides what to explore next.
    #[cfg(feature = "exploration")]
    fn run_exploration_phase(
        &mut self,
        state: &mut RunState,
        obs_handle: &SimulationLayerHandle,
        seed: u64,
        iteration_count: usize,
        root_failed: bool,
    ) {
        let Some(mut explorer) = state.explorer.take() else {
            return;
        };
        explorer.observe_root_run(root_failed);
        explorer.explore(|job| {
            self.reset_per_iteration_state(seed, obs_handle);
            // Keep the shared assertion region intact across exploration runs:
            // the discovery latches ARE the cumulative novelty. Without this,
            // SimWorld::create would zero the region and every run would
            // "re-discover" everything.
            crate::chaos::assertions::skip_next_assertion_reset();
            self.pending_replay = Some(job.recipe.clone());
            let (outcome, _start) =
                self.run_orchestrator_for_iteration(state, obs_handle, seed, iteration_count);
            match outcome {
                Ok(output) => {
                    let failed = Self::run_failed(&output);
                    // Hand workloads back so the next in-process job
                    // (workers == 0) starts from a consistent builder. In a
                    // forked worker this mutates the copy-on-write copy only.
                    self.return_entries(state, output.workloads);
                    failed
                }
                Err(_) => true,
            }
        });
        if explorer.seed_stats().bug_found > 0 {
            state.fail_current_run("exploration found a failing timeline");
        }
        state.explorer = Some(explorer);
    }

    /// Timeline replay: stage the recipe so the orchestrator installs its
    /// breakpoints once the `SimWorld`'s RNG reset has happened.
    fn stage_replay_recipe(&mut self) {
        if let Some(recipe) = &self.replay_recipe {
            self.pending_replay = Some(recipe.clone());
        }
    }

    /// Whether a completed run failed: a workload error or an `always`
    /// violation.
    #[cfg(feature = "exploration")]
    fn run_failed(output: &OrchestrateOutput<P>) -> bool {
        output.results.iter().any(std::result::Result::is_err)
            || crate::chaos::has_always_violations()
    }

    /// Run all per-iteration setup steps before the orchestrator starts:
    /// prepare-next-seed, user hooks, reset state.
    pub(super) fn prepare_iteration(
        &mut self,
        obs_handle: &SimulationLayerHandle,
        seed: u64,
        iteration_count: usize,
    ) {
        // Preserve assertion data across iterations so the final report
        // reflects all seeds, not just the last one. Under exploration this
        // also keeps the discovery latches: novelty is cumulative, so later
        // seeds only get exploration effort for genuinely new discoveries.
        // The slots of declared sites were made before the first seed, and
        // must survive its reset too.
        if iteration_count > 1 || !self.declared_site_modules.is_empty() {
            crate::chaos::assertions::skip_next_assertion_reset();
        }

        // The canary records from the first draw of the iteration (the swarm
        // subsets and process-group counts included) so the replay is held to
        // the whole run, not just the orchestrated part.
        if self.check_determinism {
            crate::sim::begin_determinism_record();
        }
        self.reset_per_iteration_state(seed, obs_handle);

        self.stage_replay_recipe();
    }

    /// Resolve workload entries, build the per-iteration sim/fault-injectors,
    /// and drive the orchestrator. Stashes `return_map` in `state` for the
    /// subsequent result-handling step. Returns the orchestration outcome and
    /// the wall-clock start time of the orchestrator call (used for slow-seed
    /// logging).
    fn run_orchestrator_for_iteration(
        &mut self,
        state: &mut RunState,
        obs_handle: &SimulationLayerHandle,
        seed: u64,
        iteration_count: usize,
    ) -> (OrchestrationOutcome<P>, Instant) {
        let return_map = &mut state.pending_return_map;
        let inputs = self.orchestrator_inputs(return_map, obs_handle, seed, iteration_count);
        let start_time = Instant::now();
        let outcome = Self::run_orchestrator_blocking(inputs);
        (outcome, start_time)
    }

    /// Resolve workload entries and build the per-iteration sim and fault
    /// injectors: everything the orchestrator of one iteration needs. Stores
    /// the workloads' `return_map` in `return_map`.
    pub(super) fn orchestrator_inputs(
        &mut self,
        return_map: &mut Vec<Option<usize>>,
        obs_handle: &SimulationLayerHandle,
        seed: u64,
        iteration_count: usize,
    ) -> RunOrchestratorInputs<'static, P> {
        let ResolvedEntries {
            workloads,
            client_info,
            return_map: resolved_map,
        } = self.resolve_entries();
        *return_map = resolved_map;

        let workload_info: Vec<(String, String)> = workloads
            .iter()
            .enumerate()
            .map(|(i, w)| (w.name().to_string(), format!("10.0.0.{}", i + 1)))
            .collect();

        // The seed plan draws before the groups resolve, on the same
        // configuration stream: a count it sets replaces that group's draw.
        let mut plan = super::SeedPlan::default();
        if let Some(hook) = &self.seed_plan {
            hook(&mut plan);
        }
        let process_config = Self::resolve_process_config(&self.process_entries, &plan);

        let mut sim = self.build_sim_for_iteration(seed);
        // `SimWorld` construction reset and reseeded the stream, so the run's
        // counted draws start here. The workload operation-alphabet swarm mask
        // is its first four draws (a fixed footprint at a fixed position);
        // without `.swarm_operations()` the reset left no mask and workloads
        // see the full alphabet.
        if self.swarm_operations {
            crate::sim::draw_swarm_op_mask();
        }
        // Exploration replay: this is the earliest point where breakpoints
        // survive until the run, and the recorded anchors count from here.
        if let Some(breakpoints) = self.pending_replay.take() {
            crate::sim::set_rng_breakpoints(breakpoints);
        }
        // Hand the engine the resolved topology as plain data so locality-aware
        // network faults and distance-based latency can see it. Empty (and thus
        // inert) for plain `.processes()` runs.
        if let Some(config) = &process_config {
            sim.set_localities(config.machine_registry.locality_map());
        }
        let (attritions, outages) = self.regimes_for_seed(&plan, process_config.as_ref());
        let (fault_injectors, later_windows) =
            self.fault_injectors_for_seed(&sim, &attritions, &outages);
        RunOrchestratorInputs {
            seed,
            metrics_factory: self.metrics_factory.clone(),
            iteration_count,
            workloads,
            workload_info,
            client_info,
            process_config,
            sim,
            fault_injectors,
            later_windows,
            chaos_duration: self.chaos_duration,
            chaos_until_run_ends: self.chaos_end == super::builder::ChaosEnd::WithRun,
            obs_handle: obs_handle.clone(),
            run_time_budget: self.run_time_budget,
            max_spawns: self.max_spawns,
            seed_values: plan
                .values()
                .map(|(key, value)| (key.to_string(), value))
                .collect(),
            providers: Arc::clone(&self.providers),
        }
    }

    /// Run all per-iteration cleanup steps after the orchestrator finished:
    /// accumulate exploration stats, run the convergence scan, reset buggify.
    fn finish_iteration(&self, state: &mut RunState, seed: u64, iteration_count: usize) {
        #[cfg(feature = "exploration")]
        if self.exploration_config.is_some() {
            state
                .exploration_totals
                .accumulate(state.explorer.as_ref(), seed);
        }

        let needs_assertion_scan = matches!(
            self.iteration_control,
            IterationControl::UntilCoverageStable { .. }
        );
        let mut all_sometimes_count = 0;
        if needs_assertion_scan || self.corpus_file.is_some() {
            all_sometimes_count = Self::scan_assertion_slots(&mut state.reached_sometimes);
            let progress = (
                crate::chaos::exploration_glue::code_coverage_edges(
                    self.exploration_config.is_some(),
                )
                .unwrap_or_default(),
                state.reached_sometimes.len(),
            );
            if grew(state.corpus_progress, progress) {
                state.corpus_seeds.push(seed);
            }
            state.corpus_progress = progress;
        }
        if needs_assertion_scan {
            state.converged = Self::check_convergence_or_plateau(ConvergenceState {
                iteration_control: &self.iteration_control,
                iteration_count,
                reached_sometimes: &state.reached_sometimes,
                all_sometimes_count,
                exploration_active: self.exploration_config.is_some(),
                prev_signal: &mut state.prev_signal,
                plateau_count: &mut state.plateau_count,
                saturation: &mut state.saturation,
                already_converged: state.converged,
            });
        }

        crate::chaos::buggify_reset();
    }

    /// Drain shared-memory state, free it, then build the final report.
    fn build_final_report(
        runs: Vec<SeedRun>,
        iteration_control: &IterationControl,
        inputs: FinalReportInputs,
    ) -> SimulationReport {
        let FinalReportInputs {
            reach,
            run_id,
            jobs,
            elapsed,
            converged,
            deadlocked,
            budget_spent,
            corpus_seeds,
            saturation,
            exploration,
        } = inputs;

        // 1. Read assertion + bucket data (freed by cleanup/cleanup_assertions).
        let assertion_results = crate::chaos::assertion_results();
        let (assertion_violations, coverage_violations) =
            crate::chaos::validate_assertion_contracts();
        let dropped_assertion_allocations = moonpool_assertions::assertion_dropped_allocations();
        let raw_assertion_slots = moonpool_assertions::assertion_read_all();
        let raw_each_buckets = moonpool_assertions::each_bucket_read_all();

        // 2. Now safe to free the assertion region. The explorer's own shared
        // memory (worker slots, sancov buffers) was freed when the controller
        // was dropped in `run()`.
        crate::chaos::exploration_glue::cleanup_assertion_region();

        let seeds_by_site: SeedsBySite = reach
            .sites
            .iter()
            .map(|(message, seeds)| (moonpool_assertions::msg_hash(message), *seeds))
            .collect();
        let assertion_details = build_assertion_details(&raw_assertion_slots, &seeds_by_site);
        let bucket_summaries = build_bucket_summaries(&raw_each_buckets, &seeds_by_site);

        // Detect saturation timeout: the cap was hit without saturating. A
        // deadlock stopped the run before the cap, which is not a timeout.
        let convergence_timeout = matches!(
            iteration_control,
            IterationControl::UntilCoverageStable { .. }
        ) && !converged
            && !deadlocked
            && !budget_spent;

        crate::chaos::buggify_reset();

        generate_report(
            runs,
            GenerateReportInputs {
                run_id,
                jobs,
                elapsed,
                assertion_results,
                assertion_violations,
                dropped_assertion_allocations,
                coverage_violations,
                exploration,
                assertion_details,
                bucket_summaries,
                reach,
                convergence_timeout,
                wall_clock_budget_spent: budget_spent,
                corpus_seeds,
                saturation,
            },
        )
    }
}

/// Whether coverage grew from `before` to `after`: more code edges, or more
/// reached assertions. Both counts never shrink within a run.
fn grew(before: (usize, usize), after: (usize, usize)) -> bool {
    after.0 > before.0 || after.1 > before.1
}

/// Parse a corpus file: one decimal seed per line; empty lines and lines
/// that start with `#` are skipped. A line that is not a seed is logged and
/// skipped.
fn parse_corpus(text: &str) -> Vec<u64> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| match line.parse::<u64>() {
            Ok(seed) => Some(seed),
            Err(error) => {
                tracing::warn!(line, %error, "corpus: skipped a line that is not a seed");
                None
            }
        })
        .collect()
}

/// Render a corpus file that [`parse_corpus`] reads back.
fn render_corpus(seeds: &[u64]) -> String {
    let mut text = String::from(
        "# moonpool seed corpus: the seeds that grew coverage, and the corpus seeds not replayed yet.\n",
    );
    for seed in seeds {
        text.push_str(&seed.to_string());
        text.push('\n');
    }
    text
}

/// The next corpus: each loaded seed that this run did not replay, or that
/// grew coverage again, in file order; then the other seeds of this run that
/// grew coverage, in run order. A loaded seed drops out only when this run
/// replayed it and it added nothing.
fn merge_corpus(loaded: &[u64], replayed: &[u64], grew: &[u64]) -> Vec<u64> {
    let mut next: Vec<u64> = loaded
        .iter()
        .copied()
        .filter(|seed| grew.contains(seed) || !replayed.contains(seed))
        .collect();
    for &seed in grew {
        if !next.contains(&seed) {
            next.push(seed);
        }
    }
    next
}

/// Replace the file at `path` with `text` through a temporary file and a
/// rename, so that an interrupted write never leaves a partial file.
fn write_atomically(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}", std::process::id()));
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

impl<P: ProviderBundle> SimulationBuilder<P> {
    /// Append the seeds of the corpus file, if any, after the pinned seeds.
    /// Returns the seeds read from the file.
    fn load_corpus(&mut self) -> Vec<u64> {
        let Some(path) = &self.corpus_file else {
            return Vec::new();
        };
        if self.replay_recipe.is_some() {
            return Vec::new();
        }
        let seeds = match std::fs::read_to_string(path) {
            Ok(text) => parse_corpus(&text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "corpus: cannot read the file");
                Vec::new()
            }
        };
        tracing::info!(path = %path.display(), seeds = seeds.len(), "corpus: loaded");
        for &seed in &seeds {
            if !self.seeds.contains(&seed) {
                self.seeds.push(seed);
            }
        }
        seeds
    }

    /// Write the next corpus ([`merge_corpus`]) to the corpus file, if any.
    fn store_corpus(&self, loaded: &[u64], replayed: &[u64], grew: &[u64]) {
        let Some(path) = &self.corpus_file else {
            return;
        };
        if self.replay_recipe.is_some() {
            return;
        }
        let seeds = merge_corpus(loaded, replayed, grew);
        match write_atomically(path, &render_corpus(&seeds)) {
            Ok(()) => {
                tracing::info!(path = %path.display(), seeds = seeds.len(), "corpus: written");
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "corpus: cannot write the file");
            }
        }
    }
}

/// How many seeds reached each site, by the hash of its message.
type SeedsBySite = std::collections::BTreeMap<u64, u64>;

/// Build [`AssertionDetail`] vec from raw assertion slot snapshots.
fn build_assertion_details(
    slots: &[moonpool_assertions::AssertionSlotSnapshot],
    seeds_by_site: &SeedsBySite,
) -> Vec<super::report::AssertionDetail> {
    use super::report::{AssertionDetail, AssertionStatus};
    use moonpool_assertions::AssertKind;

    slots
        .iter()
        .zip(crate::chaos::assertions::slot_names(slots))
        .filter_map(|(slot, name)| {
            let kind = AssertKind::from_u8(slot.kind)?;
            let total = slot.pass_count.saturating_add(slot.fail_count);

            // Skip unvisited assertions
            if total == 0 && slot.frontier == 0 {
                return None;
            }

            let status = match kind {
                AssertKind::Always
                | AssertKind::AlwaysOrUnreachable
                | AssertKind::NumericAlways => {
                    if slot.fail_count > 0 {
                        AssertionStatus::Fail
                    } else {
                        AssertionStatus::Pass
                    }
                }
                AssertKind::Sometimes | AssertKind::NumericSometimes | AssertKind::Reachable => {
                    if slot.pass_count > 0 {
                        AssertionStatus::Pass
                    } else {
                        AssertionStatus::Miss
                    }
                }
                AssertKind::Unreachable => {
                    if slot.pass_count > 0 {
                        AssertionStatus::Fail
                    } else {
                        AssertionStatus::Pass
                    }
                }
                AssertKind::BooleanSometimesAll => {
                    if slot.frontier_target > 0 && slot.frontier >= slot.frontier_target {
                        AssertionStatus::Pass
                    } else {
                        AssertionStatus::Miss
                    }
                }
            };

            Some(AssertionDetail {
                msg: name,
                msg_hash: slot.msg_hash,
                kind,
                pass_count: slot.pass_count,
                fail_count: slot.fail_count,
                watermark: slot.watermark,
                frontier: slot.frontier,
                frontier_target: slot.frontier_target,
                combinations_seen: slot.combinations_seen,
                status,
                seeds_reached: seeds_by_site
                    .get(&slot.msg_hash)
                    .copied()
                    .unwrap_or_default(),
            })
        })
        .collect()
}

/// Build [`BucketSiteSummary`] vec by grouping [`EachBucket`]s by site message.
fn build_bucket_summaries(
    buckets: &[moonpool_assertions::EachBucket],
    seeds_by_site: &SeedsBySite,
) -> Vec<super::report::BucketSiteSummary> {
    use super::report::BucketSiteSummary;
    use std::collections::BTreeMap;

    let mut sites: BTreeMap<u64, BucketSiteSummary> = BTreeMap::new();

    for bucket in buckets {
        let entry = sites
            .entry(bucket.site_hash)
            .or_insert_with(|| BucketSiteSummary {
                msg: bucket.msg_str().to_string(),
                site_hash: bucket.site_hash,
                buckets_discovered: 0,
                total_hits: 0,
                seeds_reached: seeds_by_site
                    .get(&bucket.site_hash)
                    .copied()
                    .unwrap_or_default(),
            });

        entry.buckets_discovered += 1;
        entry.total_hits += u64::from(bucket.pass_count);
    }

    // The stored text is cut to 31 bytes: two sites can show the same text.
    let mut uses: BTreeMap<String, usize> = BTreeMap::new();
    for summary in sites.values() {
        *uses.entry(summary.msg.clone()).or_default() += 1;
    }
    let mut summaries: Vec<_> = sites
        .into_iter()
        .map(|(site_hash, mut summary)| {
            if uses[&summary.msg] > 1 {
                summary.msg = format!("{} #{:08x}", summary.msg, site_hash & 0xffff_ffff);
            }
            summary
        })
        .collect();
    summaries.sort_by_key(|s| std::cmp::Reverse(s.total_hits));
    summaries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sometimes_all_is_a_miss_until_the_full_frontier_is_reached() {
        let partial = moonpool_assertions::AssertionSlotSnapshot {
            msg: "cluster ready".to_string(),
            msg_hash: moonpool_assertions::msg_hash("cluster ready"),
            kind: moonpool_assertions::AssertKind::BooleanSometimesAll as u8,
            must_hit: 1,
            pass_count: 4,
            fail_count: 0,
            watermark: 0,
            combinations_seen: 3,
            frontier: 2,
            frontier_target: 3,
            conflicted: false,
        };

        let details = build_assertion_details(std::slice::from_ref(&partial), &SeedsBySite::new());
        assert_eq!(
            details[0].status,
            crate::runner::report::AssertionStatus::Miss
        );
        assert_eq!(details[0].frontier_target, 3);
        assert_eq!(details[0].combinations_seen, 3);

        let complete = moonpool_assertions::AssertionSlotSnapshot {
            frontier: 3,
            ..partial
        };
        let details = build_assertion_details(&[complete], &SeedsBySite::new());
        assert_eq!(
            details[0].status,
            crate::runner::report::AssertionStatus::Pass
        );
    }
}

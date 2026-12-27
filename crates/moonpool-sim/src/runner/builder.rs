//! Simulation builder pattern for configuring and running experiments.
//!
//! This module provides the main `SimulationBuilder` type for setting up
//! and executing simulation experiments.

use std::sync::Arc;
use std::time::Duration;

use tracing::instrument;

use crate::SimProviders;
use crate::SimulationError;
use crate::observability::{Invariant, TraceQuery};
use crate::runner::context::{ProviderBundle, ProviderEnv, ProviderFactory};
use crate::runner::fault_injector::FaultInjector;
use crate::runner::locality::LocalityConfig;
use crate::runner::process::{Attrition, Process};
use crate::runner::tags::TagDistribution;
use crate::runner::workload::Workload;

use super::app_metrics::SourceFactory;
pub use super::config::{Chaos, ChaosMode, IterationControl, ProcessCount, WorkloadCount};
use moonpool_core::metrics::MetricsSource;

/// Client identity information for a single workload instance.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WorkloadClientInfo {
    /// The resolved client ID for this instance.
    pub(crate) client_id: usize,
    /// Total number of workload instances sharing this builder entry.
    pub(crate) client_count: usize,
}

/// Internal storage for one process group in the builder: a `.processes()` or
/// `.cluster()` registration.
pub(crate) struct ProcessEntry<P: ProviderBundle> {
    pub(crate) count: ProcessCount,
    pub(crate) factory: Arc<dyn Fn() -> Box<dyn Process<P>>>,
    pub(crate) tags: TagDistribution,
    /// The group's name: its process type's [`Process::name`].
    pub(crate) name: String,
    /// Failure-domain topology. When `Some`, it determines the process count
    /// (sampled per seed) and `count` is ignored.
    pub(crate) locality: Option<LocalityConfig>,
    /// Who gives the group's rule, and the fault kinds it takes
    /// ([`SimulationBuilder::faults`], [`SimulationBuilder::only`]).
    pub(crate) faults: crate::runner::shard::GroupConfig,
}

impl<P: ProviderBundle> ProcessEntry<P> {
    /// Resolve this group's process count for the current seed, drawing from
    /// the sim RNG (already seeded) when the count or topology is a range.
    pub(super) fn resolve_shape(&self) -> (usize, Option<Vec<crate::LocalityInfo>>) {
        // When a topology is configured it owns the process count (sampled per
        // seed); otherwise fall back to the flat `.processes()` count.
        let localities = self.locality.as_ref().map(LocalityConfig::resolve_topology);
        let count = localities
            .as_ref()
            .map_or_else(|| self.count.resolve(), Vec::len);
        (count, localities)
    }
}

/// The IP of process `index` (0-based) in process group `group` (0-based).
///
/// Every group owns its own `/24`: the first group registered is
/// `10.0.1.{1..=N}`, the second `10.0.2.{1..=N}`, and so on, so a group's
/// members are contiguous and a single-group builder keeps its historical
/// addresses. Workloads live on `10.0.0.x`.
pub(super) fn process_ip(group: usize, index: usize) -> String {
    assert!(
        group < 255,
        "at most 255 process groups fit the 10.0.{{group}}.x address plan (got group #{group})"
    );
    assert!(
        index < 255,
        "at most 255 processes per group fit the 10.0.{{group}}.x address plan (got index {index})"
    );
    format!("10.0.{}.{}", group + 1, index + 1)
}

/// Internal storage for workload entries in the builder.
pub(super) enum WorkloadEntry<P: ProviderBundle> {
    /// Single instance, reused across iterations (from `.workload()`).
    Instance(Option<Box<dyn Workload<P>>>),
    /// Factory-based, fresh instances per iteration (from `.workloads()`).
    Factory {
        count: WorkloadCount,
        factory: Box<dyn Fn(usize) -> Box<dyn Workload<P>>>,
    },
}

/// Whether a run stores trace events in its timeline (see
/// [`SimulationBuilder::capture_timeline`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TimelineCapture {
    /// Events are stored (the default).
    On,
    /// Events are dropped at the layer.
    Off,
}

/// Configures and runs a campaign of simulation seeds.
///
/// A builder collects four kinds of settings, then [`run`](Self::run)
/// executes one iteration per seed and returns a
/// [`SimulationReport`](crate::SimulationReport):
///
/// | Settings | Methods |
/// |----------|---------|
/// | The system under test | [`processes`](Self::processes), [`cluster`](Self::cluster), [`tags`](Self::tags) |
/// | The test driver | [`workload_factory`](Self::workload_factory), [`workloads`](Self::workloads), [`workload`](Self::workload) |
/// | Chaos | [`enable_chaos`](Self::enable_chaos), [`chaos_duration`](Self::chaos_duration), [`fault_factory`](Self::fault_factory), [`network_fault_mask`](Self::network_fault_mask), [`storage_fault_mask`](Self::storage_fault_mask), [`faults`](Self::faults), [`only`](Self::only), [`swarm_operations`](Self::swarm_operations), [`buggify_activation`](Self::buggify_activation) |
/// | Deployment shape | [`link_latency`](Self::link_latency), [`tcp_send_window_bytes`](Self::tcp_send_window_bytes), [`accept_backlog_capacity`](Self::accept_backlog_capacity), [`udp_receive_buffer_bytes`](Self::udp_receive_buffer_bytes), [`max_spawns`](Self::max_spawns) |
/// | Checks and observation | [`invariant`](Self::invariant), [`invariant_fn`](Self::invariant_fn), [`trace_level`](Self::trace_level), [`capture_timeline`](Self::capture_timeline), [`metrics_factory`](Self::metrics_factory), [`check_determinism`](Self::check_determinism) |
/// | Seeds and stopping | [`until_coverage_stable`](Self::until_coverage_stable), [`set_iterations`](Self::set_iterations), [`set_debug_seeds`](Self::set_debug_seeds), [`replay_timeline`](Self::replay_timeline), [`run_time_budget`](Self::run_time_budget), [`wall_clock_budget`](Self::wall_clock_budget), [`corpus_file`](Self::corpus_file), `enable_exploration` (feature `exploration`) |
///
/// The crate-level documentation has a complete example.
pub struct SimulationBuilder<P: ProviderBundle = SimProviders> {
    pub(super) iteration_control: IterationControl,
    pub(super) entries: Vec<WorkloadEntry<P>>,
    /// Server-process groups in registration order; each gets its own IP range.
    pub(super) process_entries: Vec<ProcessEntry<P>>,
    /// Built-in attrition regimes, one injector each, with their per-seed
    /// sampling mode.
    pub(super) attritions: Vec<(Attrition, ChaosMode)>,
    /// Correlated group outages, one injector each, with their per-seed
    /// sampling mode.
    pub(super) outages: Vec<(crate::runner::outage::Outage, ChaosMode)>,
    /// The CPU model's per-seed sampling mode, when enabled.
    pub(super) cpu_chaos: Option<ChaosMode>,
    pub(super) clock_chaos: Option<ChaosMode>,
    /// Gray-failure regimes, one injector each, with their per-seed sampling
    /// mode.
    pub(super) gray_failures: Vec<(crate::runner::gray_failure::GrayFailure, ChaosMode)>,
    pub(super) pauses: Vec<(crate::runner::pause::Pause, ChaosMode)>,
    /// Group names a workload spawns later with
    /// [`Deployment::spawn_group`](crate::Deployment::spawn_group), declared
    /// so a gray failure or an outage may name them.
    pub(super) spawnable_groups: Vec<String>,
    pub(super) seeds: Vec<u64>,
    /// Module-path prefixes whose declared assertion sites get their slots
    /// before the first seed.
    pub(super) declared_site_modules: Vec<String>,
    /// Messages of declared sites that are not required.
    pub(super) exempt_declared_sites: Vec<String>,
    /// The base seed every drawn iteration seed derives from; `None` draws
    /// one from the wall clock.
    pub(super) base_seed: Option<u64>,
    pub(super) network_chaos: Option<ChaosMode>,
    pub(super) storage_chaos: Option<ChaosMode>,
    /// Deterministic allow-mask applied after each per-seed network profile.
    pub(super) network_fault_mask: crate::NetworkFaultMask,
    /// Storage fault families retained after the storage profile is sampled.
    pub(super) storage_fault_mask: crate::StorageFaultMask,
    /// Edits of each sampled network chaos profile, in call order.
    pub(super) network_tunes: Vec<NetworkTune>,
    /// Edits of each sampled storage profile, in call order.
    pub(super) storage_tunes: Vec<StorageTune>,
    /// Distance-based link latency, applied to every iteration's network config.
    pub(super) link_latency: Option<crate::network::LinkLatencyConfig>,
    /// End-to-end byte window per stream direction, applied to every
    /// iteration's network config; `None` keeps the default.
    pub(super) tcp_send_window_bytes: Option<usize>,
    /// Maximum unaccepted connections per listener; `None` keeps the default.
    pub(super) accept_backlog_capacity: Option<usize>,
    /// Receive buffer of each UDP socket; `None` keeps the default.
    pub(super) udp_receive_buffer_bytes: Option<usize>,
    /// Buggify-driven knob value-perturbation, enabled via [`Chaos::BuggifyKnobs`].
    /// Internal flag (not a public builder method) so the opt-in stays inside the
    /// `enable_chaos`/`Chaos` model.
    pub(super) buggify_knobs: bool,
    /// The chance that a buggify site is active in a seed
    /// ([`Self::buggify_activation`]).
    pub(super) buggify_activation: f64,
    pub(super) swarm_operations: bool,
    /// Run every seed twice and fail it when the second run's draw
    /// fingerprints differ from the first's (see
    /// [`SimulationBuilder::check_determinism`]).
    pub(super) check_determinism: bool,
    /// The trace floor for the run's subscriber and timeline (see
    /// [`SimulationBuilder::trace_level`]). `INFO` by default.
    pub(super) trace_level: tracing::level_filters::LevelFilter,
    /// Whether trace events are stored in the timeline (see
    /// [`SimulationBuilder::capture_timeline`]). On by default.
    pub(super) timeline: TimelineCapture,
    pub(super) invariants: Vec<Box<dyn Invariant + Send>>,
    /// Factories that build a fresh fault injector for every root and explored
    /// timeline, mirroring `workload_factory`.
    pub(super) fault_factories: Vec<Box<dyn Fn() -> Box<dyn FaultInjector> + 'static>>,
    /// Builds one application-metrics source per node IP, rebuilt each
    /// iteration so counters start from zero on every seed.
    pub(super) metrics_factory: Option<SourceFactory>,
    /// Metric queries the runner evaluates against every successful seed.
    pub(super) chaos_duration: Option<Duration>,
    /// When the chaos phase ends ([`Self::chaos_until_run_ends`]).
    pub(super) chaos_end: ChaosEnd,
    /// Several chaos windows per run, with quiet gaps between them
    /// ([`Self::chaos_rounds`]).
    pub(super) chaos_rounds: Option<ChaosRounds>,
    pub(super) exploration_config: Option<crate::chaos::exploration_glue::ExplorationConfig>,
    /// Keep every explored timeline in the report
    /// ([`Self::record_exploration_tree`]).
    #[cfg(feature = "exploration")]
    pub(super) exploration_tree: ExplorationTree,
    /// Replay breakpoints staged for the next orchestration run. Installed
    /// *after* `SimWorld` construction (whose RNG reset would clear them);
    /// set by the exploration phase before executing a job.
    pub(super) pending_replay: Option<Vec<(u64, u64)>>,
    /// Recipe installed for every iteration (set by [`Self::replay_timeline`]).
    pub(super) replay_recipe: Option<Vec<(u64, u64)>>,
    pub(super) run_time_budget: Duration,
    /// Wall-clock length of the whole campaign ([`Self::wall_clock_budget`]).
    pub(super) wall_clock_budget: Option<Duration>,
    /// Seed corpus read before the first seed and written after the last
    /// ([`Self::corpus_file`]).
    pub(super) corpus_file: Option<std::path::PathBuf>,
    /// How many processes the workloads may spawn per run.
    pub(super) max_spawns: usize,
    /// The hook that draws each seed's plan ([`Self::seed_plan`]).
    pub(super) seed_plan: Option<crate::runner::seed_plan::SeedPlanHook>,
    /// Builds each process boot's and each workload's providers bundle.
    pub(super) providers: Arc<ProviderFactory<P>>,
}

/// The default [`SimulationBuilder::buggify_activation`]: a site is active
/// on half the seeds.
pub const DEFAULT_BUGGIFY_ACTIVATION: f64 = 0.5;

/// The default [`SimulationBuilder::max_spawns`] cap.
pub const DEFAULT_MAX_SPAWNS: usize = 16;

impl Default for SimulationBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl SimulationBuilder {
    /// Create a builder with no processes, no workloads and no chaos.
    ///
    /// Defaults:
    ///
    /// - stop rule: [`until_coverage_stable(10, 1000)`](Self::until_coverage_stable);
    /// - seeds: drawn by the runner (pin them with
    ///   [`set_debug_seeds`](Self::set_debug_seeds));
    /// - chaos: every surface off, both fault masks retain every family;
    /// - trace floor: `INFO`;
    /// - [`run_time_budget`](Self::run_time_budget): one simulated hour;
    /// - [`max_spawns`](Self::max_spawns): 16 processes per run;
    /// - providers: [`SimProviders`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_providers(SimProviders::from_env)
    }
}

impl<P: ProviderBundle> SimulationBuilder<P> {
    /// Create a builder like [`new`](SimulationBuilder::new), whose
    /// processes and workloads get the bundle `factory` builds instead of
    /// [`SimProviders`]: once per process boot, once per workload per
    /// iteration (its `setup()`, `run()` and `check()` share the bundle).
    ///
    /// Build the bundle on top of the simulation the [`ProviderEnv`]
    /// describes, with [`SimProviders::from_env`] for the simulated
    /// providers. A provider that bypasses the [`ProviderEnv`] escapes
    /// determinism and the faults.
    #[must_use]
    pub fn with_providers(factory: impl Fn(&ProviderEnv) -> P + 'static) -> Self {
        Self {
            providers: Arc::new(factory),
            iteration_control: IterationControl::UntilCoverageStable {
                plateau_seeds: 10,
                max_iterations: 1000,
            },
            entries: Vec::new(),
            process_entries: Vec::new(),
            attritions: Vec::new(),
            outages: Vec::new(),
            cpu_chaos: None,
            clock_chaos: None,
            gray_failures: Vec::new(),
            pauses: Vec::new(),
            spawnable_groups: Vec::new(),
            seeds: Vec::new(),
            declared_site_modules: Vec::new(),
            exempt_declared_sites: Vec::new(),
            base_seed: None,
            network_chaos: None,
            storage_chaos: None,
            network_fault_mask: crate::NetworkFaultMask::all(),
            storage_fault_mask: crate::StorageFaultMask::all(),
            network_tunes: Vec::new(),
            storage_tunes: Vec::new(),
            link_latency: None,
            tcp_send_window_bytes: None,
            accept_backlog_capacity: None,
            udp_receive_buffer_bytes: None,
            buggify_knobs: false,
            buggify_activation: DEFAULT_BUGGIFY_ACTIVATION,
            swarm_operations: false,
            check_determinism: false,
            trace_level: tracing::level_filters::LevelFilter::INFO,
            timeline: TimelineCapture::On,
            invariants: Vec::new(),
            fault_factories: Vec::new(),
            metrics_factory: None,
            chaos_duration: None,
            chaos_end: ChaosEnd::AtDuration,
            chaos_rounds: None,
            exploration_config: None,
            #[cfg(feature = "exploration")]
            exploration_tree: ExplorationTree::Off,
            pending_replay: None,
            replay_recipe: None,
            run_time_budget: super::stall::DEFAULT_RUN_TIME_BUDGET,
            wall_clock_budget: None,
            corpus_file: None,
            max_spawns: DEFAULT_MAX_SPAWNS,
            seed_plan: None,
        }
    }

    /// Add a single workload instance to the simulation.
    ///
    /// The instance is reused across iterations: every seed calls its
    /// lifecycle methods on the same value, so state left in its fields
    /// carries over. It gets `client_id = 0` and `client_count = 1`.
    ///
    /// Exploration and [`check_determinism`](Self::check_determinism) reject
    /// this form, because a used trait object cannot be rebuilt with fresh
    /// state. Prefer [`Self::workload_factory`] or [`Self::workloads`].
    #[must_use]
    pub fn workload(mut self, w: impl Workload<P>) -> Self {
        self.entries
            .push(WorkloadEntry::Instance(Some(Box::new(w))));
        self
    }

    /// Add one workload reconstructed from a factory for every timeline.
    ///
    /// Unlike [`Self::workload`], this never reuses a previously-run workload
    /// value. Use this form for exploration so every root and continuation
    /// timeline starts with fresh test-driver state and captured bug recipes
    /// can be replayed from the same lifecycle boundary.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use async_trait::async_trait;
    /// # use moonpool_sim::{SimContext, SimulationBuilder, SimulationResult, Workload};
    /// #[derive(Default)]
    /// struct ClientWorkload {
    ///     requests_sent: u64,
    /// }
    ///
    /// #[async_trait]
    /// impl Workload for ClientWorkload {
    ///     fn name(&self) -> &str {
    ///         "client"
    ///     }
    ///     async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> {
    ///         self.requests_sent += 1;
    ///         Ok(())
    ///     }
    /// }
    ///
    /// // Every seed starts with `requests_sent == 0`.
    /// let _builder = SimulationBuilder::new()
    ///     .workload_factory(|| Box::new(ClientWorkload::default()));
    /// ```
    #[must_use]
    pub fn workload_factory(
        mut self,
        factory: impl Fn() -> Box<dyn Workload<P>> + 'static,
    ) -> Self {
        self.entries.push(WorkloadEntry::Factory {
            count: WorkloadCount::Fixed(1),
            factory: Box::new(move |_| factory()),
        });
        self
    }

    /// Add a group of server processes to the simulation.
    ///
    /// Processes represent the **system under test** — they can be killed and
    /// restarted (rebooted). A fresh instance is created from the factory on
    /// every boot.
    ///
    /// The `count` parameter accepts either a fixed `usize` or a
    /// `RangeInclusive<usize>` for seeded random count per iteration.
    ///
    /// # Process groups
    ///
    /// Each call registers one independent **group**, named after its process
    /// type ([`Process::name`]), with its own factory and its own per-seed
    /// count draw. Call it once per role of the system under test — acceptors
    /// and matchmakers, a primary tier and a spare pool — and each role's
    /// cluster size varies per seed independently of the others'. Groups draw
    /// their counts in registration order, so a seed replays the same shape.
    ///
    /// Every group owns its own IP range: the first group registered is
    /// `10.0.1.{1..=N}`, the second `10.0.2.{1..=N}`, and so on, so a group's
    /// members are contiguous. Inside the simulation,
    /// [`WorkloadTopology::ips_in_group`](crate::WorkloadTopology::ips_in_group)
    /// and [`FaultContext::ips_in_group`](crate::FaultContext::ips_in_group)
    /// answer the group by name, and a process's
    /// [`client_id`](crate::SimContext::client_id) /
    /// [`client_count`](crate::SimContext::client_count) are its index within
    /// and the size of its own group. [`Self::faults`] and [`Self::only`] say
    /// what the fault engine may do to the group.
    ///
    /// # Panics
    ///
    /// Panics when a group with the same process name was already registered:
    /// the name is the group's identity, so each role needs its own process
    /// type (or a distinct [`Process::name`]).
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use async_trait::async_trait;
    /// # use moonpool_sim::{Process, SimContext, SimulationResult};
    /// # struct Acceptor;
    /// # struct Matchmaker;
    /// # impl Acceptor { fn new() -> Self { Acceptor } }
    /// # impl Matchmaker { fn new() -> Self { Matchmaker } }
    /// # #[async_trait]
    /// # impl Process for Acceptor {
    /// #     fn name(&self) -> &str { "acceptor" }
    /// #     async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> { Ok(()) }
    /// # }
    /// # #[async_trait]
    /// # impl Process for Matchmaker {
    /// #     fn name(&self) -> &str { "matchmaker" }
    /// #     async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> { Ok(()) }
    /// # }
    /// use moonpool_sim::SimulationBuilder;
    ///
    /// // Three acceptors on every seed.
    /// let _fixed = SimulationBuilder::new().processes(3, || Box::new(Acceptor::new()));
    ///
    /// // Two roles: 3 to 5 acceptors on 10.0.1.x, 0 to 3 matchmakers on 10.0.2.x.
    /// let _two_roles = SimulationBuilder::new()
    ///     .processes(3..=5, || Box::new(Acceptor::new()))
    ///     .processes(0..=3, || Box::new(Matchmaker::new()));
    /// ```
    #[must_use]
    pub fn processes(
        self,
        count: impl Into<ProcessCount>,
        factory: impl Fn() -> Box<dyn Process<P>> + 'static,
    ) -> Self {
        self.register_group(count.into(), factory, None)
    }

    /// Push one process group, rejecting a duplicate group name.
    fn register_group(
        mut self,
        count: ProcessCount,
        factory: impl Fn() -> Box<dyn Process<P>> + 'static,
        locality: Option<LocalityConfig>,
    ) -> Self {
        let sample = factory();
        let name = sample.name().to_string();
        drop(sample);
        assert!(
            !self.process_entries.iter().any(|entry| entry.name == name),
            "process group {name:?} is already registered: each .processes() / .cluster() call \
             is one group, named after its process type, so give each role its own name"
        );
        self.process_entries.push(ProcessEntry {
            count,
            factory: Arc::new(factory),
            tags: TagDistribution::new(),
            name,
            locality,
            faults: crate::runner::shard::GroupConfig::default(),
        });
        self
    }

    /// Register a group of server processes laid out across a failure-domain
    /// topology.
    ///
    /// Unlike [`processes`](Self::processes), the [`LocalityConfig`] *is* the
    /// spawn spec: it determines the process count (sampled per seed), assigns
    /// each process a datacenter / zone / machine, and lets machine- and
    /// zone-scoped attrition reboot collocated processes together. Like
    /// `.processes()`, each call registers one independent group with its own
    /// IP range, and the two may be mixed on one builder.
    ///
    /// Tags ([`tags`](Self::tags)) remain orthogonal and may still be chained.
    ///
    /// # Panics
    ///
    /// Panics when a group with the same process name was already registered.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use async_trait::async_trait;
    /// # use moonpool_sim::{Process, SimContext, SimulationResult};
    /// # struct MyNode;
    /// # impl MyNode { fn new() -> Self { MyNode } }
    /// # #[async_trait]
    /// # impl Process for MyNode {
    /// #     fn name(&self) -> &str { "node" }
    /// #     async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> { Ok(()) }
    /// # }
    /// use moonpool_sim::{LocalityConfig, SimulationBuilder};
    ///
    /// // 1 to 3 datacenters x 3 zones x 3 machines x 1 process: 9 to 27
    /// // processes, the datacenter count drawn per seed.
    /// let _builder = SimulationBuilder::new()
    ///     .cluster(LocalityConfig::new(1..=3, 3, 3, 1), || Box::new(MyNode::new()));
    /// ```
    #[must_use]
    pub fn cluster(
        self,
        config: LocalityConfig,
        factory: impl Fn() -> Box<dyn Process<P>> + 'static,
    ) -> Self {
        // `count` is unused when locality is present; the topology decides it.
        self.register_group(ProcessCount::Fixed(0), factory, Some(config))
    }

    /// Give links a distance-dependent latency, resolved through the
    /// [`.cluster()`](Self::cluster) topology.
    ///
    /// Realism rather than chaos: a cross-datacenter hop stays slow even on a
    /// healthy seed. Each ordered IP pair samples its class distribution once at
    /// first contact and keeps it for the run. Pairs where either side has no
    /// locality (workload clients, plain `.processes()` runs) are unaffected.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use async_trait::async_trait;
    /// # use moonpool_sim::{Process, SimContext, SimulationResult};
    /// # struct MyNode;
    /// # impl MyNode { fn new() -> Self { MyNode } }
    /// # #[async_trait]
    /// # impl Process for MyNode {
    /// #     fn name(&self) -> &str { "node" }
    /// #     async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> { Ok(()) }
    /// # }
    /// use moonpool_sim::{LinkLatencyConfig, LocalityConfig, SimulationBuilder};
    ///
    /// let _builder = SimulationBuilder::new()
    ///     .cluster(LocalityConfig::new(2, 2, 2, 1), || Box::new(MyNode::new()))
    ///     .link_latency(LinkLatencyConfig::default());
    /// ```
    #[must_use]
    pub fn link_latency(mut self, config: crate::network::LinkLatencyConfig) -> Self {
        self.link_latency = Some(config);
        self
    }

    /// Set the end-to-end byte window of every stream direction (see
    /// [`NetworkConfiguration::tcp_send_window_bytes`](crate::NetworkConfiguration::tcp_send_window_bytes)).
    ///
    /// A small window makes a slow reader back its writer up early, which is
    /// how flow-control bugs (a server that keeps streaming into a client
    /// that stopped reading, a pipeline that deadlocks on its own replies)
    /// become reachable in a short run. Without it each stream draws a window
    /// that suits the speed of its link; the value here replaces that draw on
    /// every seed, also on a slow link.
    #[must_use]
    pub fn tcp_send_window_bytes(mut self, bytes: usize) -> Self {
        self.tcp_send_window_bytes = Some(bytes);
        self
    }

    /// Set the maximum unaccepted connections per listener for every seed, for
    /// TCP and for Unix sockets.
    ///
    /// A full listener backlog makes `connect()` wait until an `accept()`
    /// returns a connection, and `connect_unix()` fail with `WouldBlock`. This
    /// deployment-shape setting consumes no RNG draws. `capacity` must be
    /// greater than zero.
    #[must_use]
    #[instrument(skip(self))]
    pub fn accept_backlog_capacity(mut self, capacity: usize) -> Self {
        assert!(capacity > 0, "accept backlog capacity must be positive");
        self.accept_backlog_capacity = Some(capacity);
        self
    }

    /// Set the receive buffer of every UDP socket (see
    /// [`NetworkConfiguration::udp_receive_buffer_bytes`](crate::NetworkConfiguration::udp_receive_buffer_bytes)).
    ///
    /// A small buffer makes a burst overflow it, so that a slow reader loses
    /// datagrams in a short run. Deployment shape rather than chaos: applied
    /// verbatim on every seed and consumes no draws.
    #[must_use]
    pub fn udp_receive_buffer_bytes(mut self, bytes: usize) -> Self {
        self.udp_receive_buffer_bytes = Some(bytes);
        self
    }

    /// Retain only the selected network fault families in every per-seed
    /// Random or Swarm profile.
    ///
    /// The mask is applied after profile sampling and buggify knob
    /// perturbation, immediately before the [`SimWorld`](crate::SimWorld) is
    /// created. Applying it consumes no randomness, so configuration RNG draw
    /// order, exploration recipes, and replay remain unchanged. The default
    /// mask retains every family and is behaviorally inert.
    ///
    /// Use it for a family the harness cannot judge. A protocol without
    /// checksums, for example, cannot survive bit flips, so a bit flip there
    /// says nothing about its logic.
    ///
    /// # Example
    ///
    /// ```rust
    /// use moonpool_sim::{Chaos, ChaosMode, NetworkFault, NetworkFaultMask, SimulationBuilder};
    ///
    /// let _builder = SimulationBuilder::new()
    ///     .enable_chaos([Chaos::Network(ChaosMode::Swarm)])
    ///     .network_fault_mask(NetworkFaultMask::all().without(NetworkFault::BitFlip));
    /// ```
    #[must_use]
    pub fn network_fault_mask(mut self, mask: crate::NetworkFaultMask) -> Self {
        self.network_fault_mask = mask;
        self
    }

    /// Restrict the storage fault families a sampled storage profile keeps,
    /// the storage twin of [`network_fault_mask`](Self::network_fault_mask).
    ///
    /// Applied after profile sampling and buggify knob perturbation,
    /// immediately before the [`SimWorld`](crate::SimWorld) is created; it
    /// consumes no randomness, so draw order, exploration recipes and replay
    /// are unchanged. The default mask retains every family.
    ///
    /// # Example
    ///
    /// ```rust
    /// use moonpool_sim::{Chaos, ChaosMode, SimulationBuilder, StorageFault, StorageFaultMask};
    ///
    /// // A failed disk parks every operation forever; this harness cannot
    /// // tell that apart from a hang, so it masks the family.
    /// let _builder = SimulationBuilder::new()
    ///     .enable_chaos([Chaos::Storage(ChaosMode::Swarm)])
    ///     .storage_fault_mask(StorageFaultMask::all().without(StorageFault::DiskFailure));
    /// ```
    #[must_use]
    pub fn storage_fault_mask(mut self, mask: crate::StorageFaultMask) -> Self {
        self.storage_fault_mask = mask;
        self
    }

    /// Edit every sampled network chaos profile: `tune` runs after Random or
    /// Swarm sampling and the buggify knobs, and before the
    /// [`network_fault_mask`](Self::network_fault_mask). The runner draws
    /// nothing for it; `tune` must not draw randomness either, so the draw
    /// order, exploration recipes and replay do not change.
    /// Several calls run in call order. It runs only when
    /// [`Chaos::Network`] is enabled.
    ///
    /// Use it to reach a part of the fault space no profile samples, or to
    /// fit a range to the system: partitions longer than its timeouts,
    /// for example. A tune that sets a rate also overrides the swarm coin
    /// of that family; only a mask removes a family after it.
    ///
    /// # Example
    ///
    /// ```rust
    /// use std::time::Duration;
    /// use moonpool_sim::{Chaos, ChaosMode, SimulationBuilder};
    ///
    /// let _builder = SimulationBuilder::new()
    ///     .enable_chaos([Chaos::Network(ChaosMode::Swarm)])
    ///     .tune_network_chaos(|chaos| {
    ///         chaos.partition_duration = Duration::from_secs(10)..Duration::from_secs(40);
    ///     });
    /// ```
    #[must_use]
    pub fn tune_network_chaos(
        mut self,
        tune: impl Fn(&mut crate::ChaosConfiguration) + 'static,
    ) -> Self {
        self.network_tunes.push(Box::new(tune));
        self
    }

    /// Edit every sampled storage profile, the storage twin of
    /// [`tune_network_chaos`](Self::tune_network_chaos): after sampling and
    /// the buggify knobs, before the
    /// [`storage_fault_mask`](Self::storage_fault_mask); `tune` must not draw
    /// randomness. It
    /// runs only when [`Chaos::Storage`] is enabled.
    /// No profile samples shorn writes or barrier violations: this is how a
    /// campaign turns them on.
    ///
    /// # Example
    ///
    /// ```rust
    /// use moonpool_sim::{Chaos, ChaosMode, SimulationBuilder};
    ///
    /// let _builder = SimulationBuilder::new()
    ///     .enable_chaos([Chaos::Storage(ChaosMode::Random)])
    ///     .tune_storage_chaos(|storage| storage.shorn_write_probability = 0.05);
    /// ```
    #[must_use]
    pub fn tune_storage_chaos(
        mut self,
        tune: impl Fn(&mut crate::StorageConfiguration) + 'static,
    ) -> Self {
        self.storage_tunes.push(Box::new(tune));
        self
    }

    /// Attach tag distribution to the last `.processes()` / `.cluster()` call.
    ///
    /// Tags are distributed round-robin across that group's process instances
    /// (each group's round-robin starts over). Each tag dimension is
    /// distributed independently.
    ///
    /// # Errors
    ///
    /// Returns `SimulationError::InvalidState` if called without a preceding
    /// `.processes()` / `.cluster()` call.
    ///
    /// Inside the simulation, read tags with
    /// [`WorkloadTopology::my_tags`](crate::WorkloadTopology::my_tags) and
    /// [`WorkloadTopology::ips_tagged`](crate::WorkloadTopology::ips_tagged);
    /// target them with [`GrayVictims::tagged`](crate::GrayVictims::tagged).
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use async_trait::async_trait;
    /// # use moonpool_sim::{Process, SimContext, SimulationResult};
    /// # struct MyNode;
    /// # impl MyNode { fn new() -> Self { MyNode } }
    /// # #[async_trait]
    /// # impl Process for MyNode {
    /// #     fn name(&self) -> &str { "node" }
    /// #     async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> { Ok(()) }
    /// # }
    /// use moonpool_sim::SimulationBuilder;
    ///
    /// // 5 processes: dc cycles east/west/eu, rack cycles r1/r2.
    /// let _builder = SimulationBuilder::new()
    ///     .processes(5, || Box::new(MyNode::new()))
    ///     .tags(&[("dc", &["east", "west", "eu"]), ("rack", &["r1", "r2"])])
    ///     .expect("tags follow a process group");
    /// ```
    pub fn tags(mut self, dimensions: &[(&str, &[&str])]) -> Result<Self, SimulationError> {
        let entry = self.process_entries.last_mut().ok_or_else(|| {
            SimulationError::InvalidState("tags() must be called after processes()".into())
        })?;
        for (key, values) in dimensions {
            entry.tags.add(key, values);
        }
        Ok(self)
    }

    /// Add multiple workload instances from a factory.
    ///
    /// The factory receives an instance index (0-based) and must return a fresh
    /// workload. Instances are created each iteration and dropped afterward.
    /// Client IDs default to sequential starting from 0 (FDB-style).
    ///
    /// The workload is responsible for its own `name()` — use the index to
    /// produce unique names when count > 1 (e.g., `format!("client-{i}")`).
    ///
    /// Each instance gets its own IP on `10.0.0.x`, and reads its index and
    /// the resolved count from [`SimContext::client_id`](crate::SimContext::client_id)
    /// and [`SimContext::client_count`](crate::SimContext::client_count).
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use async_trait::async_trait;
    /// # use moonpool_sim::{SimContext, SimulationResult, Workload};
    /// # struct ClientWorkload { name: String }
    /// # impl ClientWorkload { fn new(i: usize) -> Self { Self { name: format!("client-{i}") } } }
    /// # #[async_trait]
    /// # impl Workload for ClientWorkload {
    /// #     fn name(&self) -> &str { &self.name }
    /// #     async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> { Ok(()) }
    /// # }
    /// use moonpool_sim::{SimulationBuilder, WorkloadCount};
    ///
    /// // Exactly three clients.
    /// let _fixed = SimulationBuilder::new()
    ///     .workloads(WorkloadCount::Fixed(3), |i| Box::new(ClientWorkload::new(i)));
    ///
    /// // One to five clients, drawn per seed (a half-open range).
    /// let _random = SimulationBuilder::new()
    ///     .workloads(WorkloadCount::Random(1..6), |i| Box::new(ClientWorkload::new(i)));
    /// ```
    #[must_use]
    pub fn workloads(
        mut self,
        count: WorkloadCount,
        factory: impl Fn(usize) -> Box<dyn Workload<P>> + 'static,
    ) -> Self {
        self.entries.push(WorkloadEntry::Factory {
            count,
            factory: Box::new(factory),
        });
        self
    }

    /// Set the trace floor for the run: the most verbose `tracing` level the
    /// simulation subscriber enables and the timeline captures.
    ///
    /// `INFO` (the default) is the sweep setting: invariants read `INFO`+
    /// events, and every `DEBUG`/`TRACE` span or event in process and workload
    /// code is disabled before the registry allocates it, so hot-path
    /// `#[tracing::instrument(level = "trace")]` costs one level compare.
    /// Lower it to `LevelFilter::DEBUG` or `LevelFilter::TRACE` when debugging
    /// one seed: those spans come alive and their events join the timeline,
    /// at the price of a slower run and a much larger capture. The floor
    /// never changes scheduling or randomness, so a seed replays identically
    /// at any level. `LevelFilter::OFF` disables every span and event: the
    /// fastest setting for a run that reads neither logs nor the timeline.
    #[must_use]
    pub fn trace_level(mut self, level: tracing::level_filters::LevelFilter) -> Self {
        self.trace_level = level;
        self
    }

    /// Store trace events in the timeline (`true`, the default) or not.
    ///
    /// Invariants and workloads (`SimContext::observability`) read the
    /// timeline. A run that reads neither can turn capture off: storing every
    /// event of a long run (its name, source, target and fields) costs
    /// allocation, memory and the final free, and the spans stay as enabled
    /// as [`trace_level`](Self::trace_level) says. Runner-recorded entries
    /// (simulator faults, unobserved task panics) are kept either way.
    /// Capture never changes scheduling or randomness, so a seed replays
    /// identically with it on or off.
    #[must_use]
    pub fn capture_timeline(mut self, capture: bool) -> Self {
        self.timeline = if capture {
            TimelineCapture::On
        } else {
            TimelineCapture::Off
        };
        self
    }

    /// Add an invariant to be checked after every simulation step.
    ///
    /// An [`Invariant`] reads the captured trace timeline through a
    /// [`TraceQuery`] and reports a violation with `assert_always!` (or a
    /// panic), so the seed fails with the step that broke the property. Use it for properties that span
    /// processes (one leader per term, no lost acknowledged write). See
    /// [`observability`](crate::observability).
    #[must_use]
    pub fn invariant<I: Invariant>(mut self, i: I) -> Self {
        self.invariants.push(Box::new(i));
        self
    }

    /// Add a closure-based invariant, checked after every simulation step.
    ///
    /// The closure receives the timeline and the simulated time in
    /// milliseconds. It is [`invariant`](Self::invariant) without a named
    /// type.
    ///
    /// ```rust
    /// use moonpool_sim::{SimulationBuilder, TraceQuery};
    ///
    /// let _builder = SimulationBuilder::new().invariant_fn(
    ///     "at most one leader election per run",
    ///     |q: &dyn TraceQuery, _sim_time_ms| {
    ///         assert!(q.len("leader_elected") <= 1, "two leaders were elected");
    ///     },
    /// );
    /// ```
    #[must_use]
    pub fn invariant_fn(
        mut self,
        name: impl Into<String>,
        f: impl Fn(&dyn TraceQuery, u64) + Send + 'static,
    ) -> Self {
        self.invariants
            .push(crate::observability::invariant_fn(name, f));
        self
    }

    /// Register an application-metrics source per simulated node.
    ///
    /// `factory` is called once per node IP at the start of every iteration.
    /// Whatever it returns — a `PrometheusSource` from `moonpool-prometheus`,
    /// or any other [`MetricsSource`] implementation — is reachable from that
    /// node's code as [`SimContext::metrics`](super::context::SimContext::metrics),
    /// and is scraped after the check phase into
    /// [`SimulationMetrics::app_metrics`](super::report::SimulationMetrics::app_metrics).
    /// The report aggregates the samples across seeds and prints them.
    ///
    /// Per-node, because every simulated node shares one OS process: a single
    /// registry would merge all of their counters into one number. Per
    /// iteration, because most registries have no reset, so a reused instance
    /// would make seed 50 report the sum of fifty runs.
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use moonpool_sim::{
    /// #     MetricSample, MetricsSource, Process, SimContext, SimulationBuilder,
    /// #     SimulationResult, Workload,
    /// # };
    /// # // Stand-ins: `PrometheusSource` is in moonpool-prometheus.
    /// # #[derive(Default)]
    /// # struct PrometheusSource;
    /// # impl MetricsSource for PrometheusSource {
    /// #     fn collect(&self) -> Vec<MetricSample> { Vec::new() }
    /// # }
    /// # struct MyNode;
    /// # impl MyNode { fn new() -> Self { Self } }
    /// # #[async_trait::async_trait]
    /// # impl Process for MyNode {
    /// #     fn name(&self) -> &str { "node" }
    /// #     async fn run(&mut self, _: &SimContext) -> SimulationResult<()> { Ok(()) }
    /// # }
    /// # #[derive(Default)]
    /// # struct MyWorkload;
    /// # #[async_trait::async_trait]
    /// # impl Workload for MyWorkload {
    /// #     fn name(&self) -> &str { "workload" }
    /// #     async fn run(&mut self, _: &SimContext) -> SimulationResult<()> { Ok(()) }
    /// # }
    /// SimulationBuilder::new()
    ///     .metrics_factory(|_ip| Arc::new(PrometheusSource::default()))
    ///     .processes(3, || Box::new(MyNode::new()))
    ///     .workload(MyWorkload::default())
    ///     .run()?;
    /// # Ok::<(), moonpool_sim::SimulationError>(())
    /// ```
    ///
    /// Metric values are reported, never used to steer the simulation: a
    /// metric derived from the wall clock is not deterministic. Record
    /// durations from `ctx.time()` for a metric that replays identically.
    ///
    /// Under fork-based exploration, only root timelines are scraped —
    /// explored timelines report back through the shared assertion table,
    /// which carries no metric values.
    #[must_use]
    pub fn metrics_factory<S, F>(mut self, factory: F) -> Self
    where
        S: MetricsSource,
        F: Fn(&str) -> std::sync::Arc<S> + 'static,
    {
        self.metrics_factory = Some(Arc::new(move |ip| {
            let source = factory(ip);
            // Kept twice: as the trait object the runner scrapes, and as `Any`
            // so `ctx.metrics::<S>()` can hand the concrete type back.
            (
                source.clone() as std::sync::Arc<dyn MetricsSource>,
                source as std::sync::Arc<dyn std::any::Any + Send + Sync>,
            )
        }));
        self
    }

    /// Add a fault injector reconstructed from a factory for every timeline.
    ///
    /// A fresh instance is built for every iteration and for every explored
    /// continuation timeline, so an injector never carries state across
    /// seeds and scripted fault sequences (crash → hold-down → milestone →
    /// restart) replay exactly from the root seed plus recipe. Stateful
    /// injectors that need to share something across iterations (a test's
    /// observation log, say) capture an `Arc` in the factory closure.
    ///
    /// Injectors run only inside the chaos window, so a fault factory
    /// requires [`Self::chaos_duration`]: [`Self::run`] returns
    /// [`SimulationError::InvalidConfiguration`] for a builder that registers
    /// one without it, rather than silently never running it.
    #[must_use]
    pub fn fault_factory(mut self, factory: impl Fn() -> Box<dyn FaultInjector> + 'static) -> Self {
        self.fault_factories.push(Box::new(factory));
        self
    }

    /// Set the chaos phase duration: the window in which Moonpool may inject
    /// *new* faults.
    ///
    /// Fault injectors run concurrently with the workloads for this long. When
    /// it elapses the runner ends chaos in one step: it cancels
    /// [`ctx.chaos_shutdown()`](crate::FaultContext::chaos_shutdown), so
    /// injector loops wind down, and calls
    /// [`SimWorld::enter_recovery_mode`](crate::SimWorld::enter_recovery_mode),
    /// which turns off every configuration-driven network, storage, and
    /// block-device fault family and heals the partitions the simulator is
    /// holding.
    ///
    /// # The contract
    ///
    /// The cutoff bounds *fault generation*, nothing else. The persistent
    /// consequences of faults already injected stay part of the simulated
    /// state: corrupted sectors, lost or misdirected writes, connections the
    /// application already saw close, processes already killed, and whatever
    /// state the system was left in. Finite effects already started — a disk
    /// stall or throttle episode, a clog, a delayed packet — keep their
    /// deadlines and expire naturally.
    ///
    /// So the cutoff does **not** mean the cluster is healthy. It means the
    /// environment stopped making it worse, and recovering is now the system
    /// under test's job.
    ///
    /// # Where recovery actually happens
    ///
    /// Between the cutoff and workload completion — the quiet tail — because
    /// that is the only window where the processes are still running and can
    /// re-elect, re-replicate, or re-sync. Give the workloads enough simulated
    /// time after the cutoff to converge, then assert on convergence from
    /// them.
    ///
    /// The settle phase that follows is *not* a recovery window: processes are
    /// aborted before it, so it only drains the events left in the scheduler
    /// before `check()` runs.
    #[must_use]
    pub fn chaos_duration(mut self, duration: Duration) -> Self {
        self.chaos_duration = Some(duration);
        self
    }

    /// End the chaos phase with the run phase, not at a fixed time: faults
    /// run while any workload's `run()` still runs, and stop the moment the
    /// last one returns. [`Self::chaos_duration`], required, becomes a cap.
    ///
    /// This is `FoundationDB`'s test shape: the fault workloads (clogging,
    /// attrition) run for the test's whole duration beside the client
    /// workload, and the checks run afterwards on a quiet, live cluster. The
    /// run's length is the workloads' own choice, so chaos meets every
    /// operation they make.
    ///
    /// Three things change in this mode:
    ///
    /// - A workload whose `run()` returns early does not shut its siblings
    ///   down: chaos goes on until the last one returns.
    /// - `check()` runs on the **live** processes, after the cutoff: it is
    ///   the quiet tail, where the system under test recovers and the
    ///   workloads judge it. Killed processes come back on their usual
    ///   schedule there, and no new fault starts.
    /// - Fault injectors keep running until `check()` ends, their
    ///   [`chaos_shutdown`](crate::FaultContext::chaos_shutdown) cancelled,
    ///   so a scripted sequence may finish a step in the tail. The processes
    ///   are aborted, and the scheduler settled, only after `check()`.
    ///
    /// The cap is also the reference length of every gray failure's window
    /// ([`GrayFailure::window`](crate::GrayFailure)): pick it near the
    /// longest `run()` the workloads draw. [`chaos_ended_at`](crate::chaos_ended_at)
    /// gives the cutoff to code that times a scenario from it.
    #[must_use]
    pub fn chaos_until_run_ends(mut self) -> Self {
        self.chaos_end = ChaosEnd::WithRun;
        self
    }

    /// Run several chaos windows in one run, with a quiet gap after each
    /// window but the last. Each seed draws how many windows it runs, in
    /// `rounds`, and the length of each gap, in `quiet_gap`.
    ///
    /// Every window is a whole chaos phase of [`Self::chaos_duration`]: the
    /// network and storage families of the seed, and a fresh copy of every
    /// fault injector (attrition, outages, gray failures, pauses, the clock
    /// model and each [`Self::fault_factory`] factory, built for the
    /// window and started at its start). So a seed that draws one window runs
    /// one chaos phase, as a run without this option does (the draws move the
    /// rest of the seed's random stream, unless both ranges hold one value),
    /// and each later window is as strong as the first.
    ///
    /// A gap is a quiet tail inside the run: it stops every fault source as
    /// the end of the chaos phase does
    /// ([`SimWorld::enter_recovery_mode`](crate::SimWorld::enter_recovery_mode)),
    /// and the damage already done stays. At the end of each gap the fault
    /// engine asserts that every shard is back within its rule, as it does
    /// after the last quiet tail: the system under test must converge in
    /// every gap, so pick gaps as long as it needs to heal. When the code
    /// declared a shard so late that new copies hold no record yet, and only
    /// that puts it below its rule, the next window waits for the records, at
    /// most as long as the gap was. Then the next
    /// window starts every fault source again. A disk size limit comes back
    /// only from that window's injector. An injector gets the gap after its
    /// window to wind down; one still running when the next window starts
    /// is aborted. [`chaos_ended_at`](crate::chaos_ended_at) and
    /// [`in_chaos`](crate::in_chaos) follow the windows, and
    /// [`chaos_window`](crate::chaos_window) names the current one.
    ///
    /// The workload never steers the windows: the seed draws them before the
    /// run starts. The draws come after every other surface's, and only with
    /// this option, so opting in shifts no other sample.
    ///
    /// This is the shape of a long-running chaos test that strikes in
    /// waves: one window tests a fault and the recovery from it, several
    /// test that a recovery leaves the system ready for the next fault.
    /// [`Self::chaos_duration`] is required, and
    /// [`Self::chaos_until_run_ends`] is refused with it: its chaos phase
    /// has no fixed length to repeat. The windows and gaps make the run phase
    /// longer: keep [`Self::run_time_budget`] above their sum. When the run
    /// winds down (every workload returned, or one shut its siblings down),
    /// no later window starts.
    #[must_use]
    pub fn chaos_rounds(
        mut self,
        rounds: std::ops::RangeInclusive<u32>,
        quiet_gap: std::ops::RangeInclusive<Duration>,
    ) -> Self {
        self.chaos_rounds = Some(ChaosRounds { rounds, quiet_gap });
        self
    }

    /// Run exactly `iterations` seeds ([`IterationControl::FixedCount`]).
    ///
    /// Combine it with [`set_debug_seeds`](Self::set_debug_seeds) to replay
    /// known seeds. `set_iterations(1)` plus one pinned seed is the usual
    /// setup to debug a failure.
    #[must_use]
    pub fn set_iterations(mut self, iterations: usize) -> Self {
        self.iteration_control = IterationControl::FixedCount(iterations);
        self
    }

    /// Set the virtual-time budget for each workload phase.
    ///
    /// If simulated time advances past this bound while one or more workloads
    /// are still running, the orchestrator requests shutdown. If the phase
    /// still cannot finish, it declares the seed deadlocked. Setup and final
    /// checks use the same guard, so a hung precondition or validation cannot
    /// keep a seed alive forever.
    ///
    /// This is a deterministic safety net for a *self-perpetuating timer*: a
    /// detached task (e.g. a reconnect / keepalive loop) that re-arms a
    /// [`crate::TimeProvider::sleep`] every tick keeps the event queue
    /// non-empty forever, so the no-progress deadlock detector never fires
    /// even though no workload-relevant progress is being made. The budget
    /// turns that silent hang into an actionable deadlock failure.
    ///
    /// The decision is a pure function of the simulated event schedule (no
    /// wall clock, no RNG), so it never perturbs replay determinism. The
    /// default (one simulated hour) is deliberately generous; raise it for
    /// legitimately long simulations.
    #[must_use]
    pub fn run_time_budget(mut self, budget: Duration) -> Self {
        self.run_time_budget = budget;
        self
    }

    /// Cap how many processes the workloads may start per run through
    /// [`SimContext::deployment`](crate::SimContext::deployment)
    /// ([`spawn`](crate::Deployment::spawn), [`spawn_in`](crate::Deployment::spawn_in),
    /// every process of a [`spawn_group`](crate::Deployment::spawn_group)).
    /// A spawn past the cap returns an error, so a buggy operator workload
    /// cannot fill a group's `/24`.
    ///
    /// Default: 16 ([`DEFAULT_MAX_SPAWNS`]). Draws no randomness.
    #[must_use]
    pub fn max_spawns(mut self, max_spawns: usize) -> Self {
        self.max_spawns = max_spawns;
        self
    }

    /// Draw each seed's [`SeedPlan`](crate::SeedPlan) with `hook`: a
    /// group's process count, whether its outages
    /// strike, and values published in the run's
    /// [`StateHandle`](crate::StateHandle).
    ///
    /// The hook runs once per seed, after the workload count draw and before
    /// the process groups resolve, so its draws come from the seed's
    /// configuration stream (`sim_random_range`, `sim_random_bool`) like the
    /// group counts it replaces. A count it sets replaces that group's own
    /// draw. A builder without a hook makes no draw for it.
    ///
    /// Use it when one draw decides several surfaces at once: a larger
    /// cluster on a share of the seeds whose outages follow its size.
    ///
    /// # Panics
    ///
    /// The run panics at the first seed when the hook sets the count of a
    /// group that is not a `.processes()` group: a `.cluster()` group's
    /// topology owns its count.
    #[must_use]
    pub fn seed_plan(mut self, hook: impl Fn(&mut crate::SeedPlan) + 'static) -> Self {
        self.seed_plan = Some(Box::new(hook));
        self
    }

    /// Declare a group that a workload starts later with
    /// [`Deployment::spawn_group`](crate::Deployment::spawn_group), so a
    /// [`GrayFailure`](crate::GrayFailure) or an [`Outage`](crate::Outage)
    /// may name it. Without the declaration such a regime is refused at
    /// build time, which catches a typo in the group name.
    ///
    /// A gray failure on a declared group picks each window's victim when
    /// the window starts, among the processes the group has then; a window
    /// that starts before the group has a process slows nothing. An outage
    /// strikes the group's live processes at its drawn instant, as for any
    /// group. Declaring a group starts nothing and draws no randomness.
    #[must_use]
    pub fn spawnable_group(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        if !self.spawnable_groups.contains(&name) {
            self.spawnable_groups.push(name);
        }
        self
    }

    /// Say who gives the rule of the last process group, and so what the
    /// fault engine may do to it (see [`GroupFaults`](crate::GroupFaults)):
    ///
    /// | Configuration | Who gives the rule | What the engine does |
    /// |---|---|---|
    /// | `Random` (the default) | Nobody: the group holds nothing to protect. | Any fault, at any time. |
    /// | `Unprotected` | Nobody, whatever the code declares. | Any fault, at any time. |
    /// | `Static(rule)` | The harness, once: the rule counts over the machines of the group. | Faults up to the rule, from time zero. |
    /// | `Dynamic` | The code, with [`shard!`](moonpool_buggify::shard!), at each change. | Faults up to the rules declared now. Before the first declaration that names a machine of the group, the group loses no data. A machine that no declaration names is a spare and takes any fault. |
    ///
    /// The engine judges every reboot, wipe and storage fault with one
    /// rule: after the fault, every shard on the target still has the clean
    /// copies its rule says it must keep. The network is not judged.
    ///
    /// # Panics
    ///
    /// Panics when no process group was registered before this call.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use async_trait::async_trait;
    /// # use moonpool_sim::{Process, SimContext, SimulationResult};
    /// # struct Replica;
    /// # #[async_trait]
    /// # impl Process for Replica {
    /// #     fn name(&self) -> &str { "replica" }
    /// #     async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> { Ok(()) }
    /// # }
    /// use moonpool_sim::{GroupFaults, Keep, SimulationBuilder};
    ///
    /// // Six replicas that must keep a majority of clean copies.
    /// let _builder = SimulationBuilder::new()
    ///     .processes(6, || Box::new(Replica))
    ///     .faults(GroupFaults::Static(Keep::Majority));
    /// ```
    #[must_use]
    pub fn faults(mut self, faults: crate::runner::shard::GroupFaults) -> Self {
        let entry = self.process_entries.last_mut();
        assert!(
            entry.is_some(),
            "faults() follows a .processes() or .cluster() group"
        );
        if let Some(entry) = entry {
            entry.faults.faults = faults;
        }
        self
    }

    /// Limit the kinds of fault the engine may draw for the last process
    /// group (see [`Kind`](crate::engine::Kind)). The default is every
    /// kind. A group of matchmakers that must never lose their disk, say,
    /// takes `.faults(GroupFaults::Dynamic).only(&[Kind::Reboot])`.
    ///
    /// # Panics
    ///
    /// Panics when no process group was registered before this call.
    #[must_use]
    pub fn only(mut self, kinds: &[crate::engine::Kind]) -> Self {
        let entry = self.process_entries.last_mut();
        assert!(
            entry.is_some(),
            "only() follows a .processes() or .cluster() group"
        );
        if let Some(entry) = entry {
            entry.faults.only = Some(kinds.to_vec());
        }
        self
    }

    /// Run until the system is saturated: every observed
    /// `assert_sometimes!` / `assert_reachable!` assertion has fired **and**
    /// code coverage has not grown for `plateau_seeds` consecutive seeds
    /// (capped at `max_iterations`). A simulation with no coverage assertion
    /// saturates on the plateau alone (with a warning).
    ///
    /// Uses real LLVM sancov code coverage when the binary is instrumented
    /// (built via `cargo xtask sim run`); otherwise falls back to assertion-slot
    /// coverage. Works with or without [`SimulationBuilder::enable_exploration`];
    /// no fork occurs unless exploration is explicitly enabled.
    /// e.g. `until_coverage_stable(10, 5000)`.
    #[must_use]
    pub fn until_coverage_stable(mut self, plateau_seeds: usize, max_iterations: usize) -> Self {
        self.iteration_control = IterationControl::UntilCoverageStable {
            plateau_seeds,
            max_iterations,
        };
        self
    }

    /// Require every assertion site declared in these modules.
    ///
    /// An assertion macro with a literal message declares its site at link
    /// time ([`declared_sites`](crate::chaos::assertions::declared_sites)).
    /// The run makes the slot of each declared site whose `module_path!()`
    /// starts with one of `module_prefixes` before the first seed. So a site
    /// that no seed reaches is reported: an `assert_always!` or a numeric
    /// `assert_always_*!` as "was never reached" in
    /// [`assertion_violations`](crate::SimulationReport::assertion_violations),
    /// an `assert_sometimes!`, an `assert_reachable!` or a numeric
    /// `assert_sometimes_*!` in
    /// [`coverage_violations`](crate::SimulationReport::coverage_violations).
    /// `UntilCoverageStable` also waits for those sites. Use a prefix such as
    /// `"my_crate"`: the sites of moonpool itself are out of scope unless a
    /// prefix names them. Not available on wasm, which has no link-time
    /// registry.
    #[must_use]
    pub fn require_declared_sites<S: Into<String>>(
        mut self,
        module_prefixes: impl IntoIterator<Item = S>,
    ) -> Self {
        self.declared_site_modules
            .extend(module_prefixes.into_iter().map(Into::into));
        self
    }

    /// Exempt these messages from
    /// [`require_declared_sites`](Self::require_declared_sites): sites that
    /// are known to be rare, which a sweep may not reach.
    #[must_use]
    pub fn exempt_declared_sites<S: Into<String>>(
        mut self,
        messages: impl IntoIterator<Item = S>,
    ) -> Self {
        self.exempt_declared_sites
            .extend(messages.into_iter().map(Into::into));
        self
    }

    /// Derive the drawn iteration seeds from `base_seed` instead of the wall
    /// clock.
    ///
    /// The report prints the base seed of each run (it is also
    /// [`run_id`](crate::SimulationReport::run_id)). Pass it here to run the
    /// same sequence of seeds again, for example to replay a whole CI job.
    /// Seed *i* is output *i* of a `SplitMix64` generator seeded with
    /// `base_seed`, a fixed function: the sequence does not change with the
    /// Rust toolchain.
    #[must_use]
    pub fn base_seed(mut self, base_seed: u64) -> Self {
        self.base_seed = Some(base_seed);
        self
    }

    /// Stop the campaign once it has run for `budget` of wall-clock time.
    ///
    /// The runner checks the budget between seeds, so the seed in flight
    /// finishes and the run takes a little longer than `budget`. The other
    /// stop rules still apply: the first one met stops the run. Use it to
    /// give parallel CI shards the same length. A run stopped by the budget
    /// is not a [`convergence_timeout`](crate::SimulationReport::convergence_timeout);
    /// [`wall_clock_budget_spent`](crate::SimulationReport::wall_clock_budget_spent)
    /// says so instead. Draws no randomness. On wasm the wall clock does not
    /// advance, so the budget never stops the run.
    #[must_use]
    pub fn wall_clock_budget(mut self, budget: Duration) -> Self {
        self.wall_clock_budget = Some(budget);
        self
    }

    /// Keep a seed corpus in the file at `path`.
    ///
    /// Before the first seed, the runner reads the file (one decimal seed
    /// per line; empty lines and lines that start with `#` are skipped; a
    /// missing file is an empty corpus) and runs those seeds first, after
    /// the [`set_debug_seeds`](Self::set_debug_seeds) seeds. After the last
    /// seed, it writes the seeds of this run that grew coverage (new code
    /// edges, or a new `sometimes` or `reachable` assertion) back to the
    /// file: the corpus is also in
    /// [`corpus_seeds`](crate::SimulationReport::corpus_seeds).
    ///
    /// A CI job that restores the corpus of `main` first replays the seeds
    /// that reached the most coverage, then draws new ones. A corpus seed
    /// that this run replayed and that added nothing drops out of the next
    /// file; a corpus seed that the run did not reach (a short
    /// [`set_iterations`](Self::set_iterations), a spent budget, a
    /// deadlock, convergence) stays in it. The file is replaced through a
    /// temporary file and a rename, so an interrupted run never leaves a
    /// partial file. A read or a write error is logged and does not fail
    /// the run. Ignored by
    /// [`replay_timeline`](Self::replay_timeline).
    #[must_use]
    pub fn corpus_file(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.corpus_file = Some(path.into());
        self
    }

    /// Use these seeds, in order, instead of runner-drawn ones.
    ///
    /// The same seed replays the same run, bit for bit. Pin the seed a
    /// report lists in [`seeds_failing`](crate::SimulationReport::seeds_failing)
    /// to debug it, or keep a list of past failures as a regression test.
    /// Set the iteration count to match with
    /// [`set_iterations`](Self::set_iterations).
    #[must_use]
    pub fn set_debug_seeds(mut self, seeds: Vec<u64>) -> Self {
        self.seeds = seeds;
        self
    }

    /// Replay one explored timeline: run a single iteration with `seed` and
    /// install the recipe's RNG breakpoints, reproducing the exact timeline
    /// an exploration bug recipe describes.
    ///
    /// Take `seed` and `recipe` from a [`BugRecipe`](crate::BugRecipe) in the
    /// report's [`exploration`](crate::SimulationReport::exploration)
    /// section. Each recipe entry is an `(rng_call_count, seed)` pair: at that
    /// draw count, the stream reseeds. The workloads must be factory-built,
    /// as during exploration.
    #[must_use]
    pub fn replay_timeline(mut self, seed: u64, recipe: Vec<(u64, u64)>) -> Self {
        self.seeds = vec![seed];
        self.iteration_control = IterationControl::FixedCount(1);
        self.replay_recipe = Some(recipe);
        self
    }

    /// Enable chaos surfaces and choose how each is sampled per seed.
    ///
    /// Each [`Chaos`] entry turns on one surface (network, storage,
    /// attrition, outage, CPU, gray failure, buggify knobs) in a given
    /// [`ChaosMode`] — `Random` (full surface every seed) or `Swarm`
    /// (a per-seed random *subset* of sub-families, the rest fully off). A surface
    /// not listed stays off. Later entries override earlier ones for the same
    /// surface, except attrition: every [`Chaos::Attrition`] entry adds one
    /// independent injector, so a campaign with several process groups can
    /// give each its own reboot regime. They never decide who may go down:
    /// the fault engine judges every reboot, wipe and storage fault against
    /// the shards each group protects (see [`Self::faults`]). Every
    /// [`Chaos::Outage`] entry likewise adds one correlated-outage injector.
    /// Attrition and outages, like every fault injector, run only inside the
    /// chaos window and therefore require [`Self::chaos_duration`].
    ///
    /// `Swarm` mode defeats passive suppression: when every fault is always
    /// slightly on (`Random`) families crowd each other out and the extreme
    /// single-family configs that surface bugs almost never occur. Subset
    /// decisions are draws on the simulation stream, seeded for the iteration,
    /// taken in a fixed order before the world is built, so the same seed
    /// rebuilds the same subset on every run and replay.
    ///
    /// The workload operation-alphabet swarm is a separate, test-driver concern —
    /// see [`swarm_operations`](Self::swarm_operations).
    ///
    /// # Example
    ///
    /// ```rust
    /// use std::time::Duration;
    /// use moonpool_sim::{
    ///     Attrition, AttritionScope, Chaos, ChaosMode, GrayFailure, Outage,
    ///     SimulationBuilder,
    /// };
    ///
    /// let crashes = Attrition {
    ///     prob_graceful: 0.0,
    ///     prob_crash: 1.0,
    ///     prob_wipe: 0.0,
    ///     recovery_delay_ms: None,
    ///     grace_period_ms: None,
    ///     interval_ms: None,
    ///     scope: AttritionScope::PerProcess,
    /// };
    ///
    /// let _builder = SimulationBuilder::new()
    ///     .enable_chaos([
    ///         Chaos::Network(ChaosMode::Swarm),
    ///         Chaos::Storage(ChaosMode::Swarm),
    ///         // Reboots and wipes; the fault engine keeps each one within
    ///         // what the shards of the target can lose.
    ///         Chaos::Attrition {
    ///             config: crashes,
    ///             mode: ChaosMode::Swarm,
    ///         },
    ///         // The whole acceptor group loses power once, on some seeds.
    ///         Chaos::Outage {
    ///             config: Outage::groups(["acceptor"]),
    ///             mode: ChaosMode::Swarm,
    ///         },
    ///         // CPU costs, and one slow machine at a time.
    ///         Chaos::Cpu(ChaosMode::Random),
    ///         Chaos::GrayFailure {
    ///             config: GrayFailure::new(1),
    ///             mode: ChaosMode::Swarm,
    ///         },
    ///         Chaos::BuggifyKnobs,
    ///     ])
    ///     .chaos_duration(Duration::from_secs(30));
    /// ```
    #[must_use]
    pub fn enable_chaos(mut self, surfaces: impl IntoIterator<Item = Chaos>) -> Self {
        for surface in surfaces {
            match surface {
                Chaos::Network(mode) => self.network_chaos = Some(mode),
                Chaos::Storage(mode) => self.storage_chaos = Some(mode),
                Chaos::Attrition { config, mode } => self.attritions.push((config, mode)),
                Chaos::Outage { config, mode } => self.outages.push((config, mode)),
                Chaos::BuggifyKnobs => self.buggify_knobs = true,
                Chaos::Cpu(mode) => self.cpu_chaos = Some(mode),
                Chaos::Clocks(mode) => self.clock_chaos = Some(mode),
                Chaos::GrayFailure { config, mode } => self.gray_failures.push((config, mode)),
                Chaos::Pause { config, mode } => self.pauses.push((config, mode)),
            }
        }
        self
    }

    /// Enable per-seed swarm testing of the workload operation alphabet.
    ///
    /// When enabled, each seed exposes a random *subset* of each workload's
    /// operation alphabet via [`swarm_op_enabled`](crate::swarm_op_enabled), so
    /// bugs reachable only when whole operation groups are suppressed become
    /// reachable across seeds. Decisions come from a dedicated per-seed stream and
    /// are reproducible. Independent of [`enable_chaos`](Self::enable_chaos).
    #[must_use]
    pub fn swarm_operations(mut self) -> Self {
        self.swarm_operations = true;
        self
    }

    /// Set the chance that a buggify site is active in a seed, from 0.0 to
    /// 1.0. The default is [`DEFAULT_BUGGIFY_ACTIVATION`].
    ///
    /// A site is a `buggify!`, a `buggify_knob!` or a `hint!`, of the code
    /// under test or of the simulator itself: the short reads and writes of
    /// the network, a connect that fails, and each knob of
    /// [`Chaos::BuggifyKnobs`]. It decides once per seed if it is active, and
    /// an active site then fires at its own rate.
    ///
    /// `0.0` is for a run that a person watches, such as a
    /// [`live`](Self::live) run on a web page: no site fires by itself, from
    /// the first step on, and a fault injector that follows the person's
    /// commands still works. Together with no
    /// [`enable_chaos`](Self::enable_chaos), such a run draws no fault. The
    /// code still sees [`is_simulated`](moonpool_buggify::is_simulated), and
    /// [`set_activation`](crate::set_activation) still turns a named site on.
    ///
    /// Do not lower it in a test campaign: the sites are there to find bugs.
    ///
    /// A site draws its activation from the simulation stream whatever the
    /// chance is, but only an active site draws on each call. So another
    /// value gives another run of the same seed.
    ///
    /// A value out of range, or not a number, makes [`run`](Self::run)
    /// and [`live`](Self::live) return
    /// [`SimulationError::InvalidConfiguration`].
    #[must_use]
    pub fn buggify_activation(mut self, chance: f64) -> Self {
        self.buggify_activation = chance;
        self
    }

    /// Run every seed twice and fail it if the two runs differ — madsim's
    /// `Runtime::check_determinism`, as a canary on the simulation stream.
    ///
    /// The first run records a 64-bit fingerprint after every draw on the
    /// simulation stream: a probe of the generator's state after the draw
    /// (taken on a clone, so checking consumes no randomness and a checked run
    /// draws exactly what an unchecked one draws) mixed with the logical
    /// clock. The second run, same seed, compares each draw's fingerprint
    /// against the record, and afterwards the whole record must have been
    /// consumed. Because task scheduling, `select!` offsets, swarm masks and
    /// every fault coin are draws on that one stream, any uncontrolled
    /// difference — a `HashMap` iterated in random order, wall-clock time, a
    /// static that survives a run, an OS RNG — changes what gets drawn or when,
    /// and the seed fails with the always-assertion
    /// `"determinism canary: replay matched the recorded draw sequence"`
    /// naming the first diverging draw (or the early exit).
    ///
    /// A canary, not a trace: it says *that* the two runs diverged and at
    /// which draw, not why. Every seed costs two runs, and the replay's
    /// assertion evaluations are counted in the report beside the first run's.
    /// Like exploration it requires factory workloads (`workload_factory`,
    /// `workloads`): an instance workload would carry its state into the
    /// second run and diverge by construction.
    #[must_use]
    pub fn check_determinism(mut self) -> Self {
        self.check_determinism = true;
        self
    }

    /// Enable frontier-based multiverse exploration.
    ///
    /// When enabled, globally new assertion outcomes create replay recipes.
    /// Bounded worker processes replay those timelines and continue them with
    /// different deterministic seeds. Set `config.workers` to zero for
    /// sequential, fork-free exploration. Requires the `exploration` feature.
    ///
    /// Exploration requires factory-created workloads: instance workloads are
    /// rejected because the runner cannot reconstruct them with fresh state
    /// for every continuation timeline. Fault injectors are always
    /// factory-created ([`Self::fault_factory`] and the built-in [`Chaos`]
    /// surfaces), so a fresh injector is built for every root and explored
    /// timeline (both in-process `workers: 0` and forked-worker exploration).
    ///
    /// # Panics
    ///
    /// Panics when the configuration contains a zero exploration bound. If
    /// exploration is combined with instance workloads, [`Self::run`] returns
    /// [`SimulationError::InvalidConfiguration`] instead, because those values
    /// cannot be reconstructed for each continuation timeline. Use
    /// [`Self::workload_factory`] or [`Self::workloads`] instead.
    #[cfg(feature = "exploration")]
    #[must_use]
    pub fn enable_exploration(
        mut self,
        config: crate::chaos::exploration_glue::ExplorationConfig,
    ) -> Self {
        if let Err(error) = config.validate() {
            panic!("invalid exploration configuration: {error}");
        }
        self.exploration_config = Some(config);
        self
    }

    /// Keep every timeline that exploration runs in
    /// [`ExplorationReport::timelines`](crate::ExplorationReport::timelines):
    /// its recipe, whether it failed, and its discoveries. This is the tree
    /// of the exploration, for a tool that draws it. Off by default, since a
    /// campaign of many seeds runs many timelines. With
    /// [`ExplorationConfig::workers`](crate::ExplorationConfig::workers) at
    /// 0 the order of the timelines is deterministic.
    #[cfg(feature = "exploration")]
    #[must_use]
    pub fn record_exploration_tree(mut self) -> Self {
        self.exploration_tree = ExplorationTree::Record;
        self
    }
}

/// Whether the report keeps the tree of an exploration
/// ([`SimulationBuilder::record_exploration_tree`]).
#[cfg(feature = "exploration")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExplorationTree {
    /// Only the totals and the bug recipes.
    Off,
    /// Every timeline, with its recipe and discoveries.
    Record,
}

/// When the chaos phase ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChaosEnd {
    /// At [`SimulationBuilder::chaos_duration`] after the run phase starts.
    AtDuration,
    /// When every workload's `run()` returned, capped by the duration
    /// ([`SimulationBuilder::chaos_until_run_ends`]).
    WithRun,
}

/// The windows of a run with [`SimulationBuilder::chaos_rounds`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ChaosRounds {
    /// How many chaos windows a seed may draw, both ends included.
    pub(super) rounds: std::ops::RangeInclusive<u32>,
    /// How long a quiet gap between two windows may be, both ends included.
    pub(super) quiet_gap: std::ops::RangeInclusive<Duration>,
}

impl ChaosRounds {
    /// Why the windows can never run as asked, if they cannot.
    pub(super) fn invalid(&self) -> Option<String> {
        if *self.rounds.start() == 0 || self.rounds.start() > self.rounds.end() {
            return Some(format!(
                "SimulationBuilder::chaos_rounds needs a range of at least one window, got {:?}",
                self.rounds
            ));
        }
        if self.quiet_gap.start().is_zero() || self.quiet_gap.start() > self.quiet_gap.end() {
            return Some(format!(
                "SimulationBuilder::chaos_rounds needs a quiet gap range above zero, got {:?}",
                self.quiet_gap
            ));
        }
        None
    }

    /// This seed's quiet gaps, one after each window but the last: one draw
    /// for the count, then one per gap. A range of one value draws nothing.
    pub(super) fn draw_gaps(&self) -> Vec<Duration> {
        let draw = |low: u64, high: u64| {
            if low == high {
                low
            } else {
                crate::sim::sim_random_range(low..high.saturating_add(1))
            }
        };
        let count = draw(
            u64::from(*self.rounds.start()),
            u64::from(*self.rounds.end()),
        );
        let low = u64::try_from(self.quiet_gap.start().as_millis()).unwrap_or(u64::MAX);
        let high = u64::try_from(self.quiet_gap.end().as_millis()).unwrap_or(u64::MAX);
        (1..count)
            .map(|_| Duration::from_millis(draw(low, high)))
            .collect()
    }
}

/// An edit of a sampled network chaos profile
/// ([`tune_network_chaos`](SimulationBuilder::tune_network_chaos)).
pub(super) type NetworkTune = Box<dyn Fn(&mut crate::ChaosConfiguration)>;
/// An edit of a sampled storage profile
/// ([`tune_storage_chaos`](SimulationBuilder::tune_storage_chaos)).
pub(super) type StorageTune = Box<dyn Fn(&mut crate::StorageConfiguration)>;

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use moonpool_core::RandomProvider;

    use crate::SimulationResult;
    use crate::runner::context::SimContext;
    use crate::runner::report::SimulationReport;

    struct BasicWorkload;

    #[async_trait]
    impl Workload for BasicWorkload {
        fn name(&self) -> &'static str {
            "test_workload"
        }

        async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> {
            Ok(())
        }
    }

    #[cfg(feature = "exploration")]
    fn test_exploration_config() -> crate::ExplorationConfig {
        crate::ExplorationConfig {
            workers: 0,
            max_runs_per_seed: 1,
            branching_factor: 1,
            max_frontier: 1,
            max_recipe_len: 1,
        }
    }

    /// The configuration error a builder's `run()` refused with.
    fn configuration_error(result: Result<SimulationReport, SimulationError>) -> String {
        match result {
            Err(SimulationError::InvalidConfiguration(message)) => message,
            other => panic!("expected InvalidConfiguration, got {other:?}"),
        }
    }

    #[test]
    fn attrition_without_chaos_duration_is_refused() {
        let result = SimulationBuilder::new()
            .workload(BasicWorkload)
            .enable_chaos([
                Chaos::Network(ChaosMode::Swarm),
                Chaos::Attrition {
                    config: Attrition {
                        prob_graceful: 0.0,
                        prob_crash: 1.0,
                        prob_wipe: 0.0,
                        recovery_delay_ms: None,
                        grace_period_ms: None,
                        interval_ms: None,
                        scope: crate::AttritionScope::PerProcess,
                    },
                    mode: ChaosMode::Random,
                },
            ])
            .set_iterations(1)
            .run();
        let message = configuration_error(result);
        assert!(
            message.starts_with(
                "1 Chaos::Attrition regime(s) registered without SimulationBuilder::chaos_duration"
            ),
            "{message}"
        );
    }

    #[test]
    fn fault_factory_without_chaos_duration_is_refused() {
        struct Idle;
        #[async_trait]
        impl FaultInjector for Idle {
            fn name(&self) -> &'static str {
                "idle"
            }
            async fn inject(&mut self, _ctx: &crate::FaultContext) -> SimulationResult<()> {
                Ok(())
            }
        }
        let result = SimulationBuilder::new()
            .workload(BasicWorkload)
            .fault_factory(|| Box::new(Idle))
            .set_iterations(1)
            .run();
        let message = configuration_error(result);
        assert!(
            message.starts_with("1 fault_factory injector(s) registered without"),
            "{message}"
        );
    }

    #[test]
    fn test_simulation_builder_basic() {
        let report = SimulationBuilder::new()
            .workload(BasicWorkload)
            .set_iterations(3)
            .set_debug_seeds(vec![1, 2, 3])
            .run()
            .expect("simulation configuration is valid");

        assert_eq!(report.iterations, 3);
        assert_eq!(report.successful_runs, 3);
        assert_eq!(report.failed_runs, 0);
        assert!((report.success_rate() - 100.0).abs() < f64::EPSILON);
        assert_eq!(report.seeds_used, vec![1, 2, 3]);
    }

    /// The world a Swarm + `BuggifyKnobs` storage campaign builds for
    /// `seed`, under `mask`, and the draws building it consumed.
    fn sampled_storage_world(
        mask: Option<crate::StorageFaultMask>,
        seed: u64,
    ) -> (crate::sim::SimWorld, u64) {
        crate::sim::reset_sim_rng();
        crate::sim::rng::set_sim_config_seed(seed);
        let mut builder = SimulationBuilder::new()
            .enable_chaos([Chaos::Storage(ChaosMode::Swarm), Chaos::BuggifyKnobs]);
        if let Some(mask) = mask {
            builder = builder.storage_fault_mask(mask);
        }
        let sim = builder.build_sim_for_iteration(seed);
        (sim, crate::sim::rng_call_count())
    }

    /// moonpool#292's acceptance: masking a storage family after Swarm and
    /// `BuggifyKnobs` sampling keeps it out of every seed — its
    /// probabilities are zero in the world, and a write load records none
    /// of it — and consumes no draw, so each seed samples exactly what it
    /// samples unmasked. (The load also masks the disk-failure family: a
    /// failed disk leaves every later operation pending.)
    #[test]
    fn a_storage_fault_mask_keeps_its_family_out_and_draws_nothing() {
        use crate::{StorageFault, StorageFaultKind, StorageFaultMask};
        use moonpool_core::{OpenOptions, StorageFile, StorageProvider};

        let mask = StorageFaultMask::all()
            .without(StorageFault::PhantomWrite)
            .without(StorageFault::DiskFailure);
        let mut phantoms_drawn = 0;
        let mut writes = 0;
        for seed in 0..24 {
            let (mut masked, masked_draws) = sampled_storage_world(Some(mask), seed);
            let (full, full_draws) = sampled_storage_world(None, seed);
            assert_eq!(masked_draws, full_draws, "seed {seed}: the mask drew");
            let (phantom, failure) = masked.with_storage_config(|config| {
                (
                    config.phantom_write_probability,
                    config.disk_failure_probability,
                )
            });
            assert_eq!(
                (phantom.to_bits(), failure.to_bits()),
                (0, 0),
                "seed {seed}"
            );
            phantoms_drawn += usize::from(
                full.with_storage_config(|config| config.phantom_write_probability > 0.0),
            );

            let provider = masked.storage_provider(std::net::IpAddr::from([10, 0, 1, 1]));
            let block = vec![0xA5u8; 4096];
            let written = crate::executor::Executor::new(seed).block_on(async {
                masked
                    .drive(async move {
                        let file = provider
                            .open("mask.dat", OpenOptions::create_write().read(true))
                            .await?;
                        let mut written = 0;
                        for at in 0..400u64 {
                            // A fault is an outcome here, not a failure.
                            written += usize::from(file.write_at(at * 4096, &block).await.is_ok());
                            if at % 8 == 7 {
                                let _ = file.sync_data().await;
                            }
                        }
                        Ok::<_, std::io::Error>(written)
                    })
                    .await
            });
            writes += written.expect("open the file");
            let records = masked.take_storage_fault_records();
            assert!(
                records
                    .iter()
                    .all(|record| record.kind != StorageFaultKind::PhantomWrite),
                "seed {seed}: a masked family fired: {records:?}"
            );
        }
        assert!(phantoms_drawn > 0, "no seed drew phantom writes to mask");
        assert!(writes > 0);
    }

    fn sampled_network_config(
        mode: ChaosMode,
        mask: crate::NetworkFaultMask,
        seed: u64,
    ) -> (crate::NetworkConfiguration, u64) {
        crate::sim::reset_sim_rng();
        crate::sim::rng::set_sim_config_seed(seed);
        let sim = SimulationBuilder::new()
            .enable_chaos([Chaos::Network(mode)])
            .network_fault_mask(mask)
            .build_sim_for_iteration(seed);
        let config = sim.with_network_config(Clone::clone);
        let draws_consumed = crate::sim::rng_call_count();
        (config, draws_consumed)
    }

    #[test]
    fn accept_backlog_builder_override_reaches_world_without_changing_send_window() {
        let builder = SimulationBuilder::new().accept_backlog_capacity(3);
        let default_window = crate::NetworkConfiguration::default().tcp_send_window_bytes;
        let sim = builder.build_sim_for_iteration(20_260_915);
        sim.with_network_config(|config| {
            assert_eq!(config.accept_backlog_capacity, 3);
            assert_eq!(config.tcp_send_window_bytes, default_window);
        });
    }

    #[test]
    fn udp_receive_buffer_builder_override_reaches_world() {
        let sim = SimulationBuilder::new()
            .udp_receive_buffer_bytes(9_000)
            .build_sim_for_iteration(20_260_915);
        let bytes = sim.with_network_config(|config| config.udp_receive_buffer_bytes);
        assert_eq!(bytes, 9_000);
    }

    /// The datagram families came after the others, and their draws are the
    /// last ones of the configuration stream. So everything else that a seed
    /// samples is what it sampled before these families existed.
    #[test]
    fn the_datagram_families_move_no_other_draw() {
        use crate::{NetworkConfiguration, StorageConfiguration};
        let restart_stream = |seed| {
            crate::sim::reset_sim_rng();
            crate::sim::rng::set_sim_config_seed(seed);
        };
        for (mode, network, storage) in [
            (
                ChaosMode::Random,
                NetworkConfiguration::random_for_seed as fn() -> NetworkConfiguration,
                StorageConfiguration::random_for_seed as fn() -> StorageConfiguration,
            ),
            (
                ChaosMode::Swarm,
                NetworkConfiguration::swarm_for_seed,
                StorageConfiguration::swarm_for_seed,
            ),
        ] {
            let mut datagram_losses = 0;
            for seed in 0..64 {
                restart_stream(seed);
                let mut network = network();
                let storage = storage();

                restart_stream(seed);
                let sim = SimulationBuilder::new()
                    .enable_chaos([Chaos::Network(mode), Chaos::Storage(mode)])
                    .build_sim_for_iteration(seed);
                let sampled = sim.with_network_config(Clone::clone);
                datagram_losses += u32::from(sampled.chaos.datagrams.loss_probability > 0.0);
                network.chaos.datagrams = sampled.chaos.datagrams.clone();
                assert_eq!(sampled, network, "{mode:?}, seed {seed}");
                let sampled = sim.with_storage_config(|config| format!("{config:?}"));
                assert_eq!(sampled, format!("{storage:?}"), "{mode:?}, seed {seed}");
            }
            assert!(datagram_losses > 0, "{mode:?} never loses a datagram");
        }
    }

    #[test]
    fn network_fault_mask_disables_only_bit_flips() {
        let seed = 174;
        let (baseline, _) =
            sampled_network_config(ChaosMode::Random, crate::NetworkFaultMask::all(), seed);
        let (masked, _) = sampled_network_config(
            ChaosMode::Random,
            crate::NetworkFaultMask::all().without(crate::NetworkFault::BitFlip),
            seed,
        );

        assert!(baseline.chaos.bit_flip_probability > 0.0);
        let mut expected = baseline;
        expected.chaos.bit_flip_probability = 0.0;
        assert_eq!(masked, expected, "the mask changed another fault family");
        assert!(masked.chaos.partial_read_max_bytes > 0);
        assert!(masked.chaos.partial_write_max_bytes > 0);
    }

    #[test]
    fn a_tune_edits_the_sampled_profile_and_draws_nothing() {
        let seed = 31;
        let (baseline, baseline_draws) =
            sampled_network_config(ChaosMode::Random, crate::NetworkFaultMask::all(), seed);
        crate::sim::reset_sim_rng();
        crate::sim::rng::set_sim_config_seed(seed);
        let sim = SimulationBuilder::new()
            .enable_chaos([Chaos::Network(ChaosMode::Random)])
            .tune_network_chaos(|chaos| {
                chaos.partition_duration = Duration::from_secs(40)..Duration::from_secs(50);
            })
            .tune_network_chaos(|chaos| chaos.partition_duration.end = Duration::from_secs(60))
            .build_sim_for_iteration(seed);
        let tuned = sim.with_network_config(Clone::clone);
        assert_eq!(crate::sim::rng_call_count(), baseline_draws);
        let mut expected = baseline;
        expected.chaos.partition_duration = Duration::from_secs(40)..Duration::from_secs(60);
        assert_eq!(
            tuned, expected,
            "the tunes ran out of order or changed more"
        );
    }

    #[test]
    fn a_storage_tune_reaches_a_family_no_profile_samples() {
        let seed = 31;
        crate::sim::reset_sim_rng();
        crate::sim::rng::set_sim_config_seed(seed);
        let sim = SimulationBuilder::new()
            .enable_chaos([Chaos::Storage(ChaosMode::Random)])
            .tune_storage_chaos(|storage| storage.shorn_write_probability = 0.05)
            .build_sim_for_iteration(seed);
        let shorn = sim.with_storage_config(|config| config.shorn_write_probability);
        assert!(
            (shorn - 0.05).abs() < f64::EPSILON,
            "shorn writes at {shorn}"
        );
    }

    #[test]
    fn a_tune_of_a_disabled_surface_does_nothing() {
        let sim = SimulationBuilder::new()
            .tune_network_chaos(|chaos| chaos.partition_rate = 1.0)
            .build_sim_for_iteration(31);
        let rate = sim.with_network_config(|config| config.chaos.partition_rate);
        assert!(rate.abs() < f64::EPSILON, "partition rate {rate}");
    }

    #[test]
    fn network_fault_mask_consumes_no_draws() {
        let (seed, baseline, baseline_draws) = (0..1000_u64)
            .find_map(|seed| {
                let (config, draws) =
                    sampled_network_config(ChaosMode::Swarm, crate::NetworkFaultMask::all(), seed);
                (config.chaos.bit_flip_probability > 0.0).then_some((seed, config, draws))
            })
            .expect("expected Swarm to select bit flips within 1000 seeds");
        let (masked, masked_draws) = sampled_network_config(
            ChaosMode::Swarm,
            crate::NetworkFaultMask::all().without(crate::NetworkFault::BitFlip),
            seed,
        );

        let mut expected = baseline;
        expected.chaos.bit_flip_probability = 0.0;
        assert_eq!(masked, expected);
        assert_eq!(masked_draws, baseline_draws);
    }

    #[cfg(feature = "exploration")]
    #[test]
    fn exploration_accepts_factory_workloads_and_builtin_chaos() {
        let builder = SimulationBuilder::new()
            .workload_factory(|| Box::new(BasicWorkload))
            .enable_chaos([Chaos::Network(ChaosMode::Random)])
            .enable_exploration(test_exploration_config());

        builder
            .validate_rerun_lifecycle()
            .expect("factory workloads can be rebuilt for every timeline");
    }

    #[cfg(feature = "exploration")]
    #[test]
    #[should_panic(expected = "max_frontier")]
    fn exploration_rejects_zero_config_bound() {
        let mut config = test_exploration_config();
        config.max_frontier = 0;

        let _builder = SimulationBuilder::new().enable_exploration(config);
    }

    #[cfg(feature = "exploration")]
    #[test]
    fn exploration_rejects_instance_workloads() {
        let result = SimulationBuilder::new()
            .workload(BasicWorkload)
            .enable_exploration(test_exploration_config())
            .run();
        let message = configuration_error(result);
        assert!(
            message
                .starts_with("exploration runs a seed more than once and requires fresh workloads"),
            "{message}"
        );
    }

    struct FailingWorkload;

    #[async_trait]
    impl Workload for FailingWorkload {
        fn name(&self) -> &'static str {
            "failing_workload"
        }

        async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
            // Deterministic: fail if first random number is even
            let random_num: u32 = ctx.random().random_range(0..100);
            if random_num.is_multiple_of(2) {
                return Err(crate::SimulationError::InvalidState(
                    "Test failure".to_string(),
                ));
            }
            Ok(())
        }
    }

    #[test]
    fn test_simulation_builder_with_failures() {
        // Pinned seeds: without them, iteration seeds derive from the wall
        // clock and this test demands both outcomes across 10 fair coin
        // flips, a ~0.2% spontaneous failure rate. Each seed's outcome is a
        // pure function of the seed, so pinning makes it deterministic.
        let report = SimulationBuilder::new()
            .workload(FailingWorkload)
            .set_debug_seeds((1..=10).collect())
            .set_iterations(10)
            .run()
            .expect("simulation configuration is valid");

        assert_eq!(report.iterations, 10);
        assert_eq!(
            report.successful_runs + report.failed_runs,
            10,
            "all iterations should be accounted for"
        );
        assert!(
            report.failed_runs > 0,
            "expected at least one failure across 10 seeds"
        );
        assert!(
            report.successful_runs > 0,
            "expected at least one success across 10 seeds"
        );
    }

    #[derive(Clone)]
    struct TaggedProviders {
        _sim: SimProviders,
        tag: &'static str,
    }

    struct TaggedProcess;

    #[async_trait]
    impl Process<TaggedProviders> for TaggedProcess {
        fn name(&self) -> &'static str {
            "tagged_process"
        }

        async fn run(&mut self, ctx: &SimContext<TaggedProviders>) -> SimulationResult<()> {
            // A process panic fails the seed; an `Err` would only stop it.
            assert_eq!(ctx.providers().tag, "custom");
            Ok(())
        }
    }

    struct TaggedWorkload;

    #[async_trait]
    impl Workload<TaggedProviders> for TaggedWorkload {
        fn name(&self) -> &'static str {
            "tagged_workload"
        }

        async fn run(&mut self, ctx: &SimContext<TaggedProviders>) -> SimulationResult<()> {
            if ctx.providers().tag == "custom" {
                Ok(())
            } else {
                Err(SimulationError::InvalidState("default bundle".to_string()))
            }
        }
    }

    #[test]
    fn with_providers_reaches_processes_and_workloads() {
        let report = SimulationBuilder::with_providers(|env| TaggedProviders {
            _sim: SimProviders::from_env(env),
            tag: "custom",
        })
        .processes(1, || Box::new(TaggedProcess))
        .workload(TaggedWorkload)
        .set_iterations(2)
        .set_debug_seeds(vec![1, 2])
        .run()
        .expect("simulation configuration is valid");

        assert_eq!(report.successful_runs, 2);
        assert_eq!(report.failed_runs, 0);
    }
}

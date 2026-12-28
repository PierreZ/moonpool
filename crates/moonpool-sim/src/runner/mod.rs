//! The runner: configure a campaign of seeds, run it, report it.
//!
//! [`SimulationBuilder`] is the entry point. For each seed the runner builds
//! a fresh [`SimWorld`](crate::SimWorld) and executor, boots the
//! [`Process`] groups, runs the [`Workload`]s, runs the fault injectors
//! during the chaos window, and checks the result. The campaign returns a
//! [`SimulationReport`].
//!
//! | Module | Contents |
//! |--------|----------|
//! | [`builder`] | [`SimulationBuilder`], [`Chaos`], [`ChaosMode`], [`IterationControl`], [`WorkloadCount`] |
//! | [`campaign`] | [`campaign::run`]: a campaign on several threads, and [`campaign::main`]: the entry point of a simulation binary |
//! | [`process`] | [`Process`] (the system under test), [`RebootKind`], [`Attrition`] |
//! | [`workload`] | [`Workload`] (the test driver) |
//! | [`context`] | [`SimContext`], [`SelfCrash`], [`ProviderEnv`] |
//! | [`deployment`] | [`Deployment`]: a workload spawns and retires processes mid-run |
//! | [`membership`] | [`Membership`], [`DomainSpec`], [`DeploymentChanges`]: the live process set |
//! | [`fault_injector`] | [`FaultInjector`], [`FaultContext`], the built-in attrition injector |
//! | [`fault_history`] | [`FaultHistory`]: the faults of the current seed, typed |
//! | [`fault_census`] | [`FaultTally`]: how often each fault struck in a campaign |
//! | [`fault_summary`] | [`FailedSeedReport`], [`FirstViolation`]: a failing seed's faults |
//! | [`outage`] | [`Outage`], [`OutageLanded`] |
//! | [`gray_failure`] | [`GrayFailure`], [`GrayKinds`] |
//! | [`pause`] | [`Pause`]: processes that freeze and wake up late |
//! | [`hint`] | The hint sink |
//! | [`shard`] | [`ShardBook`], [`Shards`], [`GroupFaults`]: the run's fault engine and its shards |
//! | [`groups`] | [`GroupRegistry`]: process groups and their IP ranges |
//! | [`tags`] | [`ProcessTags`], [`TagRegistry`]: round-robin tags |
//! | [`locality`] | [`LocalityConfig`], [`MachineRegistry`]: failure-domain topology |
//! | [`topology`] | [`WorkloadTopology`]: what one process or workload sees of the cluster |
//! | [`app_metrics`] | [`MetricsHandle`]: per-node application metrics |
//! | [`report`] | [`SimulationReport`], [`SimulationMetrics`], [`BugRecipe`](report::BugRecipe) |
//! | [`seed_reach`] | [`SeedReach`]: how many seeds reached each assertion site |
//! | [`display`] | The report renderer |

pub mod app_metrics;
pub mod builder;
pub mod campaign;
pub(crate) mod clock_step;
mod config;
pub mod context;
pub mod deployment;
pub mod display;
pub mod fault_census;
pub mod fault_history;
pub mod fault_injector;
pub mod fault_summary;
pub mod gray_failure;
pub mod groups;
pub mod hint;
pub(crate) mod iteration;
pub mod live;
pub mod locality;
pub mod membership;
pub(crate) mod metrics;
pub(crate) mod orchestrator;
pub mod outage;
pub mod pause;
pub mod process;
pub(crate) mod process_manager;
pub mod report;
mod run_loop;
pub mod seed_plan;
pub mod seed_reach;
pub mod shard;
pub(crate) mod stall;
pub mod tags;
pub mod topology;
pub(crate) mod wall_clock;
pub mod workload;

// Re-export main types at module level
pub use app_metrics::{INSTANCE_LABEL, MetricsHandle};
pub use builder::{Chaos, ChaosMode, WorkloadCount};
pub use builder::{
    DEFAULT_BUGGIFY_ACTIVATION, DEFAULT_MAX_SPAWNS, IterationControl, SimulationBuilder,
};
pub use context::{ProviderBundle, ProviderEnv, ProviderFactory, SelfCrash, SimContext};
pub use deployment::Deployment;
pub use fault_census::FaultTally;
pub use fault_history::{Boot, BootEnd, FaultHistory};
pub use fault_injector::{FaultContext, FaultInjector};
pub use fault_summary::{FailedSeedReport, FirstViolation};
pub use gray_failure::{GrayFailure, GrayKinds, GrayVictims};
pub use groups::GroupRegistry;
pub use live::{LiveClock, LiveSimulation, LiveStatus};
pub use locality::{LocalityConfig, MachineRegistry};
pub use membership::{DeploymentChanges, DomainSpec, Membership};
pub use outage::{OUTAGE_STATE_KEY, Outage, OutageLanded};
pub use pause::Pause;
pub use process::{Attrition, AttritionScope, Process, RebootKind};
pub use report::{SimulationMetrics, SimulationReport};
pub use seed_plan::SeedPlan;
pub use seed_reach::SeedReach;
pub use shard::{
    BelowRule, GroupConfig, GroupFaults, SHARD_BOOK_KEY, ShardBook, ShardCounts, ShardEvent,
    ShardReport, ShardState, Shards, replica_ip,
};
pub use tags::{ProcessTags, TagRegistry};
pub use topology::WorkloadTopology;
pub use workload::Workload;

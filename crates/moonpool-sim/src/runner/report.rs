//! The result of a campaign: [`SimulationReport`] and its parts.
//!
//! [`SimulationBuilder::run`](crate::SimulationBuilder::run) returns a
//! report. Failing seeds are data in the report, not an `Err`:
//!
//! - [`SimulationReport::is_failure`] is the gate for a test: a failing
//!   seed, an assertion violation or a dropped assertion slot.
//! - [`SimulationReport::seeds_failing`] lists the seeds to replay with
//!   [`set_debug_seeds`](crate::SimulationBuilder::set_debug_seeds).
//! - [`SimulationReport::coverage_violations`] lists `sometimes` assertions
//!   that never fired.
//! - [`SimulationReport::exploration`] holds the [`ExplorationReport`] and
//!   its [`BugRecipe`]s when exploration ran.
//! - [`SimulationReport::eprint`] prints the report to stderr, with colour
//!   on a terminal; its `Display` output is the same text without colour.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use moonpool_assertions::AssertKind;
use moonpool_core::metrics::{
    HistogramValue, MetricPoint, MetricSample, MetricValue, u64_to_f64_exact,
};

use crate::SimulationResult;
use crate::chaos::AssertionStats;
use crate::runner::seed_reach::SeedReach;

/// Format a fork-recipe (`(rng_call_count, seed)` pairs) as a human-readable
/// timeline: each segment `count@seed`, joined by ` -> ` (matches
/// `moonpool_explorer::format_timeline`, but available without the backend).
pub(crate) fn format_recipe(recipe: &[(u64, u64)]) -> String {
    recipe
        .iter()
        .map(|(count, seed)| format!("{count}@{seed}"))
        .collect::<Vec<_>>()
        .join(" -> ")
}

/// Core metrics collected during a simulation run.
#[derive(Debug, Clone, PartialEq)]
pub struct SimulationMetrics {
    /// Wall-clock time taken for the simulation
    pub wall_time: Duration,
    /// Simulated logical time elapsed
    pub simulated_time: Duration,
    /// Number of events processed
    pub events_processed: u64,
    /// Application metrics scraped from this iteration's
    /// [`MetricsSource`](moonpool_core::metrics::MetricsSource)s, one entry
    /// per series per node, sorted by
    /// [`MetricSample::sort_key`]. Empty unless the simulation registered a
    /// [`metrics_factory`](super::builder::SimulationBuilder::metrics_factory).
    pub app_metrics: Vec<MetricSample>,
    /// Per-series time series for this iteration, keyed by series identity and
    /// ascending in simulated time.
    ///
    /// Points are pushed by instrumented metric handles as the application
    /// mutates them — one per `inc()` / `set()` / `observe()`, stamped with
    /// the simulated clock — so this is an exact history, not a sampled one,
    /// and it replays identically for a given seed. Plot it, diff it between
    /// seeds, or assert on its shape in a test.
    ///
    /// Only sources that hand out instrumented handles populate this; a source
    /// wrapping a foreign registry appears in
    /// [`app_metrics`](Self::app_metrics) only.
    pub app_series: BTreeMap<String, Vec<MetricPoint>>,
    /// Points dropped because a series hit its capacity. Non-zero means
    /// [`app_series`](Self::app_series) is truncated.
    pub dropped_metric_points: u64,
    /// The processes workloads spawned and retired in this iteration, by
    /// group (see [`Deployment`](crate::Deployment)). Empty in the
    /// aggregate: read it per iteration.
    pub deployment: crate::runner::membership::DeploymentChanges,
    /// Each shard's run in this iteration, by name: the time at each room
    /// and the faults admitted and waiting (see
    /// [`ShardReport`](crate::ShardReport)). Empty in the aggregate: read it
    /// per iteration, or summed in the printed report.
    pub shards: BTreeMap<String, crate::runner::shard::ShardReport>,
}

impl Default for SimulationMetrics {
    fn default() -> Self {
        Self {
            wall_time: Duration::ZERO,
            simulated_time: Duration::ZERO,
            events_processed: 0,
            app_metrics: Vec::new(),
            app_series: BTreeMap::new(),
            dropped_metric_points: 0,
            deployment: crate::runner::membership::DeploymentChanges::default(),
            shards: BTreeMap::new(),
        }
    }
}

/// One application-metric series, aggregated across every simulation seed
/// that reported it.
///
/// Two sources feed this. [`total`](Self::total) comes from the end-of-run
/// scrape, which is the right read for a counter (its run total) and a
/// histogram (its sum). [`min`](Self::min), [`max`](Self::max) and
/// [`mean`](Self::mean) come from the *recorded series* when one exists —
/// every mutation, in simulated-time order — because a scrape catches a gauge
/// only at its resting value and would report a queue that peaked at 50 as
/// `0`.
#[derive(Debug, Clone)]
pub struct MetricAggregate {
    /// Series identity: `name{key="value",...}`, including the
    /// [`instance`](super::app_metrics::INSTANCE_LABEL) label naming the node.
    pub key: String,
    /// Metric name without labels.
    pub name: String,
    /// Value kind: `counter`, `gauge`, or `histogram`.
    pub kind: &'static str,
    /// Number of seeds that reported this series.
    pub seeds: usize,
    /// Sum of the per-seed scrape scalars (a histogram contributes its sum).
    pub total: f64,
    /// Smallest value observed, over recorded points when available.
    pub min: f64,
    /// Largest value observed, over recorded points when available.
    pub max: f64,
    /// Number of recorded points folded in; `0` when the source is
    /// scrape-only.
    pub observations: u64,
    /// Sum of the recorded point values, for [`mean`](Self::mean).
    pub observation_sum: f64,
    /// Histogram buckets merged across seeds; `None` for counters and gauges.
    pub histogram: Option<HistogramValue>,
}

impl MetricAggregate {
    /// Mean value over the recorded series, falling back to the per-seed mean
    /// of the scrape when nothing was recorded.
    #[must_use]
    pub fn mean(&self) -> f64 {
        if self.observations > 0 {
            return self.observation_sum / u64_to_f64_exact(self.observations);
        }
        self.per_seed_mean()
    }

    /// Mean of the per-seed scrape scalars — a counter's average run total.
    #[must_use]
    pub fn per_seed_mean(&self) -> f64 {
        if self.seeds == 0 {
            0.0
        } else {
            self.total / usize_to_f64(self.seeds)
        }
    }

    fn new(sample: &MetricSample) -> Self {
        let scalar = sample.value.scalar();
        Self {
            key: sample.sort_key(),
            name: sample.name.clone(),
            kind: sample.value.kind(),
            seeds: 1,
            total: scalar,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            observations: 0,
            observation_sum: 0.0,
            histogram: match &sample.value {
                MetricValue::Histogram(h) => Some(h.clone()),
                MetricValue::Counter(_) | MetricValue::Gauge(_) => None,
            },
        }
    }

    fn absorb(&mut self, sample: &MetricSample) {
        self.seeds += 1;
        self.total += sample.value.scalar();
        if let (Some(existing), MetricValue::Histogram(h)) = (&mut self.histogram, &sample.value) {
            existing.merge(h);
        }
    }

    /// Fold recorded points, or the scrape scalar when this seed recorded none.
    fn absorb_points(&mut self, points: Option<&Vec<MetricPoint>>, scalar: f64) {
        match points {
            Some(points) if !points.is_empty() => {
                for point in points {
                    self.min = self.min.min(point.value);
                    self.max = self.max.max(point.value);
                    self.observation_sum += point.value;
                }
                self.observations += points.len() as u64;
            }
            // Scrape-only source: the single end-of-run value is all there is.
            _ => {
                self.min = self.min.min(scalar);
                self.max = self.max.max(scalar);
            }
        }
    }

    /// Fold one seed's scrape and recorded series into a keyed set of
    /// aggregates.
    pub(crate) fn absorb_samples(
        into: &mut BTreeMap<String, MetricAggregate>,
        samples: &[MetricSample],
        series: &BTreeMap<String, Vec<MetricPoint>>,
    ) {
        for sample in samples {
            let key = sample.sort_key();
            let entry = into
                .entry(key.clone())
                .and_modify(|agg| agg.absorb(sample))
                .or_insert_with(|| MetricAggregate::new(sample));
            entry.absorb_points(series.get(&key), sample.value.scalar());
        }
    }
}

/// A captured bug recipe with its root seed for deterministic replay.
#[derive(Debug, Clone, PartialEq)]
pub struct BugRecipe {
    /// The root seed that was active when this bug was discovered.
    pub seed: u64,
    /// Replay breakpoints: `(rng_call_count, seed)` pairs.
    pub recipe: Vec<(u64, u64)>,
}

/// One timeline of an exploration tree, kept with
/// [`SimulationBuilder::record_exploration_tree`](crate::SimulationBuilder::record_exploration_tree).
///
/// The parent of a timeline is the timeline of the same seed whose recipe is
/// this recipe without its last segment; the root has an empty recipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExploredTimeline {
    /// The root seed.
    pub seed: u64,
    /// Replay breakpoints: `(rng_call_count, seed)` pairs. The last one is
    /// the fork from the parent.
    pub recipe: Vec<(u64, u64)>,
    /// The timeline failed: a bug.
    pub failed: bool,
    /// The globally new discoveries the timeline made, in order. A
    /// productive timeline forks its children at one of them.
    pub discoveries: Vec<ExploredDiscovery>,
}

/// One globally new discovery of an explored timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExploredDiscovery {
    /// The random-stream call count at the discovery: a child forks here.
    pub call_count: u64,
    /// The kind in `snake_case`: `sometimes_pass`, `watermark_improvement`,
    /// `frontier_advance`, `bucket_first`, `bucket_quality`,
    /// `boolean_combination`.
    pub kind: String,
    /// The message of the assertion it is about, when the discovery names
    /// one assertion site.
    pub assertion: Option<String>,
}

/// Report from frontier-based exploration.
#[derive(Debug, Clone)]
pub struct ExplorationReport {
    /// Total timelines executed (root runs + exploration runs).
    pub total_timelines: u64,
    /// Productive runs expanded into follow-up jobs.
    pub expansions: u64,
    /// Runs whose only novelty was new sancov edges, expanded once at low
    /// priority. Always 0 without sancov instrumentation.
    pub edge_expansions: u64,
    /// Globally-new discovery events observed (assertion firsts, new buckets,
    /// watermark/frontier/quality improvements).
    pub discoveries: u64,
    /// Number of failing exploration runs.
    pub bugs_found: u64,
    /// Bug recipes captured during exploration.
    pub bug_recipes: Vec<BugRecipe>,
    /// Peak number of simultaneously live worker processes.
    pub max_active_workers: usize,
    /// Total instrumented code edges (from LLVM sancov). 0 when sancov unavailable.
    pub sancov_edges_total: usize,
    /// Code edges covered across all timelines. 0 when sancov unavailable.
    pub sancov_edges_covered: usize,
    /// Whether the multi-seed loop stopped because convergence was detected.
    pub converged: bool,
    /// Timelines explored per seed (parallel to `seeds_used`).
    pub per_seed_timelines: Vec<u64>,
    /// Every timeline of every seed, when
    /// [`SimulationBuilder::record_exploration_tree`](crate::SimulationBuilder::record_exploration_tree)
    /// is on; empty otherwise.
    pub timelines: Vec<ExploredTimeline>,
}

/// Which progress signal an [`UntilCoverageStable`] run plateaued on.
///
/// [`UntilCoverageStable`]: crate::IterationControl::UntilCoverageStable
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaturationSignal {
    /// Real LLVM sancov edge coverage (binary built via `cargo xtask sim run`).
    CodeCoverage,
    /// Count of distinct reached sometimes/reachable assertion slots
    /// (fallback when the binary is not sancov-instrumented).
    AssertionCoverage,
}

/// Outcome of an [`UntilCoverageStable`] run: which signal it plateaued on and
/// the final coverage numbers, so the report can name the stop reason
/// explicitly.
///
/// [`UntilCoverageStable`]: crate::IterationControl::UntilCoverageStable
#[derive(Debug, Clone)]
pub struct SaturationReport {
    /// The progress signal counted toward the plateau.
    pub signal: SaturationSignal,
    /// Code edges covered (meaningful only when `signal == CodeCoverage`).
    pub edges_covered: usize,
    /// Total instrumented code edges (meaningful only when `signal == CodeCoverage`).
    pub edges_total: usize,
    /// Number of observed sometimes/reachable assertions that fired.
    pub sometimes_hit: usize,
    /// Total number of observed sometimes/reachable assertions.
    pub sometimes_total: usize,
    /// Consecutive quiet seeds required to declare saturation.
    pub plateau_seeds: usize,
}

/// Pass/fail/miss status for an assertion in the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AssertionStatus {
    /// Assertion contract violated (always-type failed, or unreachable reached).
    Fail,
    /// Coverage assertion never satisfied (sometimes/reachable never triggered).
    Miss,
    /// Assertion contract satisfied.
    Pass,
}

/// Detailed information about a single assertion slot.
#[derive(Debug, Clone)]
pub struct AssertionDetail {
    /// Human-readable assertion message: the name in
    /// [`SimulationReport::assertion_results`], cut to the 63 bytes a slot
    /// keeps (with a hash suffix when two cut messages collide).
    pub msg: String,
    /// The [`msg_hash`](moonpool_assertions::msg_hash) of the full message:
    /// the identity of the site. [`SimulationReport::site`] looks it up.
    pub msg_hash: u64,
    /// The kind of assertion.
    pub kind: AssertKind,
    /// Number of times the assertion passed.
    pub pass_count: u64,
    /// Number of times the assertion failed.
    pub fail_count: u64,
    /// Best watermark value (for numeric assertions).
    pub watermark: i64,
    /// Frontier value (for `BooleanSometimesAll`).
    pub frontier: u8,
    /// Frontier target (number of `BooleanSometimesAll` propositions).
    pub frontier_target: u8,
    /// Approximate number of distinct truth combinations observed.
    pub combinations_seen: u32,
    /// Computed status based on kind and counts.
    pub status: AssertionStatus,
    /// How many seeds reached the site ([`SimulationReport::reach`]).
    pub seeds_reached: u64,
}

/// Summary of one `assert_sometimes_each!` site (grouped by msg).
#[derive(Debug, Clone)]
pub struct BucketSiteSummary {
    /// Assertion message identifying the site, cut to the 31 bytes a bucket
    /// keeps (with a hash suffix when two cut messages collide).
    pub msg: String,
    /// The [`msg_hash`](moonpool_assertions::msg_hash) of the full message:
    /// the identity of the site. [`SimulationReport::reached`] looks it up.
    pub site_hash: u64,
    /// Number of unique identity-key buckets discovered.
    pub buckets_discovered: usize,
    /// Total hit count across all buckets.
    pub total_hits: u64,
    /// How many seeds hit one bucket or more ([`SimulationReport::reach`]).
    pub seeds_reached: u64,
}

/// Comprehensive report of a simulation run with statistical analysis.
///
/// `Default` is the report of no run, for a test that builds a report by hand.
#[derive(Debug, Clone, Default)]
pub struct SimulationReport {
    /// Number of iterations executed
    pub iterations: usize,
    /// Number of successful runs
    pub successful_runs: usize,
    /// Number of failed runs
    pub failed_runs: usize,
    /// Aggregated metrics across all runs
    pub metrics: SimulationMetrics,
    /// Individual metrics for each iteration
    pub individual_metrics: Vec<SimulationResult<SimulationMetrics>>,
    /// Seeds used for each iteration
    pub seeds_used: Vec<u64>,
    /// failed seeds
    pub seeds_failing: Vec<u64>,
    /// Seeds that a stall guard of the runner stopped: no progress, a loop
    /// of events at one logical time, or a run phase past its virtual-time
    /// budget. Each one is also in [`seeds_failing`](Self::seeds_failing).
    pub seeds_stalled: Vec<u64>,
    /// Why each seed of [`seeds_failing`](Self::seeds_failing) failed: the
    /// text of each distinct error of the iteration (a workload's `run()` or
    /// `check()` error, a panic, a stall guard, a settle timeout), an
    /// always-assertion violation, a deadlock, or the second pass (the
    /// determinism replay, an exploration timeline) that failed it. The
    /// report prints it next to the seed.
    pub failure_causes: BTreeMap<u64, String>,
    /// The message of each always-assertion that a failing seed's own run
    /// violated, sorted, for each seed that violated one. A test that keeps a
    /// list of known violations judges each seed by it. A violation in an
    /// exploration timeline of the seed is in
    /// [`assertion_violations`](Self::assertion_violations) only, because the
    /// timeline runs in a forked child.
    pub seed_violations: BTreeMap<u64, Vec<String>>,
    /// For each failing seed, its fault story: the first violation and its
    /// simulated time, the regimes it had on, a count per fault kind and the
    /// last faults before the violation. Read from the root run of the seed;
    /// a seed failed only by a second pass (the determinism replay, an
    /// exploration timeline) has none.
    pub failed_seeds: BTreeMap<u64, crate::runner::fault_summary::FailedSeedReport>,
    /// How often each fault kind struck over the root seeds, by census key
    /// (the fault's kind, with the sub-kind of a storage read or write
    /// fault, such as `storage_write_fault(eio)`).
    pub fault_census: BTreeMap<String, crate::runner::fault_census::FaultTally>,
    /// The fault families (`network: x`, `storage: x`) that some root seed
    /// had on and that never struck, each with the number of seeds that had
    /// it on. A low-rate family can stay silent for a whole campaign: the
    /// report flags it. Families that shape every message rather than strike
    /// a moment ([`SHAPING_FAMILIES`](crate::runner::fault_census::SHAPING_FAMILIES))
    /// are never listed.
    pub families_never_struck: BTreeMap<String, u64>,
    /// Aggregated assertion results across all iterations
    pub assertion_results: BTreeMap<String, AssertionStats>,
    /// Always-type assertion violations (definite bugs).
    pub assertion_violations: Vec<String>,
    /// Assertion evaluations dropped because the fixed-size slot table was full.
    pub dropped_assertion_allocations: u32,
    /// Coverage assertion violations (sometimes/reachable not satisfied).
    pub coverage_violations: Vec<String>,
    /// Exploration report (present when fork-based exploration was enabled).
    pub exploration: Option<ExplorationReport>,
    /// Per-assertion detailed breakdown from shared memory slots.
    pub assertion_details: Vec<AssertionDetail>,
    /// Per-site summaries of `assert_sometimes_each!` buckets.
    pub bucket_summaries: Vec<BucketSiteSummary>,
    /// How many seeds reached each assertion site, by its full message, in
    /// the sense of [`reached`](Self::reached). A seed counts once, however
    /// often it hits the site, and a red seed counts too.
    ///
    /// It counts the seeds' own runs. An exploration timeline is no seed: a
    /// site that only timelines reached is [`reached`](Self::reached), and
    /// has no seed here.
    pub reach: SeedReach,
    /// True when `UntilCoverageStable` hit its iteration cap without saturating.
    pub convergence_timeout: bool,
    /// True when the [`wall_clock_budget`](super::builder::SimulationBuilder::wall_clock_budget)
    /// stopped the run.
    pub wall_clock_budget_spent: bool,
    /// The seeds of this run that grew coverage (new code edges, or a new
    /// `sometimes` or `reachable` assertion), in run order: the corpus that
    /// [`corpus_file`](super::builder::SimulationBuilder::corpus_file)
    /// writes. Tracked only when the run checks coverage
    /// (`UntilCoverageStable`) or keeps a corpus file; empty otherwise.
    pub corpus_seeds: Vec<u64>,
    /// Saturation outcome for an `UntilCoverageStable` run (signal + coverage
    /// numbers); `None` for other iteration-control modes.
    pub saturation: Option<SaturationReport>,
    /// Application metrics aggregated across every successful seed, sorted by
    /// series key. Empty unless the simulation registered a
    /// [`metrics_factory`](super::builder::SimulationBuilder::metrics_factory).
    pub app_metrics: Vec<MetricAggregate>,
    /// Identity of this `run()` invocation: its base seed.
    ///
    /// Distinct from a seed: the seed identifies one replayable iteration,
    /// the run id identifies the whole exploration invocation those
    /// iterations belonged to.
    pub run_id: u64,
    /// The threads that ran the seeds: 1, or the job count of
    /// [`campaign::run`](crate::campaign::run).
    pub jobs: usize,
    /// The wall-clock time of the whole campaign. The wall time in
    /// [`metrics`](Self::metrics) is the sum over the seeds that passed, so it
    /// is longer than this on several threads.
    pub elapsed: Duration,
}

impl SimulationReport {
    /// The assertion slot whose full message is `message`, found by the
    /// hash of the whole message: a message longer than the 63 bytes a slot
    /// keeps, or two messages that share those bytes, still find their own
    /// slot. `None` when the site never ran, when the slot table was full
    /// (see [`dropped_assertion_allocations`](Self::dropped_assertion_allocations)),
    /// or for an `assert_sometimes_each!` site, which keeps its counts in
    /// buckets ([`bucket_summaries`](Self::bucket_summaries)).
    #[must_use]
    pub fn site(&self, message: &str) -> Option<&AssertionDetail> {
        let hash = moonpool_assertions::msg_hash(message);
        self.assertion_details
            .iter()
            .find(|detail| detail.msg_hash == hash)
    }

    /// The checks of the assertion slot whose full message is `message`
    /// (see [`site`](Self::site), and its `None` cases).
    #[must_use]
    pub fn stats(&self, message: &str) -> Option<AssertionStats> {
        self.site(message).map(|detail| AssertionStats {
            total_checks: usize::try_from(detail.pass_count.saturating_add(detail.fail_count))
                .unwrap_or(usize::MAX),
            successes: usize::try_from(detail.pass_count).unwrap_or(usize::MAX),
        })
    }

    /// Whether the run reached the assertion site whose full message is
    /// `message`, found by the hash of the whole message.
    ///
    /// A coverage site counts once it is satisfied: a `sometimes` or a
    /// numeric `sometimes` held, a `reachable` ran, an
    /// `assert_sometimes_all!` had every proposition true at once, an
    /// `assert_sometimes_each!` filled a bucket. An always-style site counts
    /// once it was evaluated. An `assert_unreachable!` that counts was
    /// reached, which is a failure: read [`site`](Self::site)'s `status`
    /// for the verdict of an always-style site.
    #[must_use]
    pub fn reached(&self, message: &str) -> bool {
        let hash = moonpool_assertions::msg_hash(message);
        if let Some(detail) = self.site(message) {
            return match detail.kind {
                AssertKind::Sometimes | AssertKind::NumericSometimes | AssertKind::Reachable => {
                    detail.pass_count > 0
                }
                AssertKind::BooleanSometimesAll => {
                    detail.frontier_target > 0 && detail.frontier >= detail.frontier_target
                }
                AssertKind::Always
                | AssertKind::AlwaysOrUnreachable
                | AssertKind::NumericAlways
                | AssertKind::Unreachable => {
                    detail.pass_count.saturating_add(detail.fail_count) > 0
                }
            };
        }
        self.bucket_summaries
            .iter()
            .any(|summary| summary.site_hash == hash && summary.buckets_discovered > 0)
    }

    /// Whether this run found a definite failure.
    ///
    /// True when any seed failed, when an always-type assertion was violated,
    /// or when evaluations were dropped because the assertion slot table
    /// overflowed. The last two are run-level: they reach
    /// [`assertion_violations`](Self::assertion_violations) and
    /// [`dropped_assertion_allocations`](Self::dropped_assertion_allocations)
    /// without necessarily failing a seed, so gating on
    /// [`seeds_failing`](Self::seeds_failing) alone lets a simulation with
    /// partial assertion accounting pass.
    ///
    /// Coverage is deliberately not part of it: an unsatisfied `sometimes` is
    /// in [`coverage_violations`](Self::coverage_violations) and an
    /// unsaturated `UntilCoverageStable` run sets
    /// [`convergence_timeout`](Self::convergence_timeout); a caller that
    /// gates on coverage checks those as well.
    #[must_use]
    pub fn is_failure(&self) -> bool {
        !self.seeds_failing.is_empty()
            || !self.assertion_violations.is_empty()
            || self.dropped_assertion_allocations > 0
    }

    /// The exit code for a simulation binary: `0` when the run passed, `1`
    /// when it did not.
    ///
    /// A run fails when [`is_failure`](Self::is_failure) is true, when a
    /// `sometimes` or `reachable` assertion was not satisfied
    /// ([`coverage_violations`](Self::coverage_violations)), or when an
    /// `UntilCoverageStable` run reached its cap before saturation
    /// ([`convergence_timeout`](Self::convergence_timeout)). Use it in every
    /// simulation binary, so that CI fails on each of these:
    ///
    /// ```no_run
    /// # fn finish(report: &moonpool_sim::SimulationReport) {
    /// report.eprint();
    /// std::process::exit(report.exit_code());
    /// # }
    /// ```
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        i32::from(
            self.is_failure() || !self.coverage_violations.is_empty() || self.convergence_timeout,
        )
    }

    /// Calculate the success rate as a percentage.
    #[must_use]
    pub fn success_rate(&self) -> f64 {
        if self.iterations == 0 {
            0.0
        } else {
            let successful = usize_to_f64(self.successful_runs);
            let total = usize_to_f64(self.iterations);
            (successful / total) * 100.0
        }
    }

    /// Get the average wall time per iteration.
    #[must_use]
    pub fn average_wall_time(&self) -> Duration {
        if self.successful_runs == 0 {
            Duration::ZERO
        } else {
            let runs = u32::try_from(self.successful_runs).unwrap_or(u32::MAX);
            self.metrics.wall_time / runs
        }
    }

    /// Get the average simulated time per iteration.
    #[must_use]
    pub fn average_simulated_time(&self) -> Duration {
        if self.successful_runs == 0 {
            Duration::ZERO
        } else {
            let runs = u32::try_from(self.successful_runs).unwrap_or(u32::MAX);
            self.metrics.simulated_time / runs
        }
    }

    /// Get the average number of events processed per iteration.
    #[must_use]
    pub fn average_events_processed(&self) -> f64 {
        if self.successful_runs == 0 {
            0.0
        } else {
            let events = u64_to_f64_exact(self.metrics.events_processed);
            let runs = usize_to_f64(self.successful_runs);
            events / runs
        }
    }

    /// Print the report to stderr with colors when the terminal supports it.
    ///
    /// Colour is dropped when stderr is not a TTY or `NO_COLOR` is set; the
    /// text is then identical to the report's `Display` output.
    pub fn eprint(&self) {
        super::display::eprint_report(self);
    }
}

// ---------------------------------------------------------------------------
// Display helpers
// ---------------------------------------------------------------------------

/// Widen a count to `f64` through [`u64_to_f64_exact`]: exact for every
/// count a run can reach, and never an infinity.
pub(crate) fn usize_to_f64(n: usize) -> f64 {
    u64_to_f64_exact(u64::try_from(n).unwrap_or(u64::MAX))
}

/// Format a number with comma separators (e.g., 123456 -> "123,456").
pub(crate) fn fmt_num(n: u64) -> String {
    let s = n.to_string();
    let mut result = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            result.push(',');
        }
        result.push(c);
    }
    result.chars().rev().collect()
}

/// Format a duration as a human-readable string.
pub(crate) fn fmt_duration(d: Duration) -> String {
    let total_ms = d.as_millis();
    if total_ms < 1000 {
        format!("{total_ms}ms")
    } else if total_ms < 60_000 {
        format!("{:.2}s", d.as_secs_f64())
    } else {
        let mins = d.as_secs() / 60;
        let secs = d.as_secs() % 60;
        format!("{mins}m {secs:02}s")
    }
}

/// Short human-readable label for an assertion kind.
pub(crate) fn kind_label(kind: AssertKind) -> &'static str {
    match kind {
        AssertKind::Always => "always",
        AssertKind::AlwaysOrUnreachable => "always?",
        AssertKind::Sometimes => "sometimes",
        AssertKind::Reachable => "reachable",
        AssertKind::Unreachable => "unreachable",
        AssertKind::NumericAlways => "num-always",
        AssertKind::NumericSometimes => "numeric",
        AssertKind::BooleanSometimesAll => "frontier",
    }
}

/// Sort key for grouping assertion kinds in display.
pub(crate) fn kind_sort_order(kind: AssertKind) -> u8 {
    match kind {
        AssertKind::Always => 0,
        AssertKind::AlwaysOrUnreachable => 1,
        AssertKind::Unreachable => 2,
        AssertKind::NumericAlways => 3,
        AssertKind::Sometimes => 4,
        AssertKind::Reachable => 5,
        AssertKind::NumericSometimes => 6,
        AssertKind::BooleanSometimesAll => 7,
    }
}

impl fmt::Display for SimulationReport {
    /// The plain-text report: exactly what [`SimulationReport::eprint`]
    /// prints when stderr is not a terminal, rendered by the one renderer
    /// in `display.rs` with colour off.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        super::display::fmt_report(f, self)
    }
}

#[cfg(test)]
mod tests {
    use super::SimulationReport;

    fn clean_report() -> SimulationReport {
        SimulationReport {
            iterations: 1,
            successful_runs: 1,
            seeds_used: vec![1],
            ..SimulationReport::default()
        }
    }

    /// Run-level violations fail the run even when no seed failed: gating on
    /// `seeds_failing` alone let an assertion-table overflow pass (#263).
    #[test]
    fn run_level_violations_are_failures() {
        assert!(!clean_report().is_failure());

        let mut failing_seed = clean_report();
        failing_seed.seeds_failing.push(1);
        assert!(failing_seed.is_failure());

        let mut violation = clean_report();
        violation
            .assertion_violations
            .push("assert_always!('x') failed 1 times out of 1".to_owned());
        assert!(violation.is_failure());

        let mut overflow = clean_report();
        overflow.dropped_assertion_allocations = 3;
        assert!(overflow.is_failure());

        let mut unconverged = clean_report();
        unconverged.convergence_timeout = true;
        unconverged
            .coverage_violations
            .push("never reached".to_owned());
        assert!(
            !unconverged.is_failure(),
            "coverage is the caller's choice, not a definite failure"
        );
    }

    /// A sim binary fails on a failing seed and also on a coverage gap or an
    /// unsaturated sweep (#382).
    #[test]
    fn exit_code_gates_on_coverage_and_saturation() {
        assert_eq!(clean_report().exit_code(), 0);

        let mut failing_seed = clean_report();
        failing_seed.seeds_failing.push(1);
        assert_eq!(failing_seed.exit_code(), 1);

        let mut gap = clean_report();
        gap.coverage_violations.push("never reached".to_owned());
        assert_eq!(gap.exit_code(), 1);

        let mut unsaturated = clean_report();
        unsaturated.convergence_timeout = true;
        assert_eq!(unsaturated.exit_code(), 1);
    }
}

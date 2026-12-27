//! Cross-iteration metrics and final report assembly.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::chaos::AssertionStats;
use crate::{SimulationError, SimulationResult};

use super::fault_census::{CampaignCensus, SeedCensus};
use super::fault_summary::FailedSeedReport;
use super::iteration::Iteration;
use super::report::{
    AssertionDetail, BucketSiteSummary, ExplorationReport, MetricAggregate, SaturationReport,
    SimulationMetrics, SimulationReport,
};
use super::seed_reach::SeedReach;

/// What one iteration of a campaign left for the report.
#[derive(Debug)]
pub(crate) struct SeedRun {
    iteration: Iteration,
    /// The metrics of a run that passed, or why it failed.
    outcome: Result<SimulationMetrics, String>,
    /// A stall guard stopped the run.
    stalled: bool,
    /// The always-assertions that the seed's own run violated.
    violations: Vec<String>,
    /// The fault story of a run that failed.
    story: Option<FailedSeedReport>,
    census: SeedCensus,
}

impl SeedRun {
    /// The run of `iteration` with its results and its always-violations.
    pub(crate) fn completed(
        iteration: Iteration,
        wall_time: Duration,
        results: &[SimulationResult<()>],
        violations: Vec<String>,
        mut metrics: SimulationMetrics,
    ) -> Self {
        let outcome = if results.iter().all(Result::is_ok) && violations.is_empty() {
            tracing::info!(seed = iteration.seed, "simulation iteration completed");
            metrics.wall_time = wall_time;
            Ok(metrics)
        } else {
            Err(failure_cause(results, &violations))
        };
        let stalled = results
            .iter()
            .any(|result| matches!(result, Err(SimulationError::Stall(_))));
        Self::new(iteration, outcome, stalled, violations)
    }

    /// The run of `iteration` that has no results: a stall guard gave up on
    /// it (`stall` names the guard), or it lost a workload task to a panic or
    /// a cancellation.
    pub(crate) fn lost_workload(iteration: Iteration, stall: Option<&'static str>) -> Self {
        let cause = if let Some(reason) = stall {
            format!(
                "{}, also after the shutdown: a workload task was lost",
                SimulationError::Stall(reason.to_string())
            )
        } else {
            "a workload task was lost before it returned its workload \
             (a panic or a cancellation); the workload_task_lost log line \
             names the phase and the cause"
                .to_string()
        };
        Self::new(iteration, Err(cause), stall.is_some(), Vec::new())
    }

    fn new(
        iteration: Iteration,
        outcome: Result<SimulationMetrics, String>,
        stalled: bool,
        violations: Vec<String>,
    ) -> Self {
        if let Err(cause) = &outcome {
            tracing::error!(seed = iteration.seed, %cause, "simulation iteration failed");
        }
        Self {
            iteration,
            outcome,
            stalled,
            violations,
            story: None,
            census: SeedCensus::default(),
        }
    }

    /// Whether the run failed.
    pub(crate) fn failed(&self) -> bool {
        self.outcome.is_err()
    }

    /// Keep the fault story of this failing run.
    pub(crate) fn tell(&mut self, story: FailedSeedReport) {
        self.story = Some(story);
    }

    /// Keep the faults of the seed's root run.
    pub(crate) fn count_faults(&mut self, census: SeedCensus) {
        self.census = census;
    }

    /// Turn a run that passed into a failed one, for `reason`; the first
    /// cause of a failed run is kept.
    ///
    /// Used when a second pass over the same seed — an exploration timeline,
    /// the determinism canary's replay — finds a failure the root run did not
    /// show. That pass is part of the seed's test result, so one seed with a
    /// failing continuation is one failed iteration, not one successful root
    /// plus an extra failure.
    pub(crate) fn fail(&mut self, reason: &str) {
        if self.outcome.is_ok() {
            self.outcome = Err(reason.to_string());
            tracing::error!(seed = self.iteration.seed, "{reason}");
        }
    }
}

/// The seeds of `runs`, in order.
pub(crate) fn seeds_of(runs: &[SeedRun]) -> Vec<u64> {
    runs.iter().map(|run| run.iteration.seed).collect()
}

/// Assemble the public report of a campaign from its `runs`, in any order.
///
/// Only the runs that passed count in the metrics: the counters of a failed
/// run describe a run that did not finish, so they would misreport the
/// steady state of the system.
pub(crate) fn generate_report(
    mut runs: Vec<SeedRun>,
    inputs: GenerateReportInputs,
) -> SimulationReport {
    runs.sort_by_key(|run| run.iteration.number);
    let mut report = SimulationReport {
        iterations: runs.len(),
        seeds_used: seeds_of(&runs),
        assertion_results: inputs.assertion_results,
        assertion_violations: inputs.assertion_violations,
        dropped_assertion_allocations: inputs.dropped_assertion_allocations,
        coverage_violations: inputs.coverage_violations,
        exploration: inputs.exploration,
        assertion_details: inputs.assertion_details,
        bucket_summaries: inputs.bucket_summaries,
        reach: inputs.reach,
        convergence_timeout: inputs.convergence_timeout,
        wall_clock_budget_spent: inputs.wall_clock_budget_spent,
        corpus_seeds: inputs.corpus_seeds,
        saturation: inputs.saturation,
        run_id: inputs.run_id,
        jobs: inputs.jobs,
        elapsed: inputs.elapsed,
        ..SimulationReport::default()
    };
    let mut census = CampaignCensus::default();
    let mut app_metrics = BTreeMap::new();
    for run in runs {
        let seed = run.iteration.seed;
        census.add(&run.census);
        if run.stalled {
            report.seeds_stalled.push(seed);
        }
        if !run.violations.is_empty() {
            report.seed_violations.insert(seed, run.violations);
        }
        if let Some(story) = run.story {
            report.failed_seeds.insert(seed, story);
        }
        report.individual_metrics.push(match run.outcome {
            Ok(metrics) => {
                report.successful_runs += 1;
                report.metrics.wall_time += metrics.wall_time;
                report.metrics.simulated_time += metrics.simulated_time;
                report.metrics.events_processed += metrics.events_processed;
                MetricAggregate::absorb_samples(
                    &mut app_metrics,
                    &metrics.app_metrics,
                    &metrics.app_series,
                );
                Ok(metrics)
            }
            Err(cause) => {
                report.failed_runs += 1;
                report.seeds_failing.push(seed);
                let error = SimulationError::InvalidState(format!("seed {seed} failed: {cause}"));
                // A seed can run twice: its first cause is kept.
                report.failure_causes.entry(seed).or_insert(cause);
                Err(error)
            }
        });
    }
    report.fault_census = census.tallies();
    report.families_never_struck = census.never_struck();
    report.app_metrics = app_metrics.into_values().collect();
    report
}

/// The cause of a failed iteration: the text of each distinct error, in
/// result order, then the always-assertions it violated, each by its message.
fn failure_cause(results: &[SimulationResult<()>], violations: &[String]) -> String {
    let mut causes: Vec<String> = Vec::new();
    for error in results.iter().filter_map(|result| result.as_ref().err()) {
        let text = error.to_string();
        if !causes.contains(&text) {
            causes.push(text);
        }
    }
    if !violations.is_empty() {
        let names: Vec<String> = violations.iter().map(|msg| format!("'{msg}'")).collect();
        causes.push(format!(
            "an always assertion was violated: {}",
            names.join(", ")
        ));
    }
    causes.join("; ")
}

/// The facts of a final report that belong to the campaign, not to one run.
pub(crate) struct GenerateReportInputs {
    pub(crate) run_id: u64,
    pub(crate) jobs: usize,
    pub(crate) elapsed: Duration,
    pub(crate) assertion_results: BTreeMap<String, AssertionStats>,
    pub(crate) assertion_violations: Vec<String>,
    pub(crate) dropped_assertion_allocations: u32,
    pub(crate) coverage_violations: Vec<String>,
    pub(crate) exploration: Option<ExplorationReport>,
    pub(crate) assertion_details: Vec<AssertionDetail>,
    pub(crate) bucket_summaries: Vec<BucketSiteSummary>,
    pub(crate) reach: SeedReach,
    pub(crate) convergence_timeout: bool,
    pub(crate) wall_clock_budget_spent: bool,
    pub(crate) corpus_seeds: Vec<u64>,
    pub(crate) saturation: Option<SaturationReport>,
}

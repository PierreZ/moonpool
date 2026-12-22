//! A campaign on several threads: [`run`] gives the seeds of one campaign
//! to one thread per job.
//!
//! The state of a run (the random stream, the executor, the world, the
//! buggify sites) is in its thread, so two seeds on two threads do not see
//! each other. Each thread has a [`SimulationBuilder`] of its own, because a
//! builder holds closures that need not be `Send`. The threads share two
//! things:
//!
//! - the seed sequence: a thread that is free takes the next index;
//! - the assertion table, whose counters are atomic (the explorer shares it
//!   between forked processes in the same way).
//!
//! So the seeds, the verdict of each one and the counts of the report do not
//! depend on the number of threads.
//!
//! [`main`] is the entry point of a simulation binary: it reads the command
//! line, gives each campaign to [`run`] and judges its report.

mod entry;

pub use entry::{Run, main};

use super::builder::{IterationControl, SimulationBuilder, WorkloadEntry};
use super::context::ProviderBundle;
use super::report::SimulationReport;
use crate::SimulationError;

/// The number of threads that the machine runs at once: the job count to
/// give to [`run`] for a campaign that uses the whole machine. 1 when the
/// system does not say, and on wasm.
#[must_use]
pub fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
}

/// Run the campaign that `build` describes on `jobs` threads, and return one
/// report for all its seeds.
///
/// `build` is called once on each thread and must describe the same campaign
/// each time. With one job this is `build()?.run()` on the calling thread.
///
/// The seeds and their verdicts are those of
/// [`SimulationBuilder::run`] with the same
/// [`base_seed`](SimulationBuilder::base_seed): the report lists them in the
/// order of the seed sequence, whichever thread ran them. Only the wall
/// times differ, and the log lines of the threads mix. With a
/// [`wall_clock_budget`](SimulationBuilder::wall_clock_budget), all threads
/// stop at the same deadline.
///
/// ```rust
/// # use async_trait::async_trait;
/// # use moonpool_sim::{SimContext, SimulationBuilder, SimulationResult, Workload, campaign};
/// # struct Client;
/// # #[async_trait]
/// # impl Workload for Client {
/// #     fn name(&self) -> &str { "client" }
/// #     async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> { Ok(()) }
/// # }
/// let report = campaign::run(campaign::cores(), || {
///     SimulationBuilder::new()
///         .workload_factory(|| Box::new(Client))
///         .set_iterations(100)
/// })?;
/// assert_eq!(report.iterations, 100);
/// # Ok::<(), moonpool_sim::SimulationError>(())
/// ```
///
/// # Errors
///
/// Returns [`SimulationError::InvalidConfiguration`] when `jobs` is zero, for
/// each reason of [`SimulationBuilder::run`], and with more than one job for
/// a campaign whose next step depends on the seeds before it:
/// [`until_coverage_stable`](SimulationBuilder::until_coverage_stable) (the
/// default stop rule), exploration,
/// [`corpus_file`](SimulationBuilder::corpus_file), and a
/// [`workload`](SimulationBuilder::workload) instance, which keeps its state
/// from one seed to the next.
///
/// # Panics
///
/// Panics as [`SimulationBuilder::run`] does, and when the system refuses a
/// thread. The other threads finish their seed first.
pub fn run<P: ProviderBundle>(
    jobs: usize,
    build: impl Fn() -> SimulationBuilder<P> + Sync,
) -> Result<SimulationReport, SimulationError> {
    if jobs == 0 {
        return Err(SimulationError::InvalidConfiguration(
            "campaign::run needs at least one job".into(),
        ));
    }
    let builder = build();
    if jobs > 1
        && let Some(feature) = needs_one_thread(&builder)
    {
        return Err(SimulationError::InvalidConfiguration(format!(
            "campaign::run with {jobs} jobs cannot run {feature}, because a seed then depends on \
             the seeds before it; use one job"
        )));
    }
    builder.run_on_threads(jobs, &build)
}

/// What makes the next step of this campaign depend on the seeds before it,
/// if anything does.
fn needs_one_thread<P: ProviderBundle>(builder: &SimulationBuilder<P>) -> Option<&'static str> {
    if matches!(
        builder.iteration_control,
        IterationControl::UntilCoverageStable { .. }
    ) {
        return Some("SimulationBuilder::until_coverage_stable (set_iterations gives a count)");
    }
    if builder.exploration_config.is_some() {
        return Some("exploration");
    }
    if builder.corpus_file.is_some() {
        return Some("SimulationBuilder::corpus_file");
    }
    builder
        .entries
        .iter()
        .any(|entry| matches!(entry, WorkloadEntry::Instance(..)))
        .then_some("a SimulationBuilder::workload instance (workload_factory builds a fresh one)")
}

//! Binary target for maze exploration simulation.
//!
//! Runs the maze workload under the frontier explorer, producing coverage
//! data visible to sancov instrumentation.

use std::process::ExitCode;

use moonpool_sim::campaign::{self, Run};
use moonpool_sim::{ExplorationConfig, SimulationBuilder, SimulationReport};
use moonpool_sim_examples::maze::MazeWorkload;
use moonpool_sim_examples::support::explored;

/// Fail unless the exploration found the planted bug. Running a timeline is
/// not enough: an exploration that expands one level and stalls must not
/// pass.
fn found_the_bug(report: &SimulationReport) -> Result<(), String> {
    let exploration = explored(report)?;
    if exploration.bugs_found == 0 {
        return Err(format!(
            "exploration ran {} timelines but never reached the planted bug",
            exploration.total_timelines
        ));
    }
    Ok(())
}

fn main() -> ExitCode {
    campaign::main([Run::new("maze", || {
        SimulationBuilder::new()
            .workload_factory(|| Box::new(MazeWorkload::default()))
            .enable_exploration(ExplorationConfig {
                workers: 0,
                // The planted bug is found or missed per root seed, and the root
                // seed is fresh every run: at 600 timelines about one run in
                // five missed it (5 and 7 in 30 sancov runs locally); 2400 missed
                // 0 in 40 and still finishes in under 20s.
                max_runs_per_seed: 2400,
                branching_factor: 4,
                max_frontier: 512,
                max_recipe_len: 32,
            })
            .set_iterations(2)
    })
    .verdict(found_the_bug)])
}

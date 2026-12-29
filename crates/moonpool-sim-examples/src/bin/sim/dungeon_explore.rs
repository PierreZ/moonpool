//! Binary target for dungeon exploration simulation.
//!
//! Runs the dungeon workload under the frontier explorer, producing coverage
//! data visible to sancov instrumentation. The explorer runs in process
//! (`workers: 0`), so the result is a function of the base seed: with forked
//! workers the faster of two timelines wins each novelty latch, and the same
//! base seed then explored differently on CI and on a laptop (#708).

use std::process::ExitCode;

use moonpool_sim::campaign::{self, Run};
use moonpool_sim::{ExplorationConfig, SimulationBuilder, SimulationReport};
use moonpool_sim_examples::dungeon::DungeonWorkload;
use moonpool_sim_examples::support::explored;

/// The shallowest dungeon level a healthy exploration must reach when it does
/// not find the treasure outright. Runs at this budget reach levels 7 to 10 of
/// the 10-level dungeon, so a stall at or before level 4 is a regression in
/// the explorer's guidance, not seed variance.
const LEVEL_FLOOR: i64 = 5;

/// The numeric assertion whose watermark is the deepest level reached.
const LEVEL: &str = "dungeon level reached";

/// Fail unless the exploration found the planted bug or reached
/// [`LEVEL_FLOOR`]. The bug is deep enough that this budget does not
/// reliably reach it, so the depth is the regression signal.
fn deep_enough(report: &SimulationReport) -> Result<(), String> {
    let exploration = explored(report)?;
    if exploration.bugs_found > 0 {
        return Ok(());
    }
    let watermark = report
        .site(LEVEL)
        .ok_or_else(|| format!("exploration never evaluated \"{LEVEL}\""))?
        .watermark;
    if watermark < LEVEL_FLOOR {
        return Err(format!(
            "exploration ran {} timelines, found no bug, and drove \"{LEVEL}\" only to {watermark} (floor {LEVEL_FLOOR})",
            exploration.total_timelines
        ));
    }
    Ok(())
}

fn main() -> ExitCode {
    campaign::main([Run::new("dungeon", || {
        SimulationBuilder::new()
            .workload_factory(|| Box::new(DungeonWorkload::default()))
            .enable_exploration(ExplorationConfig {
                workers: 0,
                max_runs_per_seed: 24_000,
                branching_factor: 4,
                max_frontier: 1024,
                max_recipe_len: 64,
            })
            .set_iterations(3)
    })
    .verdict(deep_enough)])
}

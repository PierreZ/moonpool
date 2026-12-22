//! Binary target for the operator simulation.
//!
//! A workload racks and decommissions nodes through `ctx.deployment()` while
//! a client pings them, under process attrition.

use std::process::ExitCode;
use std::time::Duration;

use moonpool_sim::campaign::{self, Run};
use moonpool_sim::{AttritionScope, LocalityConfig, SimulationBuilder};
use moonpool_sim_examples::operator::{OperatorWorkload, PingWorkload, RackNode};
use moonpool_sim_examples::support::reboot_attrition;

fn main() -> ExitCode {
    campaign::main([Run::new("operator", || {
        SimulationBuilder::new()
            .cluster(LocalityConfig::new(1, 2, 2, 1), || Box::new(RackNode))
            .workload_factory(|| Box::new(OperatorWorkload))
            .workload_factory(|| Box::new(PingWorkload))
            .enable_chaos([reboot_attrition(AttritionScope::PerProcess)])
            .chaos_duration(Duration::from_secs(15))
            .max_spawns(8)
            .set_iterations(20)
    })])
}

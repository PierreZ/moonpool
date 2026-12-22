//! Binary target for the failure-domain topology simulation.
//!
//! Runs a 3-datacenter × 3-zone × 3-machine cluster (two processes per machine)
//! under machine-scoped attrition, so collocated processes reboot together.

use std::process::ExitCode;
use std::time::Duration;

use moonpool_sim::campaign::{self, Run};
use moonpool_sim::{AttritionScope, LocalityConfig, SimulationBuilder};
use moonpool_sim_examples::support::reboot_attrition;
use moonpool_sim_examples::topology::{PROCESSES_PER_MACHINE, TopologyProcess, TopologyWorkload};

fn main() -> ExitCode {
    campaign::main([Run::new("topology", || {
        SimulationBuilder::new()
            .cluster(LocalityConfig::new(3, 3, 3, PROCESSES_PER_MACHINE), || {
                Box::new(TopologyProcess)
            })
            .workload_factory(|| Box::new(TopologyWorkload))
            .enable_chaos([reboot_attrition(AttritionScope::PerMachine)])
            .chaos_duration(Duration::from_secs(10))
            .set_iterations(20)
    })])
}

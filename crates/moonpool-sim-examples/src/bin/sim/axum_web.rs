//! Binary target for axum web service simulation.
//!
//! Runs an axum web service with fault-injectable in-memory store under
//! deterministic simulation with chaos injection.

use std::process::ExitCode;

use moonpool_sim::SimulationBuilder;
use moonpool_sim::campaign::{self, Run};
use moonpool_sim_examples::axum_web::{WebProcess, WebWorkload};

fn main() -> ExitCode {
    campaign::main([Run::new("axum-web", || {
        SimulationBuilder::new()
            .processes(1, || Box::new(WebProcess))
            .workload_factory(|| Box::new(WebWorkload))
            .set_iterations(50)
    })])
}

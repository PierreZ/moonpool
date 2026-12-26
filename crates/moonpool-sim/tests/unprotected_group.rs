//! Nobody protects an `Unprotected` group, whatever its code declares: a harness
//! can stop all of its machines, and no check of the engine is red.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_sim::{
    FaultContext, FaultInjector, GroupFaults, Keep, Process, SimContext, SimulationBuilder,
    SimulationReport, SimulationResult, TimeProvider, Workload, shard,
};

const MACHINES: [&str; 3] = ["10.0.1.1", "10.0.1.2", "10.0.1.3"];

/// Declares that the group needs each of its machines.
struct Machine;

#[async_trait]
impl Process for Machine {
    fn name(&self) -> &'static str {
        "machine"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        shard!("log", keep = Keep::All, members = MACHINES);
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

struct Wait;

#[async_trait]
impl Workload for Wait {
    fn name(&self) -> &'static str {
        "wait"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let _ = ctx.time().sleep(Duration::from_secs(20)).await;
        Ok(())
    }
}

/// Stops each machine, one after the other, and notes which ones are down.
struct StopAll(Arc<Mutex<Vec<bool>>>);

#[async_trait]
impl FaultInjector for StopAll {
    fn name(&self) -> &'static str {
        "stop all"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        ctx.sleep(Duration::from_secs(1)).await?;
        for ip in MACHINES {
            ctx.crash(ip)?;
            ctx.sleep(Duration::from_secs(1)).await?;
        }
        *self.0.lock().expect("no panic") = MACHINES.iter().map(|ip| ctx.is_dead(ip)).collect();
        Ok(())
    }
}

/// Whether each machine is down, after a harness stopped all of them.
fn stop_all(faults: GroupFaults) -> (Vec<bool>, SimulationReport) {
    let down = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&down);
    let report = SimulationBuilder::new()
        .processes(MACHINES.len(), || Box::new(Machine))
        .faults(faults)
        .workload(Wait)
        .fault_factory(move || Box::new(StopAll(Arc::clone(&seen))))
        .chaos_duration(Duration::from_secs(5))
        .set_iterations(1)
        .set_debug_seeds(vec![42])
        .run()
        .expect("the configuration is valid");
    let down = down.lock().expect("no panic").clone();
    (down, report)
}

#[test]
fn an_unprotected_group_loses_every_machine() {
    let (down, report) = stop_all(GroupFaults::Unprotected);
    assert_eq!(down, [true; 3]);
    assert_eq!(report.failed_runs, 0, "{:?}", report.assertion_violations);
}

/// The same code in a group that it protects.
#[test]
fn a_dynamic_group_keeps_what_its_code_declares() {
    let (down, report) = stop_all(GroupFaults::Dynamic);
    assert_eq!(down, [false; 3]);
    assert_eq!(report.failed_runs, 0, "{:?}", report.assertion_violations);
}

/// The default protects what the code declares too.
#[test]
fn a_random_group_keeps_what_its_code_declares() {
    let (down, report) = stop_all(GroupFaults::Random);
    assert_eq!(down, [false; 3]);
    assert_eq!(report.failed_runs, 0, "{:?}", report.assertion_violations);
}

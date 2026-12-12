//! Regression: a kill that leaves the disk alone (a restart in place, a
//! graceful reboot whose grace ran out) ends the boot's I/O still in flight.
//!
//! The kill drops the boot's futures. Its storage operations used to stay
//! in flight, detached, and land later, in the lifetime of the next boot:
//! a file the dead boot was creating appeared while the new boot listed or
//! formatted the same directory (paros journal-sim, 2026-12-12). A real
//! kernel settles a process's system calls before the process is gone, so
//! an operation either took effect before the kill or never does.

use std::time::Duration;

use async_trait::async_trait;
use moonpool_core::{OpenOptions, RandomProvider, StorageProvider};
use moonpool_sim::{
    FaultContext, FaultInjector, Process, SimContext, SimulationBuilder, SimulationError,
    SimulationResult, TimeProvider, Workload, assert_always, assert_sometimes,
};

const DIR: &str = "files";
const ISSUED: &str = "creates issued";
const DONE: &str = "creates done";
const BOOTS: &str = "boots";

fn io(error: &std::io::Error) -> SimulationError {
    SimulationError::InvalidState(error.to_string())
}

/// The first boot creates files `0`, `1`, ... one after the other, and
/// counts each create before it is issued and after it returned. A later
/// boot checks that no create the first boot left in flight ever lands.
///
/// The check needs the simulation with no CPU model: then the process sees
/// each finished create before the next event, so a create that landed is
/// always counted done before a kill can strike.
struct CreatingProcess;

#[async_trait]
impl Process for CreatingProcess {
    fn name(&self) -> &'static str {
        "creating_process"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let state = ctx.state().clone();
        let boots: u64 = state.get(BOOTS).unwrap_or(0);
        state.publish(BOOTS, boots + 1);
        let storage = ctx.storage().clone();
        if boots == 0 {
            storage.create_dir_all(DIR).await.map_err(|e| io(&e))?;
            for i in 0_u64.. {
                state.publish(ISSUED, i + 1);
                let file = storage
                    .open(&format!("{DIR}/{i}"), OpenOptions::create_write())
                    .await
                    .map_err(|e| io(&e))?;
                drop(file);
                state.publish(DONE, i + 1);
            }
            return Ok(());
        }
        let issued: u64 = state.get(ISSUED).unwrap_or(0);
        let done: u64 = state.get(DONE).unwrap_or(0);
        assert_sometimes!(issued > done, "a kill left a create in flight");
        // Long enough for any create of the first boot to complete.
        for _ in 0..3 {
            let names = storage.list_dir(DIR).await.map_err(|e| io(&e))?;
            let landed = names
                .iter()
                .filter_map(|name| name.parse::<u64>().ok())
                .all(|i| i < done);
            assert_always!(landed, "no create of a killed boot lands after it");
            if ctx.time().sleep(Duration::from_millis(20)).await.is_err() {
                break;
            }
        }
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

/// Keeps the run alive long enough for the script to play out.
struct PatientWorkload;

#[async_trait]
impl Workload for PatientWorkload {
    fn name(&self) -> &'static str {
        "patient"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.time()
            .sleep(Duration::from_millis(500))
            .await
            .map_err(|e| SimulationError::InvalidState(format!("sleep failed: {e}")))?;
        Ok(())
    }
}

/// Restarts the running process in place once, while it creates files.
struct RestartOnce;

#[async_trait]
impl FaultInjector for RestartOnce {
    fn name(&self) -> &'static str {
        "restart_once"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        let target = ctx.process_ips()[0].clone();
        let pause = 2 + ctx.random().random_range(0..20_u64);
        if ctx
            .time()
            .sleep(Duration::from_millis(pause))
            .await
            .is_err()
        {
            return Ok(());
        }
        ctx.restart(&target)?;
        Ok(())
    }
}

#[test]
fn a_restart_in_place_lands_none_of_the_old_boots_io() {
    let report = SimulationBuilder::new()
        .processes(1, || Box::new(CreatingProcess))
        .workload_factory(|| Box::new(PatientWorkload))
        .fault_factory(|| Box::new(RestartOnce))
        .chaos_duration(Duration::from_secs(1))
        .set_iterations(30)
        .run()
        .expect("simulation configuration is valid");
    assert!(
        report.assertion_violations.is_empty(),
        "{:?}",
        report.assertion_violations
    );
    assert_eq!(report.failed_runs, 0, "a killed boot's create landed later");
    let in_flight = report
        .assertion_results
        .get("a kill left a create in flight")
        .map_or(0, |stats| stats.successes);
    assert!(
        in_flight > 0,
        "no seed killed the boot with a create in flight"
    );
}

//! The fault engine's own checks make a run red:
//!
//! - **never beyond the rule**: damage that nobody judged takes a shard
//!   below its rule, and the step check fails the run;
//! - **it settles**: the code stops two of three copies of a shard itself
//!   (the engine records that, and does not judge it), nobody restarts
//!   them, and the check at the end of the faults fails the run.
//!
//! The same run with nothing planted stays green.

use std::time::Duration;

use async_trait::async_trait;
use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::{
    GroupFaults, Keep, Process, RebootKind, SimContext, SimulationBuilder, SimulationReport,
    SimulationResult, TimeProvider, Workload,
};

/// What a replica does once its copy is durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plant {
    Nothing,
    /// The first two replicas damage their own copy past the engine.
    DamageNobodyJudged,
    /// The first two replicas stop themselves and stay down.
    StopTwo,
}

/// One of three replicas of a `Static(Keep::Majority)` group.
struct Replica(Plant);

#[async_trait]
impl Process for Replica {
    fn name(&self) -> &'static str {
        "replica"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let file = ctx
            .storage()
            .open("data", OpenOptions::create_write())
            .await?;
        file.write_at(0, &[7; 512]).await?;
        file.sync_all().await?;
        ctx.storage().sync_dir(".").await?;
        let first_two = ctx.my_ip().ends_with(".1") || ctx.my_ip().ends_with(".2");
        if first_two && ctx.time().sleep(Duration::from_secs(1)).await.is_ok() {
            match self.0 {
                Plant::Nothing => {}
                Plant::DamageNobodyJudged => {
                    ctx.storage().corrupt_bytes_unjudged("data", 0..512)?;
                }
                Plant::StopTwo => ctx.crash_self(RebootKind::Crash, None)?,
            }
        }
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

/// Keeps the run going for five seconds.
struct Wait;

#[async_trait]
impl Workload for Wait {
    fn name(&self) -> &'static str {
        "wait"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let _ = ctx.time().sleep(Duration::from_secs(5)).await;
        Ok(())
    }
}

fn run(plant: Plant) -> SimulationReport {
    SimulationBuilder::new()
        .processes(3, move || Box::new(Replica(plant)))
        .faults(GroupFaults::Static(Keep::Majority))
        .workload(Wait)
        .set_iterations(1)
        .set_debug_seeds(vec![5])
        .run()
        .expect("simulation configuration is valid")
}

/// Whether some violation of `report` names `message`.
fn names(report: &SimulationReport, message: &str) -> bool {
    report
        .assertion_violations
        .iter()
        .any(|violation| violation.contains(message))
}

#[test]
fn nothing_planted_stays_green() {
    let report = run(Plant::Nothing);
    assert_eq!(report.failed_runs, 0, "{:?}", report.assertion_violations);
    // The report holds the group's shard: always room for one loss.
    let metrics = report.individual_metrics[0]
        .as_ref()
        .expect("the run passed");
    let shard = metrics.shards.get("group replica").expect("reported");
    assert!(shard.room[1] > Duration::ZERO, "{shard:?}");
    assert_eq!(shard.room[0], Duration::ZERO, "{shard:?}");
}

#[test]
fn damage_nobody_judged_breaks_the_rule_and_the_run_is_red() {
    let report = run(Plant::DamageNobodyJudged);
    assert_eq!(report.failed_runs, 1);
    assert!(
        names(&report, "no shard goes below its rule"),
        "{:?}",
        report.assertion_violations
    );
}

#[test]
fn copies_the_code_stops_for_good_never_settle_and_the_run_is_red() {
    let report = run(Plant::StopTwo);
    assert_eq!(report.failed_runs, 1);
    assert!(
        !names(&report, "no shard goes below its rule"),
        "the code stopped its own copies: the step check records it: {:?}",
        report.assertion_violations
    );
    assert!(
        names(&report, "every shard is back"),
        "{:?}",
        report.assertion_violations
    );
}

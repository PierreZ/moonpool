//! The fault engine's own checks make a run red:
//!
//! - **never beyond the rule**: damage that nobody judged takes a shard
//!   below its rule, and the step check fails the run;
//! - **it settles**: the code stops two of three copies of a shard itself
//!   (the engine records that, and does not judge it), nobody restarts
//!   them, and the check at the end of the faults fails the run;
//! - **it settles in the quiet tail**: in a run whose `check()` runs on
//!   the live processes, the code heals a shard during `check()`, and the
//!   check judges once `check()` returned.
//!
//! The same run with nothing planted stays green.

use std::time::Duration;

use async_trait::async_trait;
use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::{
    GroupFaults, Keep, Process, RebootKind, SimContext, SimulationBuilder, SimulationReport,
    SimulationResult, TimeProvider, Workload, record, shard,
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

/// Keeps the run going for five seconds, and its `check()` for three.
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

    async fn check(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let _ = ctx.time().sleep(Duration::from_secs(3)).await;
        Ok(())
    }
}

/// One of three replicas of the shard `s`, whose records the code names.
/// The first replica writes its record and holds `s` alone. Near the end
/// of the run it lists all three: the two others hold no record yet, so
/// `s` is below its rule, by the code's own call. They write their record
/// one second into `check()`.
struct Late;

/// Write the record of replica `id` of `s`, durable.
async fn write_record(ctx: &SimContext, id: u64) -> SimulationResult<()> {
    let file = ctx
        .storage()
        .open("data", OpenOptions::create_write())
        .await?;
    record!("s", id, [("data", 0..512)]);
    file.write_at(0, &[7; 512]).await?;
    file.sync_all().await?;
    ctx.storage().sync_dir(".").await?;
    Ok(())
}

#[async_trait]
impl Process for Late {
    fn name(&self) -> &'static str {
        "late"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let me = ctx.my_ip().to_string();
        let ip = |last: u8| format!("10.0.1.{last}");
        if me == ip(1) {
            shard!("s", keep = Keep::AtLeast(1), members = vec![me.clone()]);
            write_record(ctx, 1).await?;
            if ctx.time().sleep(Duration::from_millis(4500)).await.is_ok() {
                shard!(
                    "s",
                    keep = Keep::Majority,
                    members = vec![ip(1), ip(2), ip(3)]
                );
            }
        } else if ctx.time().sleep(Duration::from_secs(6)).await.is_ok() {
            let id = if me == ip(2) { 2 } else { 3 };
            write_record(ctx, id).await?;
        }
        ctx.shutdown().cancelled().await;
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
fn a_shard_the_code_heals_during_a_live_check_settles() {
    let report = SimulationBuilder::new()
        .processes(3, || Box::new(Late))
        .faults(GroupFaults::Dynamic)
        .workload(Wait)
        .chaos_duration(Duration::from_mins(10))
        .chaos_until_run_ends()
        .set_iterations(1)
        .set_debug_seeds(vec![5])
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(report.failed_runs, 0, "{:?}", report.assertion_violations);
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

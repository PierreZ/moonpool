//! `shard!` with an epoch and a list of sets, and the run-scoped store of
//! `moonpool_buggify::run`, through the builder.
//!
//! Each machine declares shard `log` at its boot with its own epoch (the
//! last byte of its IP), as leaders of rising ballots would: the call of a
//! lower epoch that comes after a higher one is dropped. The workload then
//! declares three sets at a higher epoch, checks that the engine keeps all
//! of them, and counts its own calls in the run store, which every run
//! starts empty.

use std::time::Duration;

use async_trait::async_trait;
use moonpool_sim::{
    GroupFaults, Keep, Process, SimContext, SimulationBuilder, SimulationError, SimulationResult,
    TimeProvider, Workload, shard,
};

/// The machines of the group, by IP.
const MACHINES: [&str; 3] = ["10.0.1.1", "10.0.1.2", "10.0.1.3"];

/// A machine: it declares `log` once, at the epoch of its last IP byte.
struct Machine;

#[async_trait]
impl Process for Machine {
    fn name(&self) -> &'static str {
        "machine"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let me = ctx.my_ip().to_string();
        let epoch: u64 = me
            .rsplit('.')
            .next()
            .and_then(|last| last.parse().ok())
            .unwrap_or_default();
        shard!("log", keep = Keep::Majority, members = [me], epoch = epoch);
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

/// The workload's count of its own calls in this run.
#[derive(Default)]
struct Calls(u32);

/// Declares three sets, then checks what the engine kept.
struct Declarer;

impl Declarer {
    fn fail(message: String) -> SimulationError {
        SimulationError::InvalidState(message)
    }
}

#[async_trait]
impl Workload for Declarer {
    fn name(&self) -> &'static str {
        "declarer"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let fresh = moonpool_sim::run::with(|calls: &mut Calls| {
            calls.0 += 1;
            calls.0
        });
        if fresh != Some(1) {
            return Err(Self::fail(format!(
                "the run store must start empty in every run and be live in one: {fresh:?}"
            )));
        }
        let _ = ctx.time().sleep(Duration::from_secs(1)).await;
        // Every machine booted and declared; the highest epoch won.
        let shards = ctx.shards();
        let members = shards.get("log").map(|s| s.members().to_vec());
        let declared = shards.events().len();
        let dropped = shards.counts().stale;
        let expected_stale = shards
            .events()
            .iter()
            .scan(0u128, |highest, event| {
                let epoch = event.epoch.unwrap_or_default();
                let dropped = epoch < *highest;
                *highest = (*highest).max(epoch);
                Some(dropped)
            })
            .filter(|dropped| *dropped)
            .count();
        if declared != 3 || usize::try_from(dropped).ok() != Some(expected_stale) {
            return Err(Self::fail(format!(
                "3 calls, {expected_stale} below the highest epoch; got {declared} calls, {dropped} dropped"
            )));
        }
        let addresses: Option<Vec<String>> =
            members.map(|m| m.iter().map(|r| r.address().to_string()).collect());
        if addresses != Some(vec![MACHINES[2].to_string()]) {
            return Err(Self::fail(format!(
                "the call of epoch 3 holds the truth: {addresses:?}"
            )));
        }
        // Three sets at a higher epoch: each keeps a majority.
        shard!(
            "log",
            sets = [&MACHINES[..2], &MACHINES[1..], &MACHINES[..]],
            epoch = 10u64
        );
        let log = ctx
            .shards()
            .get("log")
            .ok_or_else(|| Self::fail("log is declared".into()))?;
        if log.sets.len() != 3 || !log.is_moving() || log.replicas().len() != 3 {
            return Err(Self::fail(format!("three sets: {:?}", log.sets)));
        }
        // A late call of epoch 9 changes nothing.
        shard!("log", members = [MACHINES[0]], epoch = 9u64);
        let after = ctx.shards();
        if after.get("log").map(|s| s.sets.len()) != Some(3) || after.counts().stale < 1 {
            return Err(Self::fail("a call of epoch 9 after 10 is dropped".into()));
        }
        moonpool_sim::run::with(|calls: &mut Calls| calls.0 += 1);
        Ok(())
    }
}

#[test]
fn a_late_lower_epoch_is_dropped_and_every_set_holds() {
    let report = SimulationBuilder::new()
        .processes(3, || Box::new(Machine))
        .faults(GroupFaults::Dynamic)
        .workload(Declarer)
        .set_iterations(4)
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(report.failed_runs, 0, "{:?}", report.assertion_violations);
    assert_eq!(report.successful_runs, 4);
}

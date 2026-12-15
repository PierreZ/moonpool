//! A wipe the engine admitted, and that has not landed yet, must not land on
//! a copy that a later declaration needs.
//!
//! The run: shard `log` lives on one node (`10.0.1.1`), with a majority rule.
//! A spare (`10.0.1.2`) holds no copy, so the engine admits a wipe of it.
//! Before the wipe lands, the code starts a move `{1} -> {1, 2}`, which needs
//! both copies. Had the wipe landed, the move would need a copy that is gone
//! for good: the engine would have broken the shard beyond repair. The
//! declaration cancels the wipe, and the kill lands as a crash that keeps
//! the spare's disk.
//!
//! This is the moonpool side of the paros journal-sim seed `wipe
//! 9096837425014767766`, where the operator booked a spare the engine had
//! just decided to wipe.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::{
    FaultContext, FaultInjector, GroupFaults, Keep, Process, RebootKind, SimContext,
    SimulationBuilder, SimulationError, SimulationResult, TimeProvider, Workload, shard,
};

/// The node that holds the shard from the start.
const NODE: &str = "10.0.1.1";

/// The spare the move adds.
const SPARE: &str = "10.0.1.2";

/// The file each machine writes at its first boot: it survives a crash and
/// a wipe erases it.
const MARK: &str = "mark";

/// What each boot of each machine found on its disk: `(ip, had the mark)`.
type Boots = Arc<Mutex<Vec<(String, bool)>>>;

/// A machine: it writes its mark once, and the node declares the shard.
struct Machine {
    boots: Boots,
}

impl Machine {
    async fn write_mark(ctx: &SimContext) -> std::io::Result<()> {
        let file = ctx
            .storage()
            .open(MARK, OpenOptions::create_write())
            .await?;
        file.write_at(0, b"mark").await?;
        file.sync_all().await?;
        ctx.storage().sync_dir(".").await
    }
}

#[async_trait]
impl Process for Machine {
    fn name(&self) -> &'static str {
        "machine"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let me = ctx.my_ip().to_string();
        let had_mark = ctx.storage().exists(MARK).await.unwrap_or(false);
        self.boots
            .lock()
            .expect("boots lock")
            .push((me.clone(), had_mark));
        if !had_mark {
            Self::write_mark(ctx)
                .await
                .map_err(|e| SimulationError::InvalidState(format!("mark: {e}")))?;
        }
        if me == NODE && !had_mark {
            shard!("log", keep = Keep::Majority, members = [NODE]);
            ctx.state().publish("declared", true);
        }
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

/// Wipes the spare, then starts the move that adds it before the wipe
/// lands, and ends the move once the spare runs again.
struct WipeThenBook;

#[async_trait]
impl FaultInjector for WipeThenBook {
    fn name(&self) -> &'static str {
        "wipe_then_book"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        let sleep = |ms| async move {
            ctx.time()
                .sleep(Duration::from_millis(ms))
                .await
                .map_err(|e| SimulationError::InvalidState(format!("sleep: {e}")))
        };
        // Both machines boot and write their mark, and the node declares.
        while !ctx.state().get::<bool>("declared").unwrap_or(false) {
            sleep(50).await?;
        }
        sleep(500).await?;
        // The spare holds no copy: the engine admits its wipe. The kill
        // lands a tick later.
        ctx.reboot_with_delays(SPARE, RebootKind::CrashAndWipe, &(100..101), &(0..1))?;
        // In that tick, the code books the spare.
        shard!("log", members = [NODE], next = [NODE, SPARE]);
        // The spare comes back; the move ends.
        sleep(1000).await?;
        shard!("log", members = [NODE, SPARE]);
        ctx.state().publish("moved", true);
        Ok(())
    }
}

/// Keeps the run alive past the script.
struct Wait;

#[async_trait]
impl Workload for Wait {
    fn name(&self) -> &'static str {
        "wait"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let _ = ctx.time().sleep(Duration::from_secs(10)).await;
        Ok(())
    }

    async fn check(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        if !ctx.state().get::<bool>("moved").unwrap_or(false) {
            return Err(SimulationError::InvalidState(
                "the script did not end the move".into(),
            ));
        }
        Ok(())
    }
}

#[test]
fn a_declaration_cancels_a_wipe_that_would_land_on_a_needed_copy() {
    for seed in [1, 2, 3, 4] {
        let boots: Boots = Arc::default();
        let factory_boots = Arc::clone(&boots);
        let report = SimulationBuilder::new()
            .processes(2, move || {
                Box::new(Machine {
                    boots: Arc::clone(&factory_boots),
                })
            })
            .faults(GroupFaults::Dynamic)
            .workload(Wait)
            .fault_factory(|| Box::new(WipeThenBook))
            .chaos_duration(Duration::from_secs(5))
            .set_iterations(1)
            .set_debug_seeds(vec![seed])
            .run()
            .expect("simulation configuration is valid");
        assert_eq!(
            report.failed_runs, 0,
            "seed {seed}: {:?}",
            report.assertion_violations
        );
        let boots = boots.lock().expect("boots lock").clone();
        let spare: Vec<bool> = boots
            .iter()
            .filter(|(ip, _)| ip == SPARE)
            .map(|(_, had_mark)| *had_mark)
            .collect();
        assert_eq!(
            spare,
            [false, true],
            "seed {seed}: the spare boots twice and keeps its disk across the cancelled wipe: {boots:?}"
        );
    }
}

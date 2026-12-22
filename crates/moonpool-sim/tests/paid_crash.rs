//! A crash the engine paid for, after a disk error, must not tear a copy
//! that a later declaration needs.
//!
//! The run: the shard `log` lives on three machines with a majority rule. A
//! sync fails on one of them (`10.0.1.1`): the engine admits the error at
//! the price of the crash the code may answer it with, since two copies of
//! three stay whole. Before it crashes, the code writes again and declares
//! that the shard needs all three copies. A crash that tore the writes would
//! take a copy that nobody may lose, for a fault the engine judged on another
//! rule. The crash then lands as a kill that keeps the page cache.
//!
//! This is the moonpool side of the paros journal-sim seed `top
//! 7423444974087541298`, where a node crashed on a disk error after the
//! journal had put it in a set that needs every copy.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::{
    Chaos, ChaosMode, GroupFaults, Keep, Process, RebootKind, SimContext, SimulationBuilder,
    SimulationResult, StorageFault, StorageFaultMask, TimeProvider, Workload, shard,
};

/// The machine whose disk fails.
const NODE: &str = "10.0.1.1";

const MEMBERS: [&str; 3] = [NODE, "10.0.1.2", "10.0.1.3"];

const SECTOR: usize = 512;
const SECTORS: usize = 16;
const OLD: u8 = 0x11;
const NEW: u8 = 0x22;

/// For each seed that crashed: whether the sectors written before the crash
/// are all there after it.
type Kept = Arc<Mutex<Vec<bool>>>;

/// A machine; [`NODE`] crashes itself at its first failed sync.
struct Machine {
    /// The rule the code declares between the failed sync and its crash.
    then: Keep,
    kept: Kept,
}

#[async_trait]
impl Process for Machine {
    fn name(&self) -> &'static str {
        "machine"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        if ctx.my_ip() == NODE {
            if ctx.state().get::<bool>("crashed").unwrap_or(false) {
                let file = ctx
                    .storage()
                    .open("data", OpenOptions::read_write())
                    .await?;
                let mut bytes = vec![0; SECTOR * SECTORS];
                file.read_at(0, &mut bytes).await?;
                self.kept
                    .lock()
                    .expect("kept lock")
                    .push(bytes.iter().all(|byte| *byte == NEW));
                file.sync_all().await?;
            } else {
                shard!("log", keep = Keep::Majority, members = MEMBERS);
                let file = ctx
                    .storage()
                    .open("data", OpenOptions::create_write())
                    .await?;
                ctx.storage().sync_dir(".").await?;
                file.write_at(0, &[OLD; SECTOR * SECTORS]).await?;
                // A copy that never became durable costs nothing when a
                // crash tears it: such a seed shows nothing.
                file.sync_all().await?;
                while file.sync_all().await.is_ok() {
                    file.write_at(0, &[OLD; SECTOR * SECTORS]).await?;
                }
                shard!("log", keep = self.then, members = MEMBERS);
                file.write_at(0, &[NEW; SECTOR * SECTORS]).await?;
                ctx.state().publish("crashed", true);
                ctx.crash_self(RebootKind::Crash, Some(Duration::from_millis(10)))?;
            }
        }
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

/// Keeps the run alive past the crash.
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
}

/// Runs 40 seeds where the code declares the rule `then` before its crash,
/// and answers, for each seed that crashed, whether the crash tore nothing.
fn crashes(then: Keep) -> Vec<bool> {
    let kept = Kept::default();
    let machines = Arc::clone(&kept);
    let report = SimulationBuilder::new()
        .processes(3, move || {
            Box::new(Machine {
                then,
                kept: Arc::clone(&machines),
            })
        })
        .faults(GroupFaults::Dynamic)
        .workload(Wait)
        .enable_chaos([Chaos::Storage(ChaosMode::Random)])
        .storage_fault_mask(StorageFaultMask::none().with(StorageFault::SyncFailure))
        .tune_storage_chaos(|config| config.sync_failure_probability = 0.3)
        .chaos_duration(Duration::from_secs(5))
        .set_iterations(40)
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(report.failed_runs, 0, "{:?}", report.assertion_violations);
    let kept = kept.lock().expect("kept lock").clone();
    assert!(kept.len() > 10, "many seeds crash: {kept:?}");
    kept
}

#[test]
fn a_paid_crash_tears_no_copy_that_a_later_declaration_needs() {
    let kept = crashes(Keep::All);
    assert!(kept.iter().all(|kept| *kept), "{kept:?}");
}

#[test]
fn a_paid_crash_tears_a_copy_that_the_rule_can_lose() {
    let kept = crashes(Keep::Majority);
    assert!(kept.contains(&false), "crash physics: {kept:?}");
}

//! A crash is judged on the disk at the moment it is decided, and the kill
//! lands one scheduler tick later. What the process does to its disk in that
//! tick must not reach it: the crash would cost bytes that nobody judged.
//!
//! The run: shard `log` needs every copy, and each disk is clean, so a crash
//! costs nothing and the engine admits it. The process then writes over its
//! synced bytes before the kill lands, and the engine reads the disks in the
//! same tick, to judge the crash of a second machine. Did the write count,
//! the shard would lose a copy that no fault explains.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::{
    Chaos, ChaosMode, FaultContext, FaultInjector, GroupFaults, Keep, Process, SimContext,
    SimulationBuilder, SimulationError, SimulationResult, StorageFaultMask, TimeProvider, Workload,
    shard,
};
use tokio::sync::Notify;

/// The machine that crashes.
const NODE: &str = "10.0.1.1";
/// The machine that crashes in the same tick.
const SECOND: &str = "10.0.1.2";
const MEMBERS: [&str; 3] = [NODE, SECOND, "10.0.1.3"];

const SECTOR: usize = 512;
const SECTORS: usize = 16;
const OLD: u8 = 0x11;
const NEW: u8 = 0x22;

/// What the process does to its disk once its crash is decided.
#[derive(Debug, Clone, Copy)]
enum Late {
    Write,
    Truncate,
    Delete,
}

/// For each seed: whether the machine found its synced bytes after the crash.
type Kept = Arc<Mutex<Vec<bool>>>;

struct Machine {
    late: Late,
    decided: Arc<Notify>,
    kept: Kept,
}

impl Machine {
    /// Runs until the crash ends it.
    async fn first_boot(&self, ctx: &SimContext) -> std::io::Result<()> {
        let storage = ctx.storage();
        let file = storage.open("data", OpenOptions::create_write()).await?;
        file.write_at(0, &[OLD; SECTOR * SECTORS]).await?;
        file.sync_all().await?;
        storage.sync_dir(".").await?;
        shard!("log", keep = Keep::All, members = MEMBERS);
        ctx.state().publish("ready", true);
        self.decided.notified().await;
        match self.late {
            Late::Write => {
                file.write_at(0, &[NEW; SECTOR * SECTORS]).await?;
            }
            Late::Truncate => file.set_len(0).await?,
            Late::Delete => storage.delete("data").await?,
        }
        panic!("the crash is decided: {:?} never answers", self.late);
    }

    /// Reads what the crash left, and writes again: the disk of the new boot
    /// takes changes.
    async fn second_boot(&self, ctx: &SimContext) -> std::io::Result<()> {
        let file = ctx
            .storage()
            .open("data", OpenOptions::read_write())
            .await?;
        let mut bytes = vec![0; SECTOR * SECTORS];
        let read = file.read_at(0, &mut bytes).await?;
        let whole = read == bytes.len() && bytes.iter().all(|byte| *byte == OLD);
        file.write_at(0, &[NEW; SECTOR * SECTORS]).await?;
        file.sync_all().await?;
        self.kept.lock().expect("kept lock").push(whole);
        Ok(())
    }
}

#[async_trait]
impl Process for Machine {
    fn name(&self) -> &'static str {
        "machine"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        if ctx.my_ip() == NODE {
            let boot = if ctx.state().get::<bool>("ready").unwrap_or(false) {
                self.second_boot(ctx).await
            } else {
                self.first_boot(ctx).await
            };
            boot.map_err(|e| SimulationError::InvalidState(format!("disk: {e}")))?;
        }
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

/// Crashes the machine while its disk is clean, wakes it in the tick before
/// the kill lands, and has the engine read the disks in that tick.
struct CrashThenWake {
    decided: Arc<Notify>,
}

#[async_trait]
impl FaultInjector for CrashThenWake {
    fn name(&self) -> &'static str {
        "crash_then_wake"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        let sleep = |time| async move {
            ctx.time()
                .sleep(time)
                .await
                .map_err(|e| SimulationError::InvalidState(format!("sleep: {e}")))
        };
        while !ctx.state().get::<bool>("ready").unwrap_or(false) {
            sleep(Duration::from_millis(50)).await?;
        }
        ctx.crash_for(NODE, Duration::from_millis(100))?;
        self.decided.notify_one();
        // The machine runs, and the kill is still to come.
        sleep(Duration::ZERO).await?;
        ctx.crash_for(SECOND, Duration::from_millis(100))?;
        // One more step of the run in the same tick: it judges the shard.
        sleep(Duration::ZERO).await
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

/// Runs 20 seeds where the process does `late` once its crash is decided.
fn the_disk_keeps_its_bytes(late: Late) {
    let kept = Kept::default();
    let decided = Arc::new(Notify::new());
    let (machines, wake) = (Arc::clone(&kept), Arc::clone(&decided));
    let report = SimulationBuilder::new()
        .processes(3, move || {
            Box::new(Machine {
                late,
                decided: Arc::clone(&wake),
                kept: Arc::clone(&machines),
            })
        })
        .faults(GroupFaults::Dynamic)
        .workload(Wait)
        .fault_factory(move || {
            Box::new(CrashThenWake {
                decided: Arc::clone(&decided),
            })
        })
        .enable_chaos([Chaos::Storage(ChaosMode::Random)])
        .storage_fault_mask(StorageFaultMask::none())
        .chaos_duration(Duration::from_secs(5))
        .set_iterations(20)
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(report.failed_runs, 0, "{:?}", report.assertion_violations);
    let kept = kept.lock().expect("kept lock").clone();
    assert_eq!(kept, vec![true; 20], "{late:?}");
}

#[test]
fn a_write_after_the_decision_never_reaches_the_disk() {
    the_disk_keeps_its_bytes(Late::Write);
}

#[test]
fn a_truncation_after_the_decision_never_reaches_the_disk() {
    the_disk_keeps_its_bytes(Late::Truncate);
}

#[test]
fn a_delete_after_the_decision_never_reaches_the_disk() {
    the_disk_keeps_its_bytes(Late::Delete);
}

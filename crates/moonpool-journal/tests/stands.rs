//! An entry that holds others too ([`Batch::put_for`]) holds them on after
//! each way in which the journal writes it again: an open and a scrub that
//! repair its hint record, and a merge that moves it. A newer entry says its
//! own, and an entry put for itself holds none.
//!
//! A crash can cut the write of such an entry at any point. The open that
//! follows reads the old entry or the new one, and the copy on the disk then
//! holds what that one holds.
//!
//! One machine runs the journal and stops after each step. An injector then
//! reads which entries the simulator says that the copy at [`SNAPSHOT`]
//! holds.

use std::io;
use std::ops::Range;
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_journal::{Batch, CommitError, Id, Journal, JournalConfig, JournalId, Layout};
use moonpool_sim::{
    FaultContext, FaultInjector, Process, RebootKind, SimContext, SimStorageProvider,
    SimulationBuilder, SimulationError, SimulationResult, StateHandle, TimeProvider, Workload,
};

const DIR: &str = "wal";
const ID: JournalId = JournalId(1);
const SHARD: &str = "journal";
/// The key of the entry that holds others.
const SNAPSHOT: u64 = 9;

/// Each step of the machine, and what the entry holds after it.
const STEPS: [(&str, Option<Range<u64>>); 6] = [
    ("put", Some(1..3)),
    ("open", Some(1..3)),
    ("scrub", Some(1..3)),
    ("merge", Some(1..3)),
    ("put again", Some(1..5)),
    ("put for itself", None),
];

type J = Journal<SimStorageProvider>;

fn failed(error: impl std::fmt::Debug) -> SimulationError {
    SimulationError::InvalidState(format!("{error:?}"))
}

fn config() -> JournalConfig {
    JournalConfig {
        shard: Some(SHARD.to_string()),
        ..JournalConfig::small()
    }
}

fn batch(key: u64, len: usize) -> Batch {
    let mut batch = Batch::new();
    batch.put(key, 1, Id::default(), vec![7; len]);
    batch
}

fn snapshot(replaced: Range<u64>) -> Batch {
    let mut batch = Batch::new();
    batch.put_for(SNAPSHOT, 1, Id::default(), vec![7; 100], replaced);
    batch
}

/// What the record [`SNAPSHOT`] holds in each copy of it on the disk.
type Held = Vec<Option<Range<u64>>>;

/// Simulated time after which a wait ends the run: a machine that stopped
/// answers no more, and the run must say so and not wait for ever.
const PATIENCE: Duration = Duration::from_secs(30);

async fn wait_for<T: Clone + Send + Sync + 'static>(
    state: &StateHandle,
    time: &impl TimeProvider,
    key: &str,
) -> SimulationResult<T> {
    let end = time.now() + PATIENCE;
    loop {
        if let Some(value) = state.get::<T>(key) {
            return Ok(value);
        }
        if time.now() > end {
            let none = format!("nobody said \"{key}\" in {PATIENCE:?}");
            return Err(SimulationError::InvalidState(none));
        }
        time.sleep(Duration::from_millis(5)).await.map_err(failed)?;
    }
}

/// Where the live [`SNAPSHOT`] is on the disk.
async fn layout(journal: &mut J) -> io::Result<Layout> {
    let found = journal.layout(SNAPSHOT).await.map_err(io::Error::other)?;
    Ok(found.expect("live"))
}

/// Break one byte of the hint record of [`SNAPSHOT`].
async fn break_hint(disk: &SimStorageProvider, journal: &mut J) -> io::Result<()> {
    let hint = layout(journal).await?.record;
    let file = disk.open(&hint.path, OpenOptions::read_write()).await?;
    let mut byte = [0; 1];
    file.read_at(hint.bytes.start, &mut byte).await?;
    file.write_at(hint.bytes.start, &[!byte[0]]).await?;
    file.sync_all().await
}

struct Machine;

impl Machine {
    /// Say that `step` is done, and wait until the injector looked.
    async fn done(ctx: &SimContext, step: &str) -> SimulationResult<()> {
        ctx.state().publish(&format!("done {step}"), true);
        wait_for::<Held>(ctx.state(), ctx.time(), &format!("seen {step}")).await?;
        Ok(())
    }
}

#[async_trait]
impl Process for Machine {
    fn name(&self) -> &'static str {
        "machine"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let disk = ctx.storage().clone();
        moonpool_buggify::shard!(
            SHARD,
            keep = moonpool_buggify::shard::Keep::AtLeast(0),
            members = [ctx.my_ip()]
        );
        let created = J::create(disk.clone(), DIR, ID, config(), b"").await;
        let mut journal = created.map_err(failed)?;
        for key in [1, 2] {
            journal.commit(batch(key, 100)).await.map_err(failed)?;
        }
        journal.commit(snapshot(1..3)).await.map_err(failed)?;
        Self::done(ctx, "put").await?;

        break_hint(&disk, &mut journal).await?;
        drop(journal);
        let opened = J::open(disk.clone(), DIR, ID, config()).await;
        let (mut journal, recovery) = opened.map_err(failed)?.expect("a journal");
        assert!(recovery.hints_rewritten, "{recovery:?}");
        Self::done(ctx, "open").await?;

        break_hint(&disk, &mut journal).await?;
        let found = journal.scrub(1 << 20).await.map_err(failed)?;
        assert_eq!(found.hints_repaired, 1, "{found:?}");
        Self::done(ctx, "scrub").await?;

        // Enough entries to roll onto new pairs, so that the merge moves it.
        for key in 10..=30 {
            journal.commit(batch(key, 3000)).await.map_err(failed)?;
        }
        let before = layout(&mut journal).await.map_err(failed)?.entry.path;
        loop {
            match journal.merge(1 << 20).await {
                Ok(merged) if merged.done => break,
                // The journal flips a bit of a copy in memory now and then:
                // it refuses the copies, writes nothing, and merges again.
                Ok(_) | Err(CommitError::CopyChanged { .. }) => {}
                Err(error) => return Err(failed(error)),
            }
        }
        let after = layout(&mut journal).await.map_err(failed)?.entry.path;
        assert_ne!(after, before);
        Self::done(ctx, "merge").await?;

        journal.commit(snapshot(1..5)).await.map_err(failed)?;
        Self::done(ctx, "put again").await?;
        journal.commit(batch(SNAPSHOT, 100)).await.map_err(failed)?;
        Self::done(ctx, "put for itself").await?;
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

struct Reader {
    steps: Vec<String>,
}

#[async_trait]
impl FaultInjector for Reader {
    fn name(&self) -> &'static str {
        "reader"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        let machine = &ctx.process_ips()[0];
        for step in &self.steps {
            wait_for::<bool>(ctx.state(), ctx.time(), &format!("done {step}")).await?;
            let copies = ctx.record_copies(machine)?.into_iter();
            let seen: Held = copies
                .filter(|copy| copy.id == SNAPSHOT)
                .map(|copy| copy.stands)
                .collect();
            ctx.state().publish(&format!("seen {step}"), seen);
        }
        Ok(())
    }
}

/// Judges what the injector saw after each step. A workload that fails ends
/// the run, where an injector that panics leaves the others waiting.
struct Judge;

#[async_trait]
impl Workload for Judge {
    fn name(&self) -> &'static str {
        "judge"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        for (step, held) in STEPS {
            let seen: Held = wait_for(ctx.state(), ctx.time(), &format!("seen {step}")).await?;
            if seen != [held.clone()] {
                let wrong = format!("after {step}: {seen:?}, not {held:?}");
                return Err(SimulationError::InvalidState(wrong));
            }
        }
        Ok(())
    }
}

#[test]
fn an_entry_written_again_holds_what_it_held() {
    let report = SimulationBuilder::new()
        .processes(1, || Box::new(Machine))
        .workload_factory(|| Box::new(Judge))
        .fault_factory(|| {
            let steps = STEPS.map(|(step, _)| step.to_string()).to_vec();
            Box::new(Reader { steps })
        })
        .chaos_duration(Duration::from_secs(60))
        .set_iterations(3)
        .run()
        .expect("a valid simulation");
    assert_eq!(report.failed_runs, 0, "{:?}", report.failure_causes);
}

/// The boots of [`Cut`]. Each one crashes one poll later in the commit of a
/// new snapshot, so the last ones crash after its end.
const BOOTS: u64 = 24;

/// What the snapshot of boot `boot` holds.
fn held_by(boot: u64) -> Range<u64> {
    1..boot + 2
}

/// A machine that crashes in the middle of the commit of a snapshot, at a
/// later poll in each boot.
struct Cut;

#[async_trait]
impl Process for Cut {
    fn name(&self) -> &'static str {
        "cut"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let boot = ctx.state().get::<u64>("boot").unwrap_or(0);
        ctx.state().publish("boot", boot + 1);
        let disk = ctx.storage().clone();
        moonpool_buggify::shard!(
            SHARD,
            keep = moonpool_buggify::shard::Keep::AtLeast(0),
            members = [ctx.my_ip()]
        );
        let entry = |boot: u64| {
            let mut batch = Batch::new();
            let payload = boot.to_le_bytes().to_vec();
            batch.put_for(SNAPSHOT, 1, Id::default(), payload, held_by(boot));
            batch
        };
        let mut journal = if boot == 0 {
            let created = J::create(disk, DIR, ID, config(), b"").await;
            let mut journal = created.map_err(failed)?;
            journal.commit(entry(0)).await.map_err(failed)?;
            journal
        } else {
            let opened = J::open(disk, DIR, ID, config()).await;
            let (mut journal, recovery) = opened.map_err(failed)?.expect("a journal");
            let read = journal.read(SNAPSHOT).await.map_err(failed)?;
            let read = u64::from_le_bytes(read.payload[..].try_into().expect("a boot"));
            // The crash kept the entry of the last boot and lost its hint.
            let rebuilt = recovery.hints_rewritten && read == boot - 1;
            ctx.state()
                .publish(&format!("read {boot}"), (read, rebuilt));
            Machine::done(ctx, &boot.to_string()).await?;
            journal
        };
        if boot < BOOTS {
            let mut commit = std::pin::pin!(journal.commit(entry(boot)));
            let mut polls = 0;
            std::future::poll_fn(|cx| {
                polls += 1;
                if polls > boot || commit.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(());
                }
                Poll::Pending
            })
            .await;
            ctx.crash_self(RebootKind::Crash, Some(Duration::from_millis(10)))?;
        }
        std::future::pending().await
    }
}

/// Judges, after each crash, that the copy on the disk holds what the entry
/// that the open read holds.
struct CutJudge;

#[async_trait]
impl Workload for CutJudge {
    fn name(&self) -> &'static str {
        "cut judge"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let mut all_rebuilt = 0;
        for boot in 1..=BOOTS {
            let seen: Held = wait_for(ctx.state(), ctx.time(), &format!("seen {boot}")).await?;
            let (read, rebuilt): (u64, bool) =
                wait_for(ctx.state(), ctx.time(), &format!("read {boot}")).await?;
            all_rebuilt += u64::from(rebuilt);
            if seen != [Some(held_by(read))] {
                let wrong = format!(
                    "boot {boot} read snapshot {read} (rebuilt: {rebuilt}), and the copy holds \
                     {seen:?}"
                );
                return Err(SimulationError::InvalidState(wrong));
            }
        }
        if all_rebuilt == 0 {
            let none = "no crash left an entry without its hint".to_string();
            return Err(SimulationError::InvalidState(none));
        }
        Ok(())
    }
}

#[test]
fn an_entry_that_a_crash_cut_holds_what_the_open_reads() {
    let report = SimulationBuilder::new()
        .processes(1, || Box::new(Cut))
        .workload_factory(|| Box::new(CutJudge))
        .fault_factory(|| {
            let steps = (1..=BOOTS).map(|boot| boot.to_string()).collect();
            Box::new(Reader { steps })
        })
        .chaos_duration(Duration::from_secs(60))
        .set_iterations(3)
        .run()
        .expect("a valid simulation");
    assert_eq!(report.failed_runs, 0, "{:?}", report.failure_causes);
}

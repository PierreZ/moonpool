//! An open writes back the hint records of the tail batches, and a record
//! keeps a copy on the disk at each moment of it.
//!
//! A first batch puts every key, and a second one puts some of them again. A
//! crash cuts the second commit after its entries and before its hint
//! records. The open that follows writes back the hint records of both
//! batches. The hint block of the first batch also holds the old hint record
//! of each key that the second batch put again, and the write takes that
//! record off the disk. If the second batch is not declared yet at that
//! moment, the simulator knows no copy of such a key, while the disk holds
//! its new entry and the open goes on to name it: a shard then counts the
//! copy lost with no fault that explains it.
//!
//! One machine goes through many cuts of the second commit, with a new
//! journal for each cut and two boots for each journal. The open of the
//! second boot is polled one step at a time, and each key must have a copy
//! after each step.

use std::future::Future;
use std::ops::Range;
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use moonpool_journal::{
    Batch, Id, Journal, JournalConfig, JournalId, OpenError, Recovery, destroy,
};
use moonpool_sim::{
    Chaos, ChaosMode, Process, RebootKind, SimContext, SimStorageProvider, SimulationBuilder,
    SimulationError, SimulationResult, StorageConfiguration, TimeProvider, Workload,
};

const ID: JournalId = JournalId(1);
const SHARD: &str = "journal";
/// The polls after which the second commit is cut.
const COMMIT_CUTS: Range<u64> = 1..24;
/// The keys of each round: the first batch puts all of them.
const KEYS: u64 = 24;
/// The keys that the second batch puts again, among the first ones of its
/// hint block.
const AGAIN: [u64; 3] = [1, 5, 9];
const PAYLOAD: usize = 48;
/// Simulated time after which the judge gives the machine up.
const PATIENCE: Duration = Duration::from_secs(600);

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

fn batch(keys: impl IntoIterator<Item = u64>, version: u64) -> Batch {
    let mut batch = Batch::new();
    for key in keys {
        batch.put(key, version, Id::default(), vec![7; PAYLOAD]);
    }
    batch
}

/// Poll `future` `polls` times at most.
async fn poll_some(future: impl Future, polls: u64) {
    let mut future = pin!(future);
    let mut done = 0;
    std::future::poll_fn(|cx| {
        done += 1;
        if done > polls || future.as_mut().poll(cx).is_ready() {
            return Poll::Ready(());
        }
        Poll::Pending
    })
    .await;
}

/// Run `future` to its end, and after each poll that leaves it pending, ask
/// `check` whether the disk is right. The first wrong answer ends it.
async fn checked<T>(
    future: impl Future<Output = T>,
    mut check: impl FnMut() -> Option<String>,
) -> Result<T, String> {
    let mut future = pin!(future);
    std::future::poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Ready(out) => Poll::Ready(Ok(out)),
        Poll::Pending => match check() {
            Some(wrong) => Poll::Ready(Err(wrong)),
            None => Poll::Pending,
        },
    })
    .await
}

struct Machine;

impl Machine {
    /// One boot of the round with the cut `commit`. The second boot says
    /// whether its open rebuilt hint records from entries: the moment this
    /// test needs.
    async fn boot(ctx: &SimContext, boot: u64, commit: u64) -> SimulationResult<bool> {
        let disk = ctx.storage().clone();
        let dir = format!("wal-{commit}");
        // Each round has keys of its own.
        let first = commit * 64;
        let keys = first..first + KEYS;
        if boot == 0 {
            let created = J::create(disk, &dir, ID, config(), b"").await;
            let mut journal = created.map_err(failed)?;
            journal.commit(batch(keys, 1)).await.map_err(failed)?;
            let again = AGAIN.map(|key| first + key);
            poll_some(journal.commit(batch(again, 2)), commit).await;
            return Ok(false);
        }
        let missing = || {
            let copies = disk.record_copies().ok()?;
            let gone: Vec<u64> = keys
                .clone()
                .filter(|key| !copies.iter().any(|copy| copy.id == *key))
                .collect();
            (!gone.is_empty()).then(|| format!("cut {commit}: no copy of {gone:?} in the open"))
        };
        let opened: Result<Option<(J, Recovery)>, OpenError> =
            checked(J::open(disk.clone(), &dir, ID, config()), missing)
                .await
                .map_err(SimulationError::InvalidState)?;
        let (journal, recovery) = opened.map_err(failed)?.expect("a journal");
        if let Some(wrong) = missing() {
            return Err(SimulationError::InvalidState(wrong));
        }
        drop(journal);
        // The next round starts with an empty disk.
        destroy(&disk, &dir).await.map_err(failed)?;
        Ok(recovery.rebuilt > 0)
    }
}

#[async_trait]
impl Process for Machine {
    fn name(&self) -> &'static str {
        "machine"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let boots = ctx.state().get::<u64>("boots").unwrap_or(0);
        ctx.state().publish("boots", boots + 1);
        moonpool_buggify::shard!(
            SHARD,
            keep = moonpool_buggify::shard::Keep::AtLeast(0),
            members = [ctx.my_ip()]
        );
        let commit = COMMIT_CUTS.start + boots / 2;
        if COMMIT_CUTS.contains(&commit) {
            match Self::boot(ctx, boots % 2, commit).await {
                Ok(rebuilt) => {
                    let known = ctx.state().get::<u64>("rebuilt").unwrap_or(0);
                    ctx.state().publish("rebuilt", known + u64::from(rebuilt));
                }
                Err(error) => {
                    ctx.state().publish("end", Some(format!("{error:?}")));
                    return std::future::pending().await;
                }
            }
            ctx.crash_self(RebootKind::Crash, Some(Duration::from_millis(10)))?;
        } else {
            ctx.state().publish("end", None::<String>);
        }
        std::future::pending().await
    }
}

struct Judge;

#[async_trait]
impl Workload for Judge {
    fn name(&self) -> &'static str {
        "judge"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let end = ctx.time().now() + PATIENCE;
        let wrong = loop {
            if let Some(wrong) = ctx.state().get::<Option<String>>("end") {
                break wrong;
            }
            if ctx.time().now() > end {
                break Some(format!("no end in {PATIENCE:?}"));
            }
            let nap = Duration::from_millis(50);
            ctx.time().sleep(nap).await.map_err(failed)?;
        };
        let rebuilt = ctx.state().get::<u64>("rebuilt").unwrap_or(0);
        match wrong {
            Some(wrong) => Err(SimulationError::InvalidState(wrong)),
            None if rebuilt == 0 => {
                let none = "no open rebuilt the hint records of a cut commit";
                Err(SimulationError::InvalidState(none.to_string()))
            }
            None => Ok(()),
        }
    }
}

#[test]
fn an_open_that_writes_hints_back_keeps_a_copy_of_each_record() {
    let report = SimulationBuilder::new()
        .processes(1, || Box::new(Machine))
        .workload_factory(|| Box::new(Judge))
        .chaos_duration(PATIENCE)
        .enable_chaos([Chaos::Storage(ChaosMode::Random)])
        .tune_storage_chaos(|storage| {
            // The only fault of this disk: a crash loses what no fsync
            // covered.
            *storage = StorageConfiguration::fast_local();
            storage.clean_crash_probability = 0.0;
            storage.crash_lost_probability = 1.0;
        })
        .set_iterations(1)
        .run()
        .expect("a valid simulation");
    assert_eq!(report.failed_runs, 0, "{:?}", report.failure_causes);
}

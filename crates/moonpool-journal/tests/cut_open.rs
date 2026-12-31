//! A crash cuts a commit after its entries and before its hint records, an
//! entry is damaged, and a second crash cuts the open that follows.
//!
//! That open seals the batch before it writes the hint records back, so the
//! second crash can leave them missing. The next open writes them back. The journal still holds each
//! entry of the batch, and the simulator must know a copy of each: else it
//! takes a fault on one for damage on bytes that nobody named.
//!
//! One machine goes through many pairs of moments, with a new journal for each
//! pair, and three boots for each journal.

use std::future::Future;
use std::ops::Range;
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use moonpool_journal::{Batch, Id, Journal, JournalConfig, JournalId, destroy};
use moonpool_sim::{
    Chaos, ChaosMode, Process, RebootKind, SimContext, SimStorageProvider, SimulationBuilder,
    SimulationError, SimulationResult, StorageConfiguration, StorageProvider, TimeProvider,
    Workload,
};

const ID: JournalId = JournalId(1);
const SHARD: &str = "journal";
/// The polls after which the commit, and the open, are cut: around the moments
/// that this test needs, and it fails when it meets none of them.
const COMMIT_CUTS: Range<u64> = 6..9;
const OPEN_CUTS: Range<u64> = 60..100;
/// The entries of the batch fill one block of the data file, and their hint
/// records one block of the hint file: a crash takes no padding from them.
const ENTRIES: u64 = 32;
const PAYLOAD: usize = 48;
/// An entry on the disk: a header of 72 bytes, the key, the payload.
const ENTRY: u64 = 128;
const BLOCK: u64 = ENTRIES * ENTRY;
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

fn batch(keys: impl IntoIterator<Item = u64>) -> Batch {
    let mut batch = Batch::new();
    for key in keys {
        batch.put(key, 1, Id::default(), vec![7; PAYLOAD]);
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

struct Machine;

impl Machine {
    /// One boot of the round with the cuts `(commit, open)`. The last boot
    /// says whether the open met a sealed batch with hint records missing.
    async fn boot(
        ctx: &SimContext,
        boot: u64,
        (commit, open): (u64, u64),
    ) -> SimulationResult<bool> {
        let disk = ctx.storage().clone();
        let dir = format!("wal-{commit}-{open}");
        // Each round has keys of its own.
        let first = (commit * OPEN_CUTS.end + open) * 64;
        if boot == 0 {
            let created = J::create(disk, &dir, ID, config(), b"").await;
            let mut journal = created.map_err(failed)?;
            journal.commit(batch([first])).await.map_err(failed)?;
            poll_some(journal.commit(batch(first + 1..=first + ENTRIES)), commit).await;
            return Ok(false);
        }
        if boot == 1 {
            // The payload of the second entry of the batch, which starts at
            // the block after the first one. There may be no byte there.
            let at = 2 * BLOCK + ENTRY + ENTRY - 16;
            let file = format!("{dir}/{:020}.data", 1);
            let _ = disk.corrupt_bytes(&file, at..at + 1);
            poll_some(J::open(disk, &dir, ID, config()), open).await;
            return Ok(false);
        }
        // The open before sealed the batch when it made the next pair.
        let next = format!("{dir}/{:020}.hint", 2);
        let sealed = disk.exists(&next).await.map_err(failed)?;
        let opened = J::open(disk.clone(), &dir, ID, config()).await;
        let (journal, recovery) = opened.map_err(failed)?.expect("a journal");
        let copies = disk.record_copies().map_err(failed)?;
        for (key, _) in journal.positions() {
            if !copies.iter().any(|copy| copy.id == key) {
                let wrong = format!("cuts {commit} and {open}: no copy of {key}, {recovery:?}");
                return Err(SimulationError::InvalidState(wrong));
            }
        }
        drop(journal);
        // The batch has one hint block: written back, it is whole.
        let again = J::open(disk.clone(), &dir, ID, config()).await;
        let (_, again) = again.map_err(failed)?.expect("a journal");
        if recovery.hints_rewritten && again.rebuilt > 0 {
            let wrong = format!("cuts {commit} and {open}: hints not written back, {again:?}");
            return Err(SimulationError::InvalidState(wrong));
        }
        // The next round starts with an empty disk.
        destroy(&disk, &dir).await.map_err(failed)?;
        Ok(sealed && recovery.hints_rewritten)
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
        let round = boots / 3;
        let opens = OPEN_CUTS.end - OPEN_CUTS.start;
        let cuts = (
            COMMIT_CUTS.start + round / opens,
            OPEN_CUTS.start + round % opens,
        );
        if COMMIT_CUTS.contains(&cuts.0) {
            match Self::boot(ctx, boots % 3, cuts).await {
                Ok(alone) => {
                    let known = ctx.state().get::<u64>("alone").unwrap_or(0);
                    ctx.state().publish("alone", known + u64::from(alone));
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
        let alone = ctx.state().get::<u64>("alone").unwrap_or(0);
        match wrong {
            Some(wrong) => Err(SimulationError::InvalidState(wrong)),
            None if alone == 0 => {
                let none = "no open wrote back the hint records of a sealed batch";
                Err(SimulationError::InvalidState(none.to_string()))
            }
            None => Ok(()),
        }
    }
}

#[test]
fn an_open_that_a_crash_cut_leaves_no_entry_unnamed() {
    let report = SimulationBuilder::new()
        .processes(1, || Box::new(Machine))
        .workload_factory(|| Box::new(Judge))
        .chaos_duration(PATIENCE)
        .enable_chaos([Chaos::Storage(ChaosMode::Random)])
        .tune_storage_chaos(|storage| {
            // The only fault of this disk: a crash loses most of what no
            // fsync covered, sector by sector.
            *storage = StorageConfiguration::fast_local();
            storage.clean_crash_probability = 0.0;
            storage.crash_lost_probability = 0.9;
            storage.garbage_fill_probability = 1.0;
        })
        .set_iterations(1)
        .run()
        .expect("a valid simulation");
    assert_eq!(report.failed_runs, 0, "{:?}", report.failure_causes);
}

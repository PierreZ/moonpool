//! The crash loop of a journal of byte keys: a writer commits random batches
//! (keys of every length the format cares about, clears with every kind of
//! bound, floors, metainfo), merges and scrubs, is cut off by a crash or a
//! restart, and every reopen is judged against what was acknowledged. In one
//! of the two tests the disk also fills up.
//!
//! The disk never changes a byte that a sync made durable, so the judge is
//! strict: no open is refused, every acknowledged entry reads back, and the
//! batch in flight is whole or absent.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::IpAddr;
use std::ops::Bound;
use std::sync::{Arc, Mutex};

use moonpool_journal::{
    Batch, CommitError, ID_SIZE, INLINE_KEY, Id, Journal, JournalConfig, JournalId, OpenError,
    Recovery,
};
use moonpool_sim::{DiskCapacity, SimStorageProvider, SimWorld, StorageConfiguration};

#[path = "support/tools.rs"]
mod tools;
use tools::{Rng, cut_after};

const DIR: &str = "wal";
const JOURNAL: JournalId = JournalId(0x000B_77E6);
const SEEDS: u64 = 60;
const ROUNDS: u64 = 10;

type Key = Vec<u8>;
type J = Journal<SimStorageProvider, Key>;
/// The id, the stamp and the payload of a key.
type Value = (Id, u64, Vec<u8>);
type Entries = BTreeMap<Key, Value>;

fn ip() -> IpAddr {
    "10.0.0.1".parse().expect("valid IP")
}

fn len_below(rng: &mut Rng, n: u64) -> usize {
    usize::try_from(rng.below(n)).expect("small")
}

/// A key of a small pool: the empty key, prefixes of each other, both sides
/// of [`INLINE_KEY`], and keys of up to a block.
fn key(rng: &mut Rng) -> Key {
    let tag = b"abcdef"[len_below(rng, 6)];
    let short = 3 + len_below(rng, 6);
    let lengths = [
        0,
        1,
        2,
        INLINE_KEY - 1,
        INLINE_KEY,
        INLINE_KEY + 1,
        129,
        3000,
        4096,
    ];
    let len = lengths.get(len_below(rng, 12)).copied().unwrap_or(short);
    let tail = [0, 1, 2].into_iter().cycle();
    [tag; 2].into_iter().chain(tail).take(len).collect()
}

fn bound(rng: &mut Rng) -> Bound<Key> {
    match rng.below(4) {
        0 => Bound::Unbounded,
        1 => Bound::Excluded(key(rng)),
        _ => Bound::Included(key(rng)),
    }
}

#[derive(Clone, Debug)]
enum Op {
    Put(Key, Value),
    Clear(Bound<Key>, Bound<Key>),
}

/// A batch the writer sent and has no answer for.
#[derive(Clone, Debug, Default)]
struct Pending {
    ops: Vec<Op>,
    floor: Option<Key>,
    meta: Option<Vec<u8>>,
}

impl Pending {
    fn random(rng: &mut Rng, floor: &Key, version: u64) -> Self {
        let mut ops = Vec::new();
        for _ in 0..rng.below(6) {
            if rng.below(6) == 0 {
                ops.push(Op::Clear(bound(rng), bound(rng)));
                continue;
            }
            let key = key(rng);
            let most = if rng.below(2) == 0 { 200 } else { 3000 };
            let byte = u8::try_from(version % 251).expect("small");
            let payload = vec![byte; len_below(rng, most)];
            let mut id = [0; ID_SIZE];
            id[..8].copy_from_slice(&version.to_le_bytes());
            ops.push(Op::Put(key, (id, version ^ 0xABCD, payload)));
        }
        let (raise, meta) = match rng.below(10) {
            0 => (Some(key(rng)), None),
            1 => (None, Some(format!("version {version}").into_bytes())),
            _ => (None, None),
        };
        // A put below the floor is a caller's mistake.
        let floor = raise.iter().chain([floor]).max().expect("one floor");
        ops.retain(|op| !matches!(op, Op::Put(key, _) if key < floor));
        Self {
            ops,
            floor: raise,
            meta,
        }
    }

    fn batch(&self) -> Batch<Key> {
        let mut batch = Batch::new();
        for op in &self.ops {
            match op {
                Op::Put(key, (id, stamp, payload)) => {
                    batch.put(key.clone(), *stamp, *id, payload.clone());
                }
                Op::Clear(start, end) => {
                    batch.clear((start.clone(), end.clone()), 7);
                }
            }
        }
        if let Some(floor) = &self.floor {
            batch.truncate_prefix(floor.clone());
        }
        if let Some(meta) = &self.meta {
            batch.set_meta(meta.clone());
        }
        batch
    }
}

/// What the journal holds, as far as the writer knows.
#[derive(Clone, Debug, Default, PartialEq)]
struct Contents {
    entries: Entries,
    floor: Key,
    meta: Vec<u8>,
}

fn is_in(key: &Key, start: &Bound<Key>, end: &Bound<Key>) -> bool {
    let after_start = match start {
        Bound::Included(start) => key >= start,
        Bound::Excluded(start) => key > start,
        Bound::Unbounded => true,
    };
    after_start
        && match end {
            Bound::Included(end) => key <= end,
            Bound::Excluded(end) => key < end,
            Bound::Unbounded => true,
        }
}

impl Contents {
    fn with_writes(mut self, pending: &Pending) -> Self {
        for op in &pending.ops {
            match op {
                Op::Put(key, value) => {
                    self.entries.insert(key.clone(), value.clone());
                }
                Op::Clear(start, end) => self.entries.retain(|key, _| !is_in(key, start, end)),
            }
        }
        self
    }

    fn with_metainfo(mut self, pending: &Pending) -> Self {
        if let Some(floor) = pending.floor.as_ref().filter(|floor| **floor > self.floor) {
            self.floor.clone_from(floor);
            self.entries.retain(|key, _| key >= floor);
        }
        if let Some(meta) = &pending.meta {
            self.meta.clone_from(meta);
        }
        self
    }
}

#[derive(Debug, Default)]
struct Ledger {
    acked: Contents,
    pending: Option<Pending>,
    tally: Tally,
}

#[derive(Clone, Copy, Debug, Default)]
struct Tally {
    commits: usize,
    refused: usize,
    merges: usize,
    scrubs: usize,
    /// Opens that found the batch in flight whole.
    landed: usize,
}

type Shared = Arc<Mutex<Ledger>>;

enum Step {
    Commit(Pending),
    Merge(u64),
    Scrub(u64),
}

/// Run the steps until the first error that asks for a reopen.
async fn write(mut journal: J, steps: Vec<Step>, ledger: Shared) {
    for step in steps {
        let pending = match step {
            Step::Merge(budget) => {
                match journal.merge(budget).await {
                    Ok(merge) => {
                        assert!(merge.damaged.is_empty(), "{merge:?}");
                        ledger.lock().expect("ledger").tally.merges += 1;
                    }
                    Err(CommitError::NoSpace { .. }) => {}
                    Err(_) => return,
                }
                continue;
            }
            Step::Scrub(budget) => {
                let Ok(scrub) = journal.scrub(budget).await else {
                    return;
                };
                assert!(scrub.damaged.is_empty(), "{scrub:?}");
                ledger.lock().expect("ledger").tally.scrubs += 1;
                continue;
            }
            Step::Commit(pending) => pending,
        };
        let batch = pending.batch();
        ledger.lock().expect("ledger").pending = Some(pending);
        let committed = journal.commit(batch).await;
        let mut ledger = ledger.lock().expect("ledger");
        match committed {
            Ok(()) => {
                let pending = ledger.pending.take().expect("sent above");
                let acked = std::mem::take(&mut ledger.acked);
                ledger.acked = acked.with_writes(&pending).with_metainfo(&pending);
                ledger.tally.commits += 1;
            }
            // Refused and absent: the journal goes on.
            Err(CommitError::NoSpace { .. }) => {
                ledger.pending = None;
                ledger.tally.refused += 1;
            }
            Err(_) => return,
        }
    }
}

/// Open the journal, or create it, as often as a failed sync asks for.
async fn recover(sim: &mut SimWorld, at: &str) -> J {
    for _ in 0..64 {
        let provider = sim.storage_provider(ip());
        let opened = sim
            .drive(async move {
                let config = JournalConfig::small();
                let found = Journal::open(provider.clone(), DIR, JOURNAL, config.clone()).await?;
                if let Some(found) = found {
                    return Ok(found);
                }
                Journal::create(provider, DIR, JOURNAL, config, b"born")
                    .await
                    .map(|journal| (journal, Recovery::default()))
            })
            .await;
        match opened {
            Ok((journal, recovery)) => {
                assert!(recovery.corrupt.is_empty(), "{at}: {recovery:?}");
                return journal;
            }
            Err(OpenError::Io(error)) if error.kind() != ErrorKind::StorageFull => {}
            Err(error) => panic!("{at}: a crash or a full disk refused the open: {error}"),
        }
    }
    panic!("{at}: the journal never opened");
}

/// Read the journal back whole and compare it with the ledger.
async fn judge(sim: &mut SimWorld, mut journal: J, ledger: &Shared, at: &str) -> J {
    let (journal, replay) = sim
        .drive(async move {
            let replay = journal.replay(.., u64::MAX).await;
            (journal, replay)
        })
        .await;
    let replay = replay.unwrap_or_else(|error| panic!("{at}: replay: {error}"));
    let entries = replay.entries.into_iter().map(|(key, read)| {
        let entry =
            read.unwrap_or_else(|error| panic!("{at}: key of {} bytes: {error}", key.len()));
        assert_eq!(entry.key, key, "{at}");
        (key, (entry.id, entry.stamp, entry.payload))
    });
    let found = Contents {
        entries: entries.collect(),
        floor: journal.floor().clone(),
        meta: journal.meta().to_vec(),
    };

    let mut ledger = ledger.lock().expect("ledger");
    if found != ledger.acked {
        // The batch in flight: its writes are durable first, then its
        // metainfo, so the metainfo never lands alone.
        let pending = ledger.pending.clone().unwrap_or_default();
        let written = ledger.acked.clone().with_writes(&pending);
        let whole = written.clone().with_metainfo(&pending);
        let (floor, meta) = (&found.floor, &found.meta);
        assert!(
            found == written || found == whole,
            "{at}: an acknowledged write is lost, or a part of the batch in flight is there: \
             {} keys, floor of {} bytes, metainfo {meta:?}, expected {} or {} keys",
            found.entries.len(),
            floor.len(),
            ledger.acked.entries.len(),
            whole.entries.len(),
        );
        ledger.tally.landed += 1;
    }
    ledger.acked = found;
    ledger.pending = None;
    drop(ledger);
    journal
}

/// A disk that tears and reorders what no sync covered, and nothing else.
fn storage(rng: &mut Rng) -> StorageConfiguration {
    let mut config = StorageConfiguration::fast_local();
    config.clean_crash_probability = rng.pick(&[0.0, 0.1]);
    config.correlated_rollback_probability = rng.pick(&[0.0, 0.2]);
    config.garbage_fill_probability = rng.pick(&[0.0, 0.5, 1.0]);
    config.crash_lost_probability = 0.0;
    config.crash_latent_fault_probability = 0.0;
    config.shorn_write_probability = 0.0;
    config.sync_failure_probability = rng.pick(&[0.0, 0.02]);
    config.unsynced_dir_entry_loss_probability = rng.pick(&[0.0, 0.5, 1.0]);
    config
}

/// Lift the limit of the disk, or leave a few blocks or a part of one.
fn limit_the_disk(sim: &SimWorld, rng: &mut Rng) {
    let free = match rng.below(3) {
        0 => {
            sim.set_disk_capacity(ip(), None);
            return;
        }
        1 => rng.below(40) * 4096,
        _ => rng.below(12) * 512,
    };
    sim.set_disk_capacity(ip(), Some(DiskCapacity::new(u64::MAX)));
    let space = sim.disk_space(ip()).expect("a limited disk");
    let used = space.total_bytes - space.free_bytes;
    sim.set_disk_capacity(ip(), Some(DiskCapacity::new(used + free)));
}

async fn crash_loop(seed: u64, disk_fills: bool) -> Tally {
    let mut rng = Rng::new(seed);
    let mut sim = SimWorld::new_with_seed(seed);
    sim.set_storage_config(storage(&mut rng));
    let ledger = Shared::default();
    ledger.lock().expect("ledger").acked.meta = b"born".to_vec();
    let mut version = 0;
    for round in 0..ROUNDS {
        let at = format!("seed {seed}, round {round}");
        if round > 0 && rng.below(4) == 0 {
            let provider = sim.storage_provider(ip());
            let config = JournalConfig::small();
            let open = tokio::spawn(Journal::<_, Key>::open(provider, DIR, JOURNAL, config));
            cut_after(&mut sim, open, rng.below(60)).await;
            sim.simulate_crash_for_process(ip(), true);
        }
        let journal = recover(&mut sim, &at).await;
        let journal = judge(&mut sim, journal, &ledger, &at).await;
        if disk_fills && round > 0 {
            limit_the_disk(&sim, &mut rng);
        }
        let floor = journal.floor().clone();
        let steps = (0..=rng.below(10)).map(|_| match rng.below(8) {
            0 => Step::Merge(rng.below(40_000)),
            1 => Step::Scrub(rng.below(40_000)),
            _ => {
                version += 1;
                Step::Commit(Pending::random(&mut rng, &floor, version))
            }
        });
        let steps = steps.collect();
        let writer = tokio::spawn(write(journal, steps, Arc::clone(&ledger)));
        cut_after(&mut sim, writer, rng.below(500)).await;
        // Sometimes the process alone restarts, and the page cache stays.
        if rng.below(4) != 0 {
            sim.simulate_crash_for_process(ip(), true);
        }
    }
    ledger.lock().expect("ledger").tally
}

fn crash_loops(disk_fills: bool) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let mut total = Tally::default();
    for seed in 1..=SEEDS {
        let tally = runtime.block_on(crash_loop(seed, disk_fills));
        total.commits += tally.commits;
        total.refused += tally.refused;
        total.merges += tally.merges;
        total.scrubs += tally.scrubs;
        total.landed += tally.landed;
    }
    assert!(total.commits > 0 && total.landed > 0, "{total:?}");
    assert!(total.merges > 0 && total.scrubs > 0, "{total:?}");
    assert_eq!(total.refused > 0, disk_fills, "{total:?}");
}

#[test]
fn byte_keys_survive_crashes() {
    crash_loops(false);
}

#[test]
fn byte_keys_survive_crashes_on_a_disk_that_fills() {
    crash_loops(true);
}

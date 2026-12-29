//! The durable store on the simulator's disk: a crash at every step of a
//! commit, a torn header, both headers bad, a failed sync, and a fall back
//! followed by a replay. The caller's log here is a map of batches by
//! version, kept from `replay_from()`, and a model of every version judges
//! every read.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::{SimStorageProvider, SimWorld, StorageConfiguration};

use crate::tests::{Model, Rng, batch, small_config};
use crate::{Batch, CommitError, OpenError, Recovery, StoreId, Version, VersionedStore};

const DIR: &str = "kv";
const ID: StoreId = StoreId(0x00C0_FFEE);
const PATH: &str = "kv/versioned";

type Store = VersionedStore<SimStorageProvider>;

fn ip() -> std::net::IpAddr {
    "10.0.0.1".parse().expect("valid IP")
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime")
}

fn sim(seed: u64) -> SimWorld {
    let mut sim = SimWorld::new_with_seed(seed);
    sim.set_storage_config(StorageConfiguration::fast_local());
    sim
}

/// Run `f` against `sim`'s storage, stepping the world until it finishes.
async fn run<F, Fut, T>(sim: &mut SimWorld, f: F) -> T
where
    F: FnOnce(SimStorageProvider) -> Fut,
    Fut: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let handle = tokio::spawn(f(sim.storage_provider(ip())));
    while !handle.is_finished() {
        while sim.pending_event_count() > 0 {
            sim.step();
        }
        tokio::task::yield_now().await;
    }
    handle.await.expect("task panicked")
}

/// Run `f`, but cut it off after `budget` steps of the world. `true` when it
/// finished.
async fn cut_after<F, Fut>(sim: &mut SimWorld, budget: u64, f: F) -> bool
where
    F: FnOnce(SimStorageProvider) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let handle = tokio::spawn(f(sim.storage_provider(ip())));
    for _ in 0..budget {
        if handle.is_finished() {
            break;
        }
        if sim.pending_event_count() > 0 {
            sim.step();
        }
        tokio::task::yield_now().await;
    }
    let finished = handle.is_finished();
    handle.abort();
    if let Err(error) = handle.await
        && error.is_panic()
    {
        std::panic::resume_unwind(error.into_panic());
    }
    finished
}

async fn create(sim: &mut SimWorld) -> Store {
    run(sim, |provider| async move {
        Store::create(provider, DIR, ID, small_config()).await
    })
    .await
    .expect("create")
}

async fn open(sim: &mut SimWorld) -> Result<(Store, Recovery), OpenError> {
    run(sim, |provider| async move {
        Store::open(provider, DIR, ID, small_config()).await
    })
    .await
    .map(|found| found.expect("a store is there"))
}

/// What the caller keeps: its log, and a model of every version.
#[derive(Default)]
struct Caller {
    model: Model,
    log: BTreeMap<Version, Batch>,
    last: Version,
}

impl Caller {
    /// The next batch: logged first, then given to the store.
    fn next(&mut self, rng: &mut Rng) -> (Version, Batch) {
        self.last += 1 + rng.below(2);
        let batch = batch(rng, &small_config());
        self.model.apply(self.last, &batch);
        self.log.insert(self.last, batch.clone());
        (self.last, batch)
    }

    /// Drop the log below `from`.
    fn truncate(&mut self, from: Version) {
        self.log = self.log.split_off(&from);
    }

    /// The batches after `version`, to replay.
    fn after(&self, version: Version) -> Vec<(Version, Batch)> {
        self.log
            .range(version + 1..)
            .map(|(version, batch)| (*version, batch.clone()))
            .collect()
    }
}

/// Every pair at the horizon, at the last version and at one version in
/// five between, equal to the model, and every rule of the store.
async fn judge(sim: &mut SimWorld, store: Store, model: &Model, at: &str) -> Store {
    // The horizon, the last version, and one version in five between.
    let (horizon, last) = (store.horizon(), store.applied_version());
    let snapshot: Vec<_> = (horizon..=last)
        .filter(|v| *v == horizon || *v == last || v % 5 == 0)
        .map(|v| (v, model.state(v)))
        .collect();
    let at = at.to_string();
    run(sim, move |_| async move {
        let mut store = store;
        for (v, want) in snapshot {
            let mut got = Vec::new();
            let mut from = Vec::new();
            loop {
                let page = store
                    .scan(from.., v, 7)
                    .await
                    .unwrap_or_else(|e| panic!("{at}: scan at {v}: {e}"));
                got.extend(page.entries);
                match page.next {
                    Some(next) => from = next,
                    None => break,
                }
            }
            assert_eq!(got, want, "{at}: the state at version {v}");
        }
        store
            .check_invariants()
            .await
            .unwrap_or_else(|e| panic!("{at}: {e}"));
        store
    })
    .await
}

/// Apply the batches after the store's durable version.
async fn replay(sim: &mut SimWorld, store: Store, batches: Vec<(Version, Batch)>) -> Store {
    run(sim, move |_| async move {
        let mut store = store;
        for (version, batch) in batches {
            store.apply(version, &batch).await.expect("replay");
        }
        store
    })
    .await
}

/// What the task under the crash saw acknowledged.
#[derive(Default)]
struct Acked {
    durable: Version,
    replay_from: Version,
    /// The commit started.
    committing: bool,
}

/// Rounds of batches, horizon moves and commits, each cut at a random step
/// and followed by a power loss or a bare restart. Every open must find a
/// durable version no older than the last one acknowledged, the log must
/// hold every batch after it, and every version must read as the model.
/// Returns the rounds cut inside a commit, and those that finished.
async fn crash_loop(seed: u64) -> (u64, u64) {
    let at = format!("seed {seed}");
    let mut rng = Rng::new(seed);
    let mut sim = sim(seed);
    let mut store = create(&mut sim).await;
    let mut caller = Caller::default();
    let (mut cuts, mut finished) = (0, 0);
    for round in 0..30 {
        let at = format!("{at} round {round}");
        let steps: Vec<_> = (0..=rng.below(6)).map(|_| caller.next(&mut rng)).collect();
        let horizon = caller
            .last
            .saturating_sub(rng.below(12))
            .max(store.horizon());
        let acked = Arc::new(Mutex::new(Acked {
            durable: store.durable_version(),
            replay_from: store.replay_from(),
            committing: false,
        }));
        let shared = Arc::clone(&acked);
        let budget = rng.below(40);
        let commit = rng.chance(70);
        let done = cut_after(&mut sim, budget, move |_| async move {
            let mut store = store;
            for (version, batch) in steps {
                store.apply(version, &batch).await.expect("apply");
            }
            store.set_horizon(horizon).expect("horizon");
            if commit {
                shared.lock().expect("lock").committing = true;
                store.commit().await.expect("commit");
                let mut acked = shared.lock().expect("lock");
                acked.durable = store.durable_version();
                acked.replay_from = store.replay_from();
                acked.committing = false;
            }
        })
        .await;
        let (durable, replay_from, committing) = {
            let acked = acked.lock().expect("lock");
            (acked.durable, acked.replay_from, acked.committing)
        };
        if done {
            finished += 1;
        } else if committing {
            cuts += 1;
        }
        caller.truncate(replay_from);
        if rng.chance(80) {
            sim.simulate_crash_for_process(ip(), true);
        }
        let (opened, recovery) = open(&mut sim)
            .await
            .unwrap_or_else(|e| panic!("{at}: open: {e}"));
        assert!(!recovery.fell_back, "{at}: an honest disk never falls back");
        assert!(
            recovery.durable_version >= durable,
            "{at}: version {durable} was durable, the open found {}",
            recovery.durable_version
        );
        assert!(
            recovery.durable_version + 1 >= replay_from,
            "{at}: the log was cut at {replay_from}, the store needs {}",
            recovery.durable_version + 1
        );
        let batches = caller.after(recovery.durable_version);
        store = replay(&mut sim, opened, batches).await;
        assert_eq!(store.applied_version(), caller.last, "{at}");
        store = judge(&mut sim, store, &caller.model, &at).await;
    }
    (cuts, finished)
}

#[test]
fn a_crash_at_any_step_keeps_every_durable_version() {
    runtime().block_on(async {
        let (mut cuts, mut finished) = (0, 0);
        for seed in 1..=12 {
            let (c, f) = crash_loop(seed).await;
            cuts += c;
            finished += f;
        }
        assert!(
            cuts > 30 && finished > 30,
            "cut in a commit {cuts}, finished {finished}"
        );
    });
}

/// A store with some committed history: versions 1 to 30, two commits.
async fn history(sim: &mut SimWorld, caller: &mut Caller, rng: &mut Rng) -> Store {
    let mut store = create(sim).await;
    for round in 0..2 {
        let steps: Vec<_> = (0..15).map(|_| caller.next(rng)).collect();
        store = run(sim, move |_| async move {
            let mut store = store;
            for (version, batch) in steps {
                store.apply(version, &batch).await.expect("apply");
            }
            if round == 1 {
                store.set_horizon(5).expect("horizon");
            }
            store.commit().await.expect("commit");
            store
        })
        .await;
    }
    store
}

/// Write `bytes` over byte `at` of the store's file, durable.
async fn scribble(sim: &mut SimWorld, at: u64, bytes: Vec<u8>) {
    run(sim, move |provider| async move {
        let file = provider
            .open(PATH, OpenOptions::read_write())
            .await
            .expect("open");
        let written = file.write_at(at, &bytes).await.expect("write");
        assert_eq!(written, bytes.len(), "a short write");
        file.sync_all().await.expect("sync");
    })
    .await;
}

#[test]
fn a_torn_newest_header_falls_to_the_older_one() {
    runtime().block_on(async {
        let mut rng = Rng::new(3);
        let mut sim = sim(3);
        let mut caller = Caller::default();
        let store = history(&mut sim, &mut caller, &mut rng).await;
        let page = small_config().page_size as u64;
        let newest = store.engine.tree.pages.header.seq;
        let older = store.engine.tree.pages.older_durable.expect("two headers");
        drop(store);
        // Half of the newest header is new, half is old: a torn write.
        scribble(&mut sim, newest % 2 * page + page / 2, vec![0x5A; 64]).await;
        let (store, recovery) = open(&mut sim).await.expect("open");
        // A torn header is a commit that never finished, not damage the
        // store must report: no fall back.
        assert!(!recovery.fell_back);
        assert_eq!(recovery.durable_version, older);
        let store = replay(&mut sim, store, caller.after(older)).await;
        judge(&mut sim, store, &caller.model, "torn header").await;
    });
}

#[test]
fn both_headers_bad_is_damage_not_an_empty_store() {
    runtime().block_on(async {
        let mut rng = Rng::new(4);
        let mut sim = sim(4);
        let mut caller = Caller::default();
        drop(history(&mut sim, &mut caller, &mut rng).await);
        let page = small_config().page_size as u64;
        scribble(&mut sim, 8, vec![0xFF; 16]).await;
        scribble(&mut sim, page + 8, vec![0xFF; 16]).await;
        match open(&mut sim).await {
            Err(OpenError::Damaged(_)) => {}
            other => panic!("both headers bad must be damage: {other:?}"),
        }
    });
}

#[test]
fn a_damaged_record_falls_back_then_the_log_replays() {
    runtime().block_on(async {
        let mut rng = Rng::new(5);
        let mut sim = sim(5);
        let mut caller = Caller::default();
        let store = history(&mut sim, &mut caller, &mut rng).await;
        let page = small_config().page_size as u64;
        let record = store.engine.tree.pages.header.record[0].page;
        let older = store.engine.tree.pages.older_durable.expect("two headers");
        let replay_from = store.replay_from();
        drop(store);
        scribble(&mut sim, record * page, vec![0xEE; 32]).await;
        let (store, recovery) = open(&mut sim).await.expect("open");
        assert!(recovery.fell_back, "the newer header's record is damaged");
        assert_eq!(recovery.durable_version, older);
        assert!(
            recovery.durable_version + 1 >= replay_from,
            "the log holds the replay"
        );
        let store = replay(&mut sim, store, caller.after(older)).await;
        let store = judge(&mut sim, store, &caller.model, "fall back").await;
        // The store goes on: more batches, a commit, an open that needs no
        // fall back.
        let steps: Vec<_> = (0..10).map(|_| caller.next(&mut rng)).collect();
        let store = run(&mut sim, move |_| async move {
            let mut store = store;
            for (version, batch) in steps {
                store.apply(version, &batch).await.expect("apply");
            }
            store.commit().await.expect("commit");
            store
        })
        .await;
        drop(store);
        sim.simulate_crash_for_process(ip(), true);
        let (store, recovery) = open(&mut sim).await.expect("open");
        assert!(!recovery.fell_back);
        assert_eq!(recovery.durable_version, caller.last);
        judge(&mut sim, store, &caller.model, "after the fall back").await;
    });
}

#[test]
fn a_failed_sync_poisons_and_the_open_replays() {
    runtime().block_on(async {
        let mut rng = Rng::new(6);
        let mut sim = sim(6);
        let mut caller = Caller::default();
        let store = history(&mut sim, &mut caller, &mut rng).await;
        let durable = store.durable_version();
        let mut failing = StorageConfiguration::fast_local();
        failing.sync_failure_probability = 1.0;
        sim.set_storage_config(failing);
        let steps: Vec<_> = (0..5).map(|_| caller.next(&mut rng)).collect();
        let last = caller.last;
        run(&mut sim, move |_| async move {
            let mut store = store;
            for (version, batch) in steps {
                store.apply(version, &batch).await.expect("apply");
            }
            assert!(matches!(store.commit().await, Err(CommitError::Io(_))));
            assert!(matches!(store.commit().await, Err(CommitError::Poisoned)));
            assert!(
                store.get(b"a", last).await.is_err(),
                "a poisoned store answers nothing"
            );
        })
        .await;
        sim.set_storage_config(StorageConfiguration::fast_local());
        sim.simulate_crash_for_process(ip(), true);
        let (store, recovery) = open(&mut sim).await.expect("open");
        assert!(recovery.durable_version >= durable);
        let store = replay(&mut sim, store, caller.after(recovery.durable_version)).await;
        judge(&mut sim, store, &caller.model, "failed sync").await;
    });
}

#[test]
fn a_rebuild_from_a_scan_reads_as_the_source() {
    runtime().block_on(async {
        let mut rng = Rng::new(7);
        let mut sim = sim(7);
        let mut caller = Caller::default();
        drop(history(&mut sim, &mut caller, &mut rng).await);
        let at = caller.last;
        let image = caller.model.state(at);
        let store = run(&mut sim, move |provider| async move {
            provider.delete(PATH).await.expect("delete");
            Store::create_at(provider, DIR, ID, small_config(), at, image).await
        })
        .await
        .expect("create_at");
        assert_eq!((store.horizon(), store.applied_version()), (at, at));
        let steps: Vec<_> = (0..10).map(|_| caller.next(&mut rng)).collect();
        let store = replay(&mut sim, store, steps).await;
        judge(&mut sim, store, &caller.model, "rebuild").await;
    });
}

/// The two headers on the disk, newest first, read as an open reads them.
async fn headers_on_disk(sim: &mut SimWorld) -> Vec<crate::pager::Header> {
    run(sim, |provider| async move {
        let file = provider
            .open(PATH, OpenOptions::read_write())
            .await
            .expect("open");
        let file = moonpool_core::BlockFile::new(file, small_config().page_size).expect("blocks");
        let [a, b] = crate::pager::Pager::headers(&file).await.expect("headers");
        let mut found: Vec<_> = [a, b].into_iter().flatten().collect();
        found.sort_by_key(|header| std::cmp::Reverse(header.seq));
        found
    })
    .await
}

/// One commit, cut after `budget` steps of the world and followed by a power
/// loss; then, when `damage`, the newest header's record is damaged too. The
/// open must find the old or the new state whole (the older header's state
/// when damaged), and the log must replay to the last version. `true` when
/// the commit finished inside the budget.
async fn cut_one_commit(seed: u64, budget: u64, damage: bool) -> bool {
    let at = format!("seed {seed} budget {budget} damage {damage}");
    let mut rng = Rng::new(seed);
    let mut sim = sim(seed);
    let mut caller = Caller::default();
    let store = history(&mut sim, &mut caller, &mut rng).await;
    let before = store.durable_version();
    let replay_from = store.replay_from();
    let steps: Vec<_> = (0..12).map(|_| caller.next(&mut rng)).collect();
    let horizon = caller.last - 6;
    let store = run(&mut sim, move |_| async move {
        let mut store = store;
        for (version, batch) in steps {
            store.apply(version, &batch).await.expect("apply");
        }
        store.set_horizon(horizon).expect("horizon");
        store
    })
    .await;
    let finished = cut_after(&mut sim, budget, move |_| async move {
        let mut store = store;
        store.commit().await.expect("commit");
    })
    .await;
    sim.simulate_crash_for_process(ip(), true);
    let headers = headers_on_disk(&mut sim).await;
    let mut older = None;
    if damage {
        let newest = &headers[0];
        older = headers
            .get(1)
            .filter(|h| h.seq + 1 == newest.seq)
            .map(|h| h.durable);
        let page = small_config().page_size as u64;
        scribble(&mut sim, newest.record[0].page * page, vec![0xEE; 32]).await;
    }
    let (store, recovery) = open(&mut sim)
        .await
        .unwrap_or_else(|e| panic!("{at}: open: {e}"));
    let possible = if damage {
        assert!(recovery.fell_back, "{at}: the newest record is damaged");
        vec![older.unwrap_or_else(|| panic!("{at}: no header before the newest"))]
    } else {
        assert!(!recovery.fell_back, "{at}");
        if finished {
            vec![caller.last]
        } else {
            vec![before, caller.last]
        }
    };
    assert!(
        possible.contains(&recovery.durable_version),
        "{at}: durable {} is none of {possible:?}",
        recovery.durable_version
    );
    assert!(
        recovery.durable_version + 1 >= replay_from,
        "{at}: the log was cut before it"
    );
    let store = replay(&mut sim, store, caller.after(recovery.durable_version)).await;
    judge(&mut sim, store, &caller.model, &at).await;
    finished
}

#[test]
fn a_crash_at_each_step_of_a_commit() {
    runtime().block_on(async {
        for seed in 1..=3 {
            for damage in [false, true] {
                let mut budget = 0;
                while !cut_one_commit(seed, budget, damage).await {
                    budget += 1;
                }
                assert!(
                    budget > 3,
                    "seed {seed}: a commit takes more than three steps"
                );
            }
        }
    });
}

/// A chunk of the map that the map grew into is written, even when every
/// page in it was freed before the commit: the record lists it, and an open
/// reads it.
#[test]
fn a_chunk_whose_pages_were_all_freed_is_still_written() {
    use crate::config::Limits;
    use crate::node::Node;
    use crate::pager::Pager;
    use crate::pages::Pages;
    use crate::tree::{RootRef, TreeState};

    runtime().block_on(async {
        let mut sim = sim(9);
        run(&mut sim, |provider| async move {
            provider.create_dir_all(DIR).await.expect("dir");
            let file = provider
                .open(PATH, OpenOptions::create_new_write().read(true))
                .await
                .expect("open");
            let limits = Limits::new(&small_config()).expect("limits");
            let file = moonpool_core::BlockFile::new(file, limits.page_size).expect("blocks");
            let mut pager = Pager::new(file, &limits, 0, ID.0);
            let root = pager.alloc();
            pager.write(root, Node::leaf(0, Vec::new(), None));
            // Grow the map into a second chunk, and free all of it.
            let more: Vec<_> = (0..limits.page_size / 12 + 3)
                .map(|_| pager.alloc())
                .collect();
            for id in more {
                pager.free(id);
            }
            let state = TreeState {
                roots: vec![RootRef {
                    start: 0,
                    page: root,
                    level: 0,
                }],
                dead: std::collections::VecDeque::new(),
                applied: 0,
                horizon: 0,
            };
            pager.commit(&state).await.expect("commit");
            pager.check().expect("the pager's accounting");
            let header = pager.header.clone();
            drop(pager);
            let file = provider
                .open(PATH, OpenOptions::read_write())
                .await
                .expect("open");
            let file = moonpool_core::BlockFile::new(file, limits.page_size).expect("blocks");
            assert!(
                Pager::read_state(&file, &header).await.is_ok(),
                "the map reads back"
            );
        })
        .await;
    });
}

/// A commit fails because the kernel could not write its pages back
/// (fsyncgate): it marks them clean, and reads go on returning them, in the
/// next process too. What a restart reads must be what the device holds: a
/// power loss after it changes nothing.
#[test]
fn a_failed_commit_is_never_read_back_from_the_page_cache() {
    runtime().block_on(async {
        for seed in 0..48 {
            let at = format!("seed {seed}");
            let mut rng = Rng::new(seed);
            let mut sim = sim(seed);
            let mut caller = Caller::default();
            let store = history(&mut sim, &mut caller, &mut rng).await;
            let mut failing = StorageConfiguration::fast_local();
            // Rare enough that some commits fail only at their header.
            failing.writeback_error_probability =
                [0.02, 0.05, 0.1, 1.0][usize::try_from(seed % 4).expect("small")];
            failing.writeback_error_revert_probability = if seed / 4 % 2 == 0 { 0.0 } else { 1.0 };
            sim.set_storage_config(failing);
            let steps: Vec<_> = (0..8).map(|_| caller.next(&mut rng)).collect();
            run(&mut sim, move |_| async move {
                let mut store = store;
                for (version, batch) in steps {
                    store.apply(version, &batch).await.expect("apply");
                }
                // It may fail at the pages, at the header, or not at all.
                let _ = store.commit().await;
            })
            .await;
            // A restart, no power loss: the page cache survives.
            sim.set_storage_config(StorageConfiguration::fast_local());
            let (store, restart) = open(&mut sim)
                .await
                .unwrap_or_else(|e| panic!("{at}: a failed commit must never refuse an open: {e}"));
            drop(store);
            sim.simulate_crash_for_process(ip(), true);
            let (store, crash) = open(&mut sim)
                .await
                .unwrap_or_else(|e| panic!("{at}: after the crash: {e}"));
            assert_eq!(
                restart.durable_version, crash.durable_version,
                "{at}: the restart read the page cache, not the device"
            );
            let store = replay(&mut sim, store, caller.after(crash.durable_version)).await;
            judge(&mut sim, store, &caller.model, &at).await;
        }
    });
}

/// A crash inside `create`, a restart that keeps the page cache, an open,
/// then a power loss that drops every name not synced: the store that open
/// returned is still there. The open must sync the store's name: a crash
/// after the rename and before its sync leaves a name only the cache holds,
/// and a caller that wrote batches into that store would lose them all.
#[test]
fn a_store_an_open_returned_survives_the_next_power_loss() {
    runtime().block_on(async {
        let mut opened = 0;
        for seed in 1..=4 {
            for budget in 0.. {
                let mut sim = sim(seed);
                let mut config = StorageConfiguration::fast_local();
                config.unsynced_dir_entry_loss_probability = 1.0;
                sim.set_storage_config(config);
                let finished = cut_after(&mut sim, budget, |provider| async move {
                    let _ = Store::create(provider, DIR, ID, small_config()).await;
                })
                .await;
                let found = run(&mut sim, |provider| async move {
                    Store::open(provider, DIR, ID, small_config()).await
                })
                .await;
                if let Ok(Some((store, _))) = found {
                    opened += 1;
                    drop(store);
                    sim.simulate_crash_for_process(ip(), true);
                    let again = run(&mut sim, |provider| async move {
                        Store::open(provider, DIR, ID, small_config()).await
                    })
                    .await;
                    assert!(
                        matches!(again, Ok(Some(_))),
                        "seed {seed}, budget {budget}: the store an open returned is gone"
                    );
                }
                if finished {
                    break;
                }
            }
        }
        assert!(opened > 4, "the cut must leave stores to open: {opened}");
    });
}

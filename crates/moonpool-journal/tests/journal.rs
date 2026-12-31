//! The journal on the simulator's storage: positions in any order, reopen,
//! rolls, the floor and tombstones, every row of the recovery table, the
//! metainfo copies, and crash loops under two fault models.

use std::collections::BTreeSet;
use std::future::Future;
use std::net::IpAddr;
use std::ops::RangeInclusive;
use std::pin::Pin;
use std::task::Poll;

use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_journal::{
    Batch, COPY_FLIP, CommitError, Durable, ID_SIZE, Id, Journal, JournalConfig, JournalId, Layout,
    MERGE_BATCH, Merge, OpenError, ReadError, Recovery, Scrub, ScrubError, State, destroy,
};
use moonpool_sim::{
    DiskCapacity, EioTarget, SimStorageProvider, SimWorld, StorageConfiguration,
    WritebackErrorReporting,
};

mod support;
use support::{CrashModel, crash_loop, cut_after};

pub(crate) const DIR: &str = "wal";
pub(crate) const JOURNAL: JournalId = JournalId(0x00C0_FFEE);

pub(crate) fn ip() -> IpAddr {
    "10.0.0.1".parse().expect("valid IP")
}

/// The shard the journal of these tests declares its puts in.
pub(crate) const SHARD: &str = "journal";

pub(crate) fn config() -> JournalConfig {
    JournalConfig {
        shard: Some(SHARD.to_string()),
        ..JournalConfig::small()
    }
}

pub(crate) fn runtime() -> tokio::runtime::Runtime {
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
pub(crate) async fn run<F, Fut, T>(sim: &mut SimWorld, f: F) -> T
where
    F: FnOnce(SimStorageProvider) -> Fut,
    Fut: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    run_on(sim, ip(), f).await
}

/// An id every byte of which depends on `position` and `version`.
pub(crate) fn id(position: u64, version: u64) -> Id {
    let mut id = [0; ID_SIZE];
    id[..8].copy_from_slice(&position.to_le_bytes());
    id[8..16].copy_from_slice(&version.to_le_bytes());
    id[16..].copy_from_slice(&(position ^ version.rotate_left(17)).to_le_bytes());
    id
}

/// The stamp a put of `position` at `version` carries: decreasing in the
/// version for odd positions, so no test leans on stamps that grow.
pub(crate) fn stamp(position: u64, version: u64) -> u64 {
    if position % 2 == 1 {
        u64::MAX - version
    } else {
        position.rotate_left(32) ^ version
    }
}

pub(crate) fn payload(position: u64, version: u64, len: usize) -> Vec<u8> {
    let seed = position.wrapping_mul(31) ^ version.wrapping_mul(131);
    (0..len)
        .map(|at| (seed.wrapping_add(at as u64) % 251) as u8)
        .collect()
}

type J = Journal<SimStorageProvider>;

async fn create(sim: &mut SimWorld) -> J {
    run(sim, move |provider| async move {
        Journal::<_>::create(provider, DIR, JOURNAL, config(), b"born").await
    })
    .await
    .expect("create")
}

async fn reopen(sim: &mut SimWorld) -> Result<(J, Recovery), OpenError> {
    run(sim, move |provider| async move {
        Journal::<_>::open(provider, DIR, JOURNAL, config()).await
    })
    .await
    .map(|found| found.expect("a journal is there"))
}

/// Commit one batch of puts `(position, version, len)`.
async fn put(sim: &mut SimWorld, journal: J, puts: &[(u64, u64, usize)]) -> J {
    let mut batch = Batch::new();
    for &(position, version, len) in puts {
        batch.put(
            position,
            stamp(position, version),
            id(position, version),
            payload(position, version, len),
        );
    }
    commit(sim, journal, batch).await.expect("commit")
}

async fn commit(sim: &mut SimWorld, mut journal: J, batch: Batch) -> Result<J, CommitError> {
    run(sim, move |_| async move {
        journal.commit(batch).await.map(|()| journal)
    })
    .await
}

async fn read(
    sim: &mut SimWorld,
    mut journal: J,
    position: u64,
) -> (J, Result<Vec<u8>, ReadError>) {
    run(sim, move |_| async move {
        let read = journal.read(position).await.map(|entry| entry.payload);
        (journal, read)
    })
    .await
}

/// The live `position` carries the identity and the stamp of its put at
/// `version`, in its entry and in its layout.
async fn assert_written(sim: &mut SimWorld, mut journal: J, position: u64, version: u64) -> J {
    assert_eq!(
        layout(sim, &mut journal, position).await.id,
        id(position, version)
    );
    let (journal, entry) = run(sim, move |_| async move {
        let entry = journal.read(position).await;
        (journal, entry)
    })
    .await;
    let entry = entry.expect("intact");
    assert_eq!(entry.key, position);
    assert_eq!(entry.id, id(position, version));
    assert_eq!(entry.stamp, stamp(position, version));
    journal
}

/// Flip one bit of `path` at `offset`: bit rot at an exact spot.
async fn flip(sim: &mut SimWorld, path: String, offset: u64) {
    run(sim, |provider| async move {
        let file = provider.open(&path, OpenOptions::read_write()).await?;
        let mut byte = [0u8; 1];
        file.read_at(offset, &mut byte).await?;
        byte[0] ^= 0x10;
        file.write_at(offset, &byte).await?;
        file.sync_all().await
    })
    .await
    .expect("flip a bit");
}

async fn file_size(sim: &mut SimWorld, path: String) -> u64 {
    run(sim, move |provider| async move {
        let file = provider.open(&path, OpenOptions::read_only()).await?;
        file.size().await
    })
    .await
    .expect("a file size")
}

/// Zero `len` bytes of `path` at `offset`: a write that never landed.
async fn zero(sim: &mut SimWorld, path: String, offset: u64, len: u64) {
    run(sim, move |provider| async move {
        let file = provider.open(&path, OpenOptions::read_write()).await?;
        file.write_at(offset, &vec![0; usize::try_from(len).expect("small")])
            .await?;
        file.sync_all().await
    })
    .await
    .expect("zero a range");
}

async fn names(sim: &mut SimWorld) -> Vec<String> {
    let mut names = run(sim, |provider| async move { provider.list_dir(DIR).await })
        .await
        .expect("list");
    names.sort();
    names
}

/// Where the live `position` is on the disk, stepping the world until the
/// journal knows it.
async fn layout(sim: &mut SimWorld, journal: &mut J, position: u64) -> Layout {
    sim.drive(layout_now(journal, position)).await
}

/// Where the live `position` is on the disk, in a world that runs.
async fn layout_now(journal: &mut J, position: u64) -> Layout {
    let layout = journal.layout(position).await;
    layout
        .expect("the journal knows its places")
        .expect("a live position")
}

/// A byte of `position`'s hint record, and a byte of its payload.
async fn spots(
    sim: &mut SimWorld,
    journal: &mut J,
    position: u64,
) -> ((String, u64), (String, u64)) {
    let layout = layout(sim, journal, position).await;
    (
        (layout.record.path, layout.record.bytes.start + 30),
        (layout.entry.path, layout.entry.bytes.end - 1),
    )
}

/// A byte of `position`'s entry header: damage there leaves nothing of the
/// entry, where a payload byte leaves its header.
async fn header_spot(sim: &mut SimWorld, journal: &mut J, position: u64) -> (String, u64) {
    let layout = layout(sim, journal, position).await;
    (layout.entry.path, layout.entry.bytes.start + 30)
}

/// A journal with five batches of one put each, at positions 1 to 5, each
/// payload 100 bytes, closed and reopened: the five batches are in a sealed
/// pair, and the reopen started a new one.
async fn five(sim: &mut SimWorld) -> J {
    let mut journal = create(sim).await;
    for position in 1..=5 {
        journal = put(sim, journal, &[(position, 1, 100)]).await;
    }
    journal
}

#[test]
fn positions_in_any_order_survive_reopen() {
    runtime().block_on(async {
        let mut sim = sim(1);
        let journal = create(&mut sim).await;
        // A lagging writer: high positions first, gaps, then old ones, then
        // an overwrite.
        let journal = put(&mut sim, journal, &[(40, 1, 100), (3, 1, 10)]).await;
        let journal = put(&mut sim, journal, &[(7, 1, 0), (1, 1, 3000)]).await;
        let journal = put(&mut sim, journal, &[(3, 2, 55)]).await;
        drop(journal);
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.last_batch, 3);
        assert!(recovery.corrupt.is_empty() && !recovery.torn && recovery.rebuilt == 0);
        let positions: Vec<u64> = journal.positions().map(|(p, _)| p).collect();
        assert_eq!(positions, vec![1, 3, 7, 40]);
        assert_eq!(journal.meta(), b"born");
        let mut journal = journal;
        for (position, version, len) in [(1, 1, 3000), (3, 2, 55), (7, 1, 0), (40, 1, 100)] {
            let (back, bytes) = read(&mut sim, journal, position).await;
            journal = back;
            assert_eq!(bytes.expect("intact"), payload(position, version, len));
            assert_eq!(journal.state(position), State::Live);
            journal = assert_written(&mut sim, journal, position, version).await;
        }
    });
}

#[test]
fn an_empty_directory_holds_no_journal_and_create_refuses_an_existing_one() {
    runtime().block_on(async {
        let mut sim = sim(2);
        let none = run(&mut sim, |provider| async move {
            Journal::<_>::open(provider, DIR, JOURNAL, config())
                .await
                .map(|found| found.is_none())
        })
        .await;
        assert!(none.expect("open"), "no journal yet");
        drop(create(&mut sim).await);
        let again = run(&mut sim, |provider| async move {
            Journal::<_>::create(provider, DIR, JOURNAL, config(), b"")
                .await
                .map(drop)
        })
        .await;
        assert!(matches!(again, Err(OpenError::AlreadyExists)), "{again:?}");
        let wrong = run(&mut sim, |provider| async move {
            Journal::<_>::open(provider, DIR, JournalId(7), config())
                .await
                .map(drop)
        })
        .await;
        assert!(
            matches!(wrong, Err(OpenError::WrongJournal { .. })),
            "{wrong:?}"
        );
    });
}

#[test]
fn each_open_starts_a_new_pair_and_a_big_log_rolls() {
    runtime().block_on(async {
        let mut sim = sim(3);
        let mut journal = create(&mut sim).await;
        assert_eq!(journal.pairs(), vec![1]);
        // 40 batches of 3000 bytes pass the 64 KiB limit about once a
        // twentieth of the way.
        for version in 1..=40 {
            journal = put(&mut sim, journal, &[(version, version, 3000)]).await;
        }
        let rolled = journal.pairs().len();
        assert!(rolled > 1, "the log rolled: {:?}", journal.pairs());
        drop(journal);
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(journal.pairs().len(), rolled + 1, "the open started a pair");
        assert_eq!(recovery.last_batch, 40);
        let mut journal = journal;
        for version in 1..=40 {
            let (back, bytes) = read(&mut sim, journal, version).await;
            journal = back;
            assert_eq!(bytes.expect("intact"), payload(version, version, 3000));
        }
        // An open with no commit after it leaves an empty pair, and the
        // next open goes on with that one.
        drop(journal);
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(journal.pairs().len(), rolled + 1);
        assert_eq!(journal.last_batch(), 40);
    });
}

/// The sizes of pair `number`'s data and hint files.
async fn pair_sizes(sim: &mut SimWorld, number: u64) -> (u64, u64) {
    run(sim, move |provider| async move {
        let mut sizes = [0; 2];
        for (at, ext) in ["data", "hint"].into_iter().enumerate() {
            let path = format!("{DIR}/{number:020}.{ext}");
            sizes[at] = provider
                .open(&path, OpenOptions::read_only())
                .await?
                .size()
                .await?;
        }
        Ok::<_, std::io::Error>((sizes[0], sizes[1]))
    })
    .await
    .expect("sizes")
}

#[test]
fn files_grow_ahead_in_steps_and_their_zeros_read_as_nothing() {
    runtime().block_on(async {
        let mut sim = sim(4);
        let step = config().grow_step;
        let mut journal = create(&mut sim).await;
        // Created: the headers alone. Nothing is grown before a batch.
        assert_eq!(pair_sizes(&mut sim, 1).await, (4096, 4096));
        // Each file doubles from its header up to a whole step: one block,
        // then two, then four, then a step at a time.
        let mut sizes = Vec::new();
        let batches = 2 * step / 4096;
        for position in 1..=batches {
            journal = put(&mut sim, journal, &[(position, 1, 100)]).await;
            sizes.push(pair_sizes(&mut sim, 1).await.0);
        }
        sizes.dedup();
        assert_eq!(sizes, vec![8192, 16384, 32768, 16384 + 2 * step]);
        assert_eq!(pair_sizes(&mut sim, 1).await.1, 16384 + 2 * step);
        // A batch of more than a quarter of a step appends: the data file
        // ends where the batch ends, and no zeros follow it.
        let big = usize::try_from(2 * step).expect("small");
        journal = put(&mut sim, journal, &[(100, 1, big)]).await;
        let data_end = 4096 + batches * 4096 + (64 + 2 * step).div_ceil(4096) * 4096;
        let (data, hint) = pair_sizes(&mut sim, 1).await;
        assert_eq!(data, data_end, "appended");
        assert_eq!(hint, 16384 + 2 * step, "one more hint block fits");
        drop(journal);
        // The open reads the zeros past the last batch as the end of the
        // log: every batch is back, none torn, nothing damaged.
        let (mut journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.last_batch, batches + 1);
        assert!(!recovery.torn && recovery.corrupt.is_empty() && recovery.rebuilt == 0);
        for position in 1..=batches {
            let (back, bytes) = read(&mut sim, journal, position).await;
            journal = back;
            assert_eq!(bytes.expect("intact"), payload(position, 1, 100));
        }
        let (back, bytes) = read(&mut sim, journal, 100).await;
        journal = back;
        assert_eq!(bytes.expect("intact"), payload(100, 1, big));
        // The open trimmed the sealed pair at its fence: no zeros are left.
        assert_eq!(
            pair_sizes(&mut sim, 1).await,
            (data_end, 4096 + (batches + 1) * 4096)
        );
        drop(journal);
        // A step that is not a whole number of blocks, or under four blocks
        // (every write would append), is refused.
        for grow_step in [4096 + 512, 8192] {
            let bad = JournalConfig {
                grow_step,
                ..config()
            };
            let refused = run(&mut sim, move |provider| async move {
                Journal::<_>::open(provider, DIR, JOURNAL, bad)
                    .await
                    .map(|_| ())
            })
            .await;
            assert!(
                matches!(refused, Err(OpenError::InvalidConfig(_))),
                "{grow_step}: {refused:?}"
            );
        }
    });
}

/// The hint file of a sealed pair is read a window at a time. Whatever the
/// window, an open finds the same: batches that end in the middle of one, a
/// batch larger than one, and a damaged record at its far end.
#[test]
fn an_open_finds_the_same_with_any_hint_window() {
    runtime().block_on(async {
        let mut sim = sim(4);
        let mut journal = create(&mut sim).await;
        let mut next = 1;
        for size in [1_u64, 40, 3, 200, 64, 33, 1, 100] {
            let puts: Vec<_> = (next..next + size).map(|at| (at, 1, 50)).collect();
            journal = put(&mut sim, journal, &puts).await;
            next += size;
        }
        // Record 190 of the batch of 200, in its sixth hint block.
        let damaged = 1 + 40 + 3 + 190;
        let ((hint, at), _) = spots(&mut sim, &mut journal, damaged).await;
        drop(journal);
        // This open seals the pair.
        drop(reopen(&mut sim).await.expect("reopen"));
        for hint_window in [4096, 8192, 1 << 20] {
            // The open before wrote the record back.
            flip(&mut sim, hint.clone(), at).await;
            let config = JournalConfig {
                hint_window,
                ..config()
            };
            let (mut journal, recovery) = run(&mut sim, move |provider| async move {
                Journal::<_>::open(provider, DIR, JOURNAL, config).await
            })
            .await
            .expect("open")
            .expect("a journal is there");
            assert_eq!(recovery.rebuilt, 1, "{hint_window}: {recovery:?}");
            assert!(recovery.corrupt.is_empty() && !recovery.torn);
            assert_eq!(recovery.last_batch, 8);
            assert!(
                journal.positions().map(|(at, _)| at).eq(1..next),
                "{hint_window}"
            );
            for position in 1..next {
                journal = assert_written(&mut sim, journal, position, 1).await;
            }
        }
        // No window, or a part of a block, is refused.
        for hint_window in [0, 4096 + 512] {
            let bad = JournalConfig {
                hint_window,
                ..config()
            };
            let refused = run(&mut sim, move |provider| async move {
                Journal::<_>::open(provider, DIR, JOURNAL, bad)
                    .await
                    .map(|_| ())
            })
            .await;
            assert!(
                matches!(refused, Err(OpenError::InvalidConfig(_))),
                "{hint_window}: {refused:?}"
            );
        }
    });
}

/// The bytes past the end of a sealed pair (grown zeros, a torn batch) go
/// for good: no crash after the open brings them back, and an open cuts them
/// again when a crash came between the header of the new pair and the cut.
#[test]
fn a_sealed_pair_is_cut_for_good() {
    runtime().block_on(async {
        for seed in 0..16 {
            let mut sim = sim(seed);
            drop(five(&mut sim).await);
            let grown = pair_sizes(&mut sim, 1).await;
            drop(reopen(&mut sim).await.expect("the open seals pair 1"));
            let cut = pair_sizes(&mut sim, 1).await;
            assert!(cut.0 < grown.0, "{cut:?} of {grown:?}");
            sim.simulate_crash_for_process(ip(), true);
            assert_eq!(pair_sizes(&mut sim, 1).await, cut, "seed {seed}: crash");
            for (ext, end) in [("data", cut.0), ("hint", cut.1)] {
                zero(&mut sim, format!("{DIR}/{:020}.{ext}", 1), end, 4096).await;
            }
            assert_ne!(pair_sizes(&mut sim, 1).await, cut);
            drop(reopen(&mut sim).await.expect("the open cuts pair 1 again"));
            sim.simulate_crash_for_process(ip(), true);
            assert_eq!(pair_sizes(&mut sim, 1).await, cut, "seed {seed}: again");
            let (mut journal, recovery) = reopen(&mut sim).await.expect("reopen");
            assert!(!recovery.torn && recovery.corrupt.is_empty());
            assert_eq!(recovery.last_batch, 5);
            for position in 1..=5 {
                let (back, bytes) = read(&mut sim, journal, position).await;
                journal = back;
                bytes.expect("every record is there");
            }
        }
    });
}

#[test]
fn the_floor_and_tombstones_free_the_oldest_pairs_without_resurrection() {
    runtime().block_on(async {
        let mut sim = sim(4);
        let mut journal = create(&mut sim).await;
        for version in 1..=30 {
            journal = put(&mut sim, journal, &[(version, version, 3000)]).await;
        }
        // A tombstone in a later pair clears a put of the first pair.
        let mut batch = Batch::new();
        batch.clear(25..27, 1);
        journal = commit(&mut sim, journal, batch).await.expect("clear");
        assert_eq!(journal.state(25), State::Empty);
        let before = names(&mut sim).await.len();
        // A floor raise frees every pair before the oldest live position.
        let mut batch = Batch::new();
        batch.truncate_prefix(24);
        journal = commit(&mut sim, journal, batch).await.expect("floor");
        let after = names(&mut sim).await;
        assert!(after.len() < before, "pairs were deleted: {after:?}");
        assert!(!after.contains(&"00000000000000000001.data".to_string()));
        drop(journal);
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(*journal.floor(), 24);
        let positions: Vec<u64> = journal.positions().map(|(p, _)| p).collect();
        assert_eq!(positions, vec![24, 27, 28, 29, 30], "nothing came back");
        let below = commit(&mut sim, journal, {
            let mut batch = Batch::new();
            batch.put(3, 3, id(3, 9), b"x".to_vec());
            batch
        })
        .await;
        assert!(
            matches!(below, Err(CommitError::BelowFloor { key: 3, floor: 24 })),
            "{below:?}"
        );
    });
}

#[test]
fn a_clear_reaches_the_last_position_and_stays_across_a_reopen() {
    runtime().block_on(async {
        let mut sim = sim(5);
        let mut journal = create(&mut sim).await;
        let last = u64::MAX;
        journal = put(
            &mut sim,
            journal,
            &[(4, 1, 10), (9, 1, 10), (last - 1, 1, 10), (last, 1, 10)],
        )
        .await;
        // A clear to the end of the positions takes `u64::MAX` too.
        let mut batch = Batch::new();
        batch.clear(last - 1.., 1);
        journal = commit(&mut sim, journal, batch).await.expect("clear");
        assert_eq!(journal.state(last - 1), State::Empty);
        assert_eq!(journal.state(last), State::Empty);
        // Each form of range ends where it says.
        journal = put(&mut sim, journal, &[(last, 2, 10)]).await;
        let mut batch = Batch::new();
        batch.clear(last..last, 1).clear(5..last, 1);
        journal = commit(&mut sim, journal, batch)
            .await
            .expect("exclusive end");
        let positions: Vec<u64> = journal.positions().map(|(p, _)| p).collect();
        assert_eq!(positions, vec![4, last], "an exclusive end keeps its end");
        let mut batch = Batch::new();
        batch.clear(last..=last, 1);
        journal = commit(&mut sim, journal, batch).await.expect("inclusive");
        let positions: Vec<u64> = journal.positions().map(|(p, _)| p).collect();
        assert_eq!(positions, vec![4]);
        journal = put(&mut sim, journal, &[(last, 3, 10)]).await;
        let mut batch = Batch::new();
        batch.clear(.., 1);
        journal = commit(&mut sim, journal, batch).await.expect("all");
        assert_eq!(journal.positions().count(), 0, "`..` clears every position");
        journal = put(&mut sim, journal, &[(7, 4, 10), (last, 4, 10)]).await;
        let mut batch = Batch::new();
        batch.clear(8..=last, 1);
        journal = commit(&mut sim, journal, batch).await.expect("to the last");
        drop(journal);
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        let positions: Vec<u64> = journal.positions().map(|(p, _)| p).collect();
        assert_eq!(
            positions,
            vec![7],
            "the tombstone at u64::MAX holds after a reopen"
        );
    });
}

#[test]
fn a_damaged_hint_record_is_rebuilt_from_its_intact_entry() {
    runtime().block_on(async {
        let mut sim = sim(5);
        let mut journal = five(&mut sim).await;
        let ((hint, at), _) = spots(&mut sim, &mut journal, 3).await;
        drop(journal);
        flip(&mut sim, hint, at).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("one fault never refuses");
        assert_eq!(recovery.rebuilt, 1);
        assert_eq!(recovery.corrupt, Vec::new());
        let (_, bytes) = read(&mut sim, journal, 3).await;
        assert_eq!(bytes.expect("intact"), payload(3, 1, 100));
    });
}

#[test]
fn a_damaged_entry_under_an_intact_hint_is_reported_by_identity_never_dropped() {
    runtime().block_on(async {
        let mut sim = sim(6);
        let mut journal = five(&mut sim).await;
        let (_, (entry, at)) = spots(&mut sim, &mut journal, 2).await;
        drop(journal);
        flip(&mut sim, entry, at).await;
        // Before the last batch, the open trusts the hint; the read finds
        // the damage and names the entry.
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(journal.state(2), State::Live);
        let (mut journal, bytes) = read(&mut sim, journal, 2).await;
        assert!(
            matches!(bytes, Err(ReadError::Damaged { key: 2, id, .. }) if id == id_of(2)),
            "{bytes:?}"
        );
        let replay = run(&mut sim, move |_| async move {
            journal.replay(.., u64::MAX).await
        })
        .await
        .expect("replay")
        .entries;
        let damaged: Vec<u64> = replay
            .iter()
            .filter(|(_, read)| read.is_err())
            .map(|(p, _)| *p)
            .collect();
        assert_eq!(
            damaged,
            vec![2],
            "the replay answers what each read answers"
        );
    });
}

#[test]
fn a_read_that_finds_damage_marks_the_entry_corrupt_and_the_scrub_does_not_report_it_again() {
    runtime().block_on(async {
        let mut sim = sim(6);
        let mut journal = five(&mut sim).await;
        let (_, (entry, at)) = spots(&mut sim, &mut journal, 2).await;
        drop(journal);
        flip(&mut sim, entry, at).await;
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        let (journal, bytes) = read(&mut sim, journal, 2).await;
        assert!(
            matches!(bytes, Err(ReadError::Damaged { key: 2, .. })),
            "{bytes:?}"
        );
        // The caller knows the damage: the journal keeps it, so a scrub of a
        // running node does not report it again after each reopen.
        assert!(matches!(journal.state(2), State::Corrupt { .. }));
        assert_eq!(known_damage(&journal), [(2, id_of(2))]);
        let (journal, pass) = scrub_pass(&mut sim, journal, 64 << 10).await;
        assert_eq!(pass.damaged, Vec::new(), "known damage is not news");
        // A write of the key ends the damage.
        let journal = put(&mut sim, journal, &[(2, 2, 100)]).await;
        assert_eq!(journal.state(2), State::Live);
        assert_eq!(known_damage(&journal), []);
        let (_, bytes) = read(&mut sim, journal, 2).await;
        assert_eq!(bytes.expect("written again"), payload(2, 2, 100));
    });
}

#[test]
fn a_replay_that_finds_damage_marks_the_entry_corrupt() {
    runtime().block_on(async {
        let mut sim = sim(6);
        let mut journal = five(&mut sim).await;
        let (_, (entry, at)) = spots(&mut sim, &mut journal, 2).await;
        drop(journal);
        flip(&mut sim, entry, at).await;
        let (mut journal, _) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(journal.state(2), State::Live);
        let (journal, replay) = run(&mut sim, move |_| async move {
            let replay = journal.replay(.., u64::MAX).await;
            (journal, replay)
        })
        .await;
        let replay = replay.expect("replay").entries;
        assert!(
            replay
                .iter()
                .any(|(p, read)| *p == 2 && matches!(read, Err(ReadError::Damaged { .. }))),
            "{replay:?}"
        );
        assert!(matches!(journal.state(2), State::Corrupt { .. }));
        let (_, pass) = scrub_pass(&mut sim, journal, 64 << 10).await;
        assert_eq!(pass.damaged, Vec::new(), "the replay told the caller");
    });
}

#[test]
fn a_replay_stops_at_its_limit_and_goes_on_from_there() {
    runtime().block_on(async {
        let mut sim = sim(6);
        let mut journal = five(&mut sim).await;
        let (_, (entry, at)) = spots(&mut sim, &mut journal, 2).await;
        flip(&mut sim, entry, at).await;
        // An entry of `five`: its header, its key and 100 bytes, padded.
        let entry = (72_u64 + 8 + 100).next_multiple_of(8);
        // The range, the limit, the positions of each part.
        let cases: [(_, u64, &[&[u64]]); 7] = [
            (1..6, 0, &[&[1], &[2], &[3], &[4], &[5]]),
            (1..6, entry, &[&[1], &[2], &[3], &[4], &[5]]),
            (1..6, 2 * entry - 1, &[&[1], &[2], &[3], &[4], &[5]]),
            (1..6, 2 * entry, &[&[1, 2], &[3, 4], &[5]]),
            (2..5, 3 * entry, &[&[2, 3, 4]]),
            (0..4, u64::MAX, &[&[1, 2, 3]]),
            (9..12, 0, &[&[]]),
        ];
        for (range, limit, parts) in cases {
            let mut start = range.start;
            for (index, want) in parts.iter().enumerate() {
                let end = range.end;
                let (back, part) = run(&mut sim, move |_| async move {
                    let part = journal.replay(start..end, limit).await;
                    (journal, part)
                })
                .await;
                journal = back;
                let part = part.expect("replay");
                let keys: Vec<u64> = part.entries.iter().map(|(key, _)| *key).collect();
                assert_eq!(keys, *want, "{range:?} up to {limit}");
                for (key, read) in &part.entries {
                    assert_eq!(read.is_err(), *key == 2, "{key}: {read:?}");
                }
                let next = parts.get(index + 1).map(|keys| keys[0]);
                assert_eq!(part.next, next, "{range:?} up to {limit}");
                start = next.unwrap_or(end);
            }
        }
    });
}

fn id_of(position: u64) -> Id {
    id(position, 1)
}

/// What [`Journal::damaged`] lists: the keys whose state is corrupt, and no
/// other.
fn known_damage(journal: &J) -> Vec<(u64, Id)> {
    let known = journal.damaged();
    let corrupt: Vec<(u64, Id)> = journal
        .positions()
        .filter_map(|(position, state)| match state {
            State::Corrupt { id, .. } => Some((position, id)),
            _ => None,
        })
        .collect();
    assert_eq!(known, corrupt);
    known
}

#[test]
fn the_known_damage_goes_with_a_clear_a_floor_or_a_new_write() {
    runtime().block_on(async {
        let mut sim = sim(6);
        let mut journal = five(&mut sim).await;
        for position in 1..=4 {
            let (_, (entry, at)) = spots(&mut sim, &mut journal, position).await;
            flip(&mut sim, entry, at).await;
        }
        let (back, pass) = scrub_pass(&mut sim, journal, 64 << 10).await;
        journal = back;
        let all: Vec<(u64, Id)> = (1..=4).map(|p| (p, id_of(p))).collect();
        assert_eq!(pass.damaged, all, "the scrub reports each once");
        assert_eq!(known_damage(&journal), all);
        let mut batch = Batch::new();
        batch.clear(3..4, 1).truncate_prefix(2);
        journal = commit(&mut sim, journal, batch).await.expect("commit");
        assert_eq!(known_damage(&journal), [(2, id_of(2)), (4, id_of(4))]);
        journal = put(&mut sim, journal, &[(2, 2, 100), (4, 2, 100)]).await;
        assert_eq!(known_damage(&journal), []);
    });
}

#[test]
fn a_damaged_entry_in_the_last_batch_with_an_intact_hint_is_corrupt() {
    runtime().block_on(async {
        let mut sim = sim(7);
        let journal = create(&mut sim).await;
        let mut journal = put(&mut sim, journal, &[(1, 1, 100), (2, 1, 100)]).await;
        let (_, (entry, at)) = spots(&mut sim, &mut journal, 2).await;
        drop(journal);
        flip(&mut sim, entry, at).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.corrupt, vec![(2, id_of(2))]);
        assert_eq!(
            journal.state(2),
            State::Corrupt {
                id: id_of(2),
                stamp: stamp(2, 1)
            }
        );
        assert_eq!(journal.state(1), State::Live);
        // It stays corrupt across opens until the caller writes it again.
        drop(journal);
        // Sealed now: the open trusts its hint and the read finds the
        // damage again.
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        let (journal, bytes) = read(&mut sim, journal, 2).await;
        assert!(
            matches!(bytes, Err(ReadError::Damaged { key: 2, .. })),
            "{bytes:?}"
        );
        let journal = put(&mut sim, journal, &[(2, 2, 10)]).await;
        assert_eq!(journal.state(2), State::Live);
    });
}

#[test]
fn a_damaged_hint_and_entry_before_the_last_batch_refuse_to_open() {
    runtime().block_on(async {
        let mut sim = sim(8);
        let mut journal = five(&mut sim).await;
        let ((hint, hint_at), _) = spots(&mut sim, &mut journal, 3).await;
        let (entry, entry_at) = header_spot(&mut sim, &mut journal, 3).await;
        drop(journal);
        flip(&mut sim, hint, hint_at).await;
        flip(&mut sim, entry, entry_at).await;
        let opened = reopen(&mut sim).await;
        assert!(
            matches!(opened, Err(OpenError::DoubleFault { batch: 3, index: 0 })),
            "{opened:?}"
        );
    });
}

#[test]
fn a_damaged_hint_and_payload_under_an_intact_header_are_corruption() {
    runtime().block_on(async {
        let mut sim = sim(9);
        let mut journal = five(&mut sim).await;
        let ((hint, hint_at), (entry, entry_at)) = spots(&mut sim, &mut journal, 3).await;
        drop(journal);
        flip(&mut sim, hint, hint_at).await;
        flip(&mut sim, entry, entry_at).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("the header names the entry");
        assert_eq!(recovery.corrupt, vec![(3, id_of(3))]);
        assert_eq!(
            journal.state(3),
            State::Corrupt {
                id: id_of(3),
                stamp: stamp(3, 1)
            }
        );
    });
}

/// The last batch, its hint block lost (zeros, as a crash before the hint
/// write leaves it): the entries alone decide.
async fn last_batch_without_hints(sim: &mut SimWorld, tear_entry: bool, witnessed: bool) -> J {
    let journal = create(sim).await;
    let journal = put(sim, journal, &[(1, 1, 100)]).await;
    let mut batch = Batch::new();
    batch
        .put(2, 2, id(2, 1), payload(2, 1, 100))
        .put(3, 3, id(3, 1), payload(3, 1, 100));
    if witnessed {
        batch.set_meta("witness");
    }
    let mut journal = commit(sim, journal, batch).await.expect("commit");
    let layout = layout(sim, &mut journal, 2).await;
    let (entry, entry_at) = header_spot(sim, &mut journal, 3).await;
    drop(journal);
    zero(sim, layout.record.path, layout.record.bytes.start, 4096).await;
    if tear_entry {
        flip(sim, entry, entry_at).await;
    }
    let (journal, _) = reopen(sim).await.expect("reopen");
    journal
}

#[test]
fn a_last_batch_with_whole_entries_and_no_hints_is_kept_and_its_hints_written_back() {
    runtime().block_on(async {
        let mut sim = sim(10);
        let mut journal = last_batch_without_hints(&mut sim, false, false).await;
        assert_eq!(journal.state(2), State::Live);
        assert_eq!(journal.state(3), State::Live);
        // The hints are back on disk: a fault on an entry now is one fault.
        let (_, (entry, at)) = spots(&mut sim, &mut journal, 2).await;
        drop(journal);
        flip(&mut sim, entry, at).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("one fault");
        assert!(!recovery.torn);
        let (_, bytes) = read(&mut sim, journal, 2).await;
        assert!(
            matches!(bytes, Err(ReadError::Damaged { key: 2, .. })),
            "{bytes:?}"
        );
    });
}

#[test]
fn a_torn_last_batch_is_dropped_whole() {
    runtime().block_on(async {
        let mut sim = sim(11);
        let journal = last_batch_without_hints(&mut sim, true, false).await;
        assert_eq!(journal.state(2), State::Empty, "no part of a torn batch");
        assert_eq!(journal.state(3), State::Empty);
        assert_eq!(journal.state(1), State::Live);
        assert_eq!(journal.last_batch(), 1);
        // The next batch takes the dropped number; the fence keeps the
        // torn bytes out of every later open.
        let journal = put(&mut sim, journal, &[(4, 1, 10)]).await;
        assert_eq!(journal.last_batch(), 2);
        drop(journal);
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert!(
            !recovery.torn,
            "the tail was judged once, by the open that fenced it"
        );
        let positions: Vec<u64> = journal.positions().map(|(p, _)| p).collect();
        assert_eq!(positions, vec![1, 4]);
    });
}

/// A crash tore the last batch before its hints were written, and a fault
/// then damages the zeros where they would go. The journal cannot tell this
/// from an acknowledged batch with a damaged hint and a damaged entry, so it
/// refuses: the simulator must price the damage that way.
#[test]
fn damage_on_the_empty_hints_of_a_torn_last_batch_refuses_to_open() {
    runtime().block_on(async {
        let mut sim = sim(13);
        let journal = create(&mut sim).await;
        let journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
        let mut journal = put(&mut sim, journal, &[(2, 1, 100)]).await;
        let hints = layout(&mut sim, &mut journal, 2).await.record;
        let (entry, entry_at) = header_spot(&mut sim, &mut journal, 2).await;
        drop(journal);
        zero(&mut sim, hints.path.clone(), hints.bytes.start, 4096).await;
        flip(&mut sim, entry, entry_at).await;
        flip(&mut sim, hints.path, hints.bytes.start).await;
        let opened = reopen(&mut sim).await;
        assert!(
            matches!(opened, Err(OpenError::DoubleFault { batch: 2, index: 0 })),
            "{opened:?}"
        );
    });
}

/// Run `job` as a task of the process at [`ip`], for `steps` steps of the
/// world at most: a declaration belongs to the boot of its process. `None`
/// when the steps ran out, and the task is gone then.
fn run_as_process<T: Send + 'static>(
    sim: &mut SimWorld,
    steps: u64,
    job: impl Future<Output = T> + Send + 'static,
) -> Option<T> {
    let mut job = Some(job);
    let mut task = None;
    let mut left = steps;
    moonpool_sim::executor::Executor::new(0).block_on(std::future::poll_fn(|context| {
        let handle = task.get_or_insert_with(|| {
            let job = job.take().expect("spawned once");
            moonpool_sim::executor::spawn_owned("journal", ip(), job)
        });
        if let Poll::Ready(done) = Pin::new(handle).poll(context) {
            return Poll::Ready(Some(done.expect("the task ends")));
        }
        if sim.has_pending_events() {
            if left == 0 {
                return Poll::Ready(None);
            }
            left -= 1;
            sim.step();
        }
        context.waker().wake_by_ref();
        Poll::Pending
    }))
}

/// Open the journal as its process does, for `steps` steps at most.
fn open_as_process(
    sim: &mut SimWorld,
    config: JournalConfig,
    steps: u64,
) -> Option<Result<(J, Recovery), OpenError>> {
    let open = Journal::<_>::open(sim.storage_provider(ip()), DIR, JOURNAL, config);
    let opened = run_as_process(sim, steps, open)?;
    Some(opened.map(|found| found.expect("a journal is there")))
}

/// A crash cuts a large entry after its header, before its hint, and a fault
/// then damages the zeros where the hint would go. The journal takes the
/// batch for an acknowledged one: it holds the record, damaged. The simulator
/// must say the same, also when a crash cuts that open. (#842)
fn what_an_open_reports_after_a_cut_batch(config: &JournalConfig) {
    let mut reported = [0; 2];
    for seed in 0..360u64 {
        let mut sim = sim(seed);
        let provider = sim.storage_provider(ip());
        let created = config.clone();
        let (journal, hints) = run_as_process(&mut sim, u64::MAX, async move {
            let mut journal = Journal::<_>::create(provider, DIR, JOURNAL, created, b"born")
                .await
                .expect("create");
            let mut batch = Batch::new();
            batch.put(1, stamp(1, 1), id(1, 1), payload(1, 1, 100));
            journal.commit(batch).await.expect("commit");
            let hints = layout_now(&mut journal, 1).await.record;
            (journal, hints)
        })
        .expect("no step runs out");
        // The write of the entry is under way.
        run_as_process(&mut sim, 3, async move {
            let mut journal = journal;
            let mut batch = Batch::new();
            batch.put(2, stamp(2, 1), id(2, 1), payload(2, 1, 20_000));
            let _ = journal.commit(batch).await;
        });
        sim.simulate_crash_for_process(ip(), true);
        let empty = hints.bytes.start + 4096;
        let hit = empty..empty + 1;
        if sim
            .corrupt_process_file_bytes(ip(), &hints.path, hit)
            .is_err()
        {
            // The crash came before the commit grew the hint file.
            continue;
        }
        let cut_open = seed % 4 != 0;
        if cut_open {
            open_as_process(&mut sim, config.clone(), 1 + seed / 4 % 32);
            sim.simulate_crash_for_process(ip(), true);
        }
        let Some(Ok((_journal, recovery))) = open_as_process(&mut sim, config.clone(), u64::MAX)
        else {
            continue;
        };
        let damage = sim.record_damage(ip());
        for (position, _) in recovery.corrupt {
            assert!(
                damage.damaged.contains(&(SHARD.to_string(), position)),
                "seed {seed}: position {position} reads as damaged: {damage:?}"
            );
            reported[usize::from(cut_open)] += 1;
        }
    }
    assert!(
        reported.iter().all(|count| *count > 0),
        "some kind of open never met the case: {reported:?}"
    );
}

#[test]
fn what_an_open_reports_after_a_cut_batch_is_damaged_for_the_simulator() {
    what_an_open_reports_after_a_cut_batch(&config());
}

/// An open declares a torn batch again, and a crash cuts it. Then an entry of
/// the batch is damaged, and the next open drops the batch: it fences the pair
/// before the batch, and cuts the files there. A crash can come between the
/// two. From the fence on no open reads the batch, so the simulator must know
/// the version before of a position that the batch put again. A batch lies
/// between the two versions, because an open declares the records of the last
/// batch that it keeps again. (#986)
#[test]
fn a_dropped_batch_that_an_open_kept_never_hides_the_older_copy() {
    let mut met = 0;
    let older = |sim: &SimWorld| {
        let mut copies = sim.record_copies(ip()).into_iter();
        copies.any(|copy| copy.id == 1 && copy.locations.iter().all(|(_, at)| at.end <= 8192))
    };
    for (kept, dropped) in (16..26).flat_map(|kept| (10..50).map(move |dropped| (kept, dropped))) {
        let mut sim = sim(98);
        // A crash loses what no sync covered, and leaves zeros there: the
        // hints of the commit, then those of the open that it cuts.
        sim.set_storage_config(StorageConfiguration {
            clean_crash_probability: 0.0,
            crash_lost_probability: 1.0,
            garbage_fill_probability: 0.0,
            ..StorageConfiguration::fast_local()
        });
        let provider = sim.storage_provider(ip());
        let journal = run_as_process(&mut sim, u64::MAX, async move {
            let mut journal = Journal::<_>::create(provider, DIR, JOURNAL, config(), b"born")
                .await
                .expect("create");
            for position in [1, 3] {
                let (id, bytes) = (id(position, 1), payload(position, 1, 100));
                let mut batch = Batch::new();
                batch.put(position, stamp(position, 1), id, bytes);
                journal.commit(batch).await.expect("commit");
            }
            journal
        })
        .expect("no step runs out");
        run_as_process(&mut sim, 3, async move {
            let mut journal = journal;
            let mut batch = Batch::new();
            batch.put(1, stamp(1, 2), id(1, 2), payload(1, 2, 100));
            batch.put(2, stamp(2, 1), id(2, 1), payload(2, 1, 100));
            let _ = journal.commit(batch).await;
        });
        sim.simulate_crash_for_process(ip(), true);
        open_as_process(&mut sim, config(), kept);
        sim.simulate_crash_for_process(ip(), true);
        if older(&sim) {
            // The open did not come to its declarations.
            continue;
        }
        // The payload of the second entry of the batch.
        let data = format!("{DIR}/{:020}.data", 1);
        let at = 3 * 4096 + 260;
        sim.corrupt_process_file_bytes(ip(), &data, at..at + 1)
            .expect("damage the batch");
        open_as_process(&mut sim, config(), dropped);
        sim.simulate_crash_for_process(ip(), true);
        let known = older(&sim);
        let Some(Ok((_journal, recovery))) = open_as_process(&mut sim, config(), u64::MAX) else {
            continue;
        };
        if recovery.last_batch != 2 || recovery.torn {
            // The batch is not dropped, or was not fenced off yet.
            continue;
        }
        assert!(
            known,
            "cuts {kept} and {dropped}: the dropped batch hides the version before"
        );
        met += 1;
    }
    assert!(met > 0, "no crash ever came after the fence");
}

/// The same for a journal that names no shard and claims a copy of one. The
/// simulator forgot the damaged entry once the open had written the hints
/// back. (#910)
#[test]
fn what_an_open_reports_after_a_cut_batch_costs_a_claimed_copy() {
    what_an_open_reports_after_a_cut_batch(&JournalConfig {
        claims: vec![SHARD.to_string()],
        ..JournalConfig::small()
    });
}

/// A crash tears a batch that writes a position again beside a larger one,
/// and a second crash cuts the open that drops it. The version before is the
/// live copy: damage to it costs the simulator that copy. The entry of the
/// dropped batch, whole on the disk, must not stand in its place. (#912)
#[test]
fn a_dropped_batch_never_hides_the_live_copy_from_the_simulator() {
    let config = JournalConfig {
        claims: vec![SHARD.to_string()],
        ..JournalConfig::small()
    };
    let mut met = 0;
    for seed in 0..160u64 {
        let mut sim = sim(seed);
        let shards = sim.install_shard_book(&[ip()]);
        moonpool_buggify::shard!(
            SHARD,
            keep = moonpool_buggify::shard::Keep::AtLeast(0),
            members = [ip()],
            repairs = false
        );
        let provider = sim.storage_provider(ip());
        let created = config.clone();
        let journal = run_as_process(&mut sim, u64::MAX, async move {
            let mut journal = Journal::<_>::create(provider, DIR, JOURNAL, created, b"born")
                .await
                .expect("create");
            let mut batch = Batch::new();
            batch.put(1, stamp(1, 1), id(1, 1), payload(1, 1, 100));
            journal.commit(batch).await.expect("commit");
            journal
        })
        .expect("no step runs out");
        // The write of the entries is under way.
        run_as_process(&mut sim, 3, async move {
            let mut journal = journal;
            let mut batch = Batch::new();
            batch.put(1, stamp(1, 2), id(1, 2), payload(1, 2, 100));
            batch.put(2, stamp(2, 1), id(2, 1), payload(2, 1, 20_000));
            let _ = journal.commit(batch).await;
        });
        sim.simulate_crash_for_process(ip(), true);
        open_as_process(&mut sim, config.clone(), seed % 40);
        sim.simulate_crash_for_process(ip(), true);
        let Some(Ok((mut journal, recovery))) = open_as_process(&mut sim, config.clone(), u64::MAX)
        else {
            continue;
        };
        let positions: Vec<_> = journal.positions().map(|(p, _)| p).collect();
        if positions != [1] || !recovery.corrupt.is_empty() {
            // The batch landed whole, or reads as an acknowledged one.
            continue;
        }
        let entry = sim.block_on(seed, layout_now(&mut journal, 1)).entry;
        let last = entry.bytes.end - 1..entry.bytes.end;
        sim.corrupt_process_file_bytes(ip(), &entry.path, last)
            .expect("damage the live copy");
        assert_eq!(
            shards.lost(SHARD),
            BTreeSet::from([ip()]),
            "seed {seed}: the live copy is damaged"
        );
        met += 1;
        moonpool_buggify::shard::clear_sink();
    }
    assert!(met > 0, "no open ever dropped the batch");
}

#[test]
fn a_witnessed_last_batch_with_two_faults_refuses_to_open() {
    runtime().block_on(async {
        let mut sim = sim(12);
        let journal = create(&mut sim).await;
        let journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
        let mut batch = Batch::new();
        batch
            .put(2, 2, id(2, 1), payload(2, 1, 100))
            .set_meta("witness");
        let mut journal = commit(&mut sim, journal, batch).await.expect("commit");
        let ((hint, hint_at), _) = spots(&mut sim, &mut journal, 2).await;
        let (entry, entry_at) = header_spot(&mut sim, &mut journal, 2).await;
        drop(journal);
        flip(&mut sim, hint, hint_at).await;
        flip(&mut sim, entry, entry_at).await;
        let opened = reopen(&mut sim).await;
        assert!(
            matches!(
                opened,
                Err(OpenError::DoubleFault { batch: 2, .. } | OpenError::LostBatch { batch: 2 })
            ),
            "the metainfo proves the batch durable: {opened:?}"
        );
    });
}

/// A last batch of more than one hint block: its first hint block lost and
/// its first entry header damaged. The records of its second hint block are
/// intact and witness it, so the open refuses with a double fault; it must
/// not take the batch for a torn tail and drop it in silence.
#[test]
fn a_witnessed_last_batch_past_its_first_hint_block_with_two_faults_refuses_to_open() {
    runtime().block_on(async {
        let mut sim = sim(18);
        let journal = create(&mut sim).await;
        let journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
        // 70 writes: hint records 0 to 31 in the first block, 32 to 63 in
        // the second, 64 to 69 in the third. No metainfo in the batch, so
        // only its hints witness it.
        let puts: Vec<(u64, u64, usize)> = (10..80).map(|position| (position, 1, 20)).collect();
        let mut journal = put(&mut sim, journal, &puts).await;
        let first = layout(&mut sim, &mut journal, 10).await;
        assert_eq!(
            first.record.bytes.start % 4096,
            0,
            "a batch starts a hint block"
        );
        let second = layout(&mut sim, &mut journal, 42).await;
        assert_eq!(second.record.bytes.start, first.record.bytes.start + 4096);
        let (entry, entry_at) = header_spot(&mut sim, &mut journal, 10).await;
        drop(journal);
        zero(&mut sim, first.record.path, first.record.bytes.start, 4096).await;
        flip(&mut sim, entry, entry_at).await;
        let opened = reopen(&mut sim).await;
        assert!(
            matches!(opened, Err(OpenError::DoubleFault { batch: 2, index: 0 })),
            "hint records 32 to 69 witness batch 2: {opened:?}"
        );
    });
}

/// The same batch with only its first hint block lost: the entries are
/// whole, so the batch is kept and its hints written back.
#[test]
fn a_last_batch_past_its_first_hint_block_with_one_fault_is_kept() {
    runtime().block_on(async {
        let mut sim = sim(19);
        let journal = create(&mut sim).await;
        let journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
        let puts: Vec<(u64, u64, usize)> = (10..80).map(|position| (position, 1, 20)).collect();
        let mut journal = put(&mut sim, journal, &puts).await;
        let first = layout(&mut sim, &mut journal, 10).await;
        drop(journal);
        zero(&mut sim, first.record.path, first.record.bytes.start, 4096).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("one fault");
        assert!(!recovery.torn && recovery.corrupt.is_empty());
        assert_eq!(recovery.rebuilt, 32);
        for position in 10..80 {
            assert!(journal.state(position) == State::Live, "{position}");
        }
    });
}

#[test]
fn a_lost_batch_in_the_middle_is_refused_not_read_as_the_end() {
    runtime().block_on(async {
        let mut sim = sim(13);
        let journal = create(&mut sim).await;
        let mut journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
        for position in 2..=4 {
            journal = put(&mut sim, journal, &[(position, 1, 100)]).await;
        }
        // Batch 2 is in the middle of the active pair: no fence names it.
        let layout = layout(&mut sim, &mut journal, 2).await;
        drop(journal);
        zero(&mut sim, layout.record.path, layout.record.bytes.start, 128).await;
        zero(&mut sim, layout.entry.path, layout.entry.bytes.start, 72).await;
        let opened = reopen(&mut sim).await;
        assert!(
            matches!(
                opened,
                Err(OpenError::DoubleFault { batch: 2, .. } | OpenError::LostBatch { batch: 2 })
            ),
            "{opened:?}"
        );
    });
}

/// The whole last batch is gone, hints and entries, so nothing in the pair
/// says that the log was longer. The metainfo written after it does.
#[test]
fn a_lost_last_batch_is_refused_when_the_metainfo_proves_it() {
    runtime().block_on(async {
        for with_meta in [true, false] {
            let mut sim = sim(16);
            let journal = five(&mut sim).await;
            let mut batch = one(6, 100);
            if with_meta {
                batch.set_meta(b"after batch 6".to_vec());
            }
            let mut journal = commit(&mut sim, journal, batch).await.expect("commit");
            let layout = layout(&mut sim, &mut journal, 6).await;
            drop(journal);
            for (path, at) in [
                (layout.record.path, layout.record.bytes.start),
                (layout.entry.path, layout.entry.bytes.start),
            ] {
                zero(&mut sim, path, at, 4096).await;
            }
            match reopen(&mut sim).await {
                Err(OpenError::LostBatch { batch: 6 }) if with_meta => {}
                // Two faults that no evidence tells from the end of the log.
                Ok((journal, _)) if !with_meta => assert_eq!(journal.positions().count(), 5),
                other => panic!("metainfo {with_meta}: {:?}", other.map(|(_, r)| r)),
            }
        }
    });
}

#[test]
fn a_missing_pair_is_refused() {
    runtime().block_on(async {
        let mut sim = sim(14);
        let mut journal = create(&mut sim).await;
        for version in 1..=60 {
            journal = put(&mut sim, journal, &[(version, version, 3000)]).await;
        }
        assert!(journal.pairs().len() > 2);
        let middle = journal.pairs()[1];
        drop(journal);
        run(&mut sim, move |provider| async move {
            provider.delete(&format!("{DIR}/{middle:020}.hint")).await?;
            provider.delete(&format!("{DIR}/{middle:020}.data")).await
        })
        .await
        .expect("delete");
        let opened = reopen(&mut sim).await;
        assert!(
            matches!(opened, Err(OpenError::BadFile { .. })),
            "{opened:?}"
        );
    });
}

#[test]
fn one_damaged_header_copy_is_served_by_its_twin() {
    runtime().block_on(async {
        let mut sim = sim(15);
        let journal = five(&mut sim).await;
        drop(journal);
        flip(&mut sim, format!("{DIR}/00000000000000000001.data"), 40).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("the hint file's copy");
        assert_eq!(recovery.headers_damaged, 1);
        assert_eq!(journal.positions().count(), 5);
        drop(journal);
        // The open wrote the damaged copy of the sealed pair again, so it
        // serves when the other copy rots.
        flip(&mut sim, format!("{DIR}/00000000000000000001.hint"), 40).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("the data file's copy");
        assert_eq!(recovery.headers_damaged, 1);
        assert_eq!(journal.positions().count(), 5);
        drop(journal);
        for name in ["data", "hint"] {
            flip(&mut sim, format!("{DIR}/00000000000000000001.{name}"), 40).await;
        }
        let opened = reopen(&mut sim).await;
        assert!(
            matches!(opened, Err(OpenError::BadFile { .. })),
            "{opened:?}"
        );
    });
}

#[test]
fn metainfo_survives_either_copy_and_refuses_losing_both() {
    runtime().block_on(async {
        let mut sim = sim(16);
        let journal = create(&mut sim).await;
        let mut batch = Batch::new();
        batch.set_meta("vote=3");
        drop(commit(&mut sim, journal, batch).await.expect("commit"));
        flip(&mut sim, format!("{DIR}/meta"), 100).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("copy B");
        assert!(recovery.meta_repaired);
        assert_eq!(journal.meta(), b"vote=3");
        drop(journal);
        flip(&mut sim, format!("{DIR}/meta"), 100).await;
        flip(&mut sim, format!("{DIR}/meta"), 16 * 4096 + 100).await;
        let opened = reopen(&mut sim).await;
        assert!(matches!(opened, Err(OpenError::MetaLost)), "{opened:?}");
    });
}

#[test]
fn a_metainfo_that_lost_an_update_is_refused() {
    runtime().block_on(async {
        let mut sim = sim(17);
        let journal = create(&mut sim).await;
        let journal = put(&mut sim, journal, &[(1, 1, 10)]).await;
        let image = run(&mut sim, |provider| async move {
            let file = provider
                .open(&format!("{DIR}/meta"), OpenOptions::read_only())
                .await?;
            let mut image = vec![0; 17 * 4096];
            file.read_at(0, &mut image).await?;
            Ok::<_, std::io::Error>(image)
        })
        .await
        .expect("read meta");
        let mut batch = Batch::new();
        batch.put(2, 2, id(2, 1), b"x".to_vec()).set_meta("vote=4");
        let journal = commit(&mut sim, journal, batch).await.expect("commit");
        // A batch written under the new metainfo.
        let journal = put(&mut sim, journal, &[(3, 1, 10)]).await;
        drop(journal);
        // Both copies go back: two lost updates.
        run(&mut sim, move |provider| async move {
            let file = provider
                .open(&format!("{DIR}/meta"), OpenOptions::read_write())
                .await?;
            file.write_at(0, &image).await?;
            file.sync_all().await
        })
        .await
        .expect("roll back");
        let opened = reopen(&mut sim).await;
        assert!(
            matches!(
                opened,
                Err(OpenError::MetaUpdateLost { .. } | OpenError::LostBatch { .. })
            ),
            "{opened:?}"
        );
    });
}

#[test]
fn a_pair_without_metainfo_is_a_lost_journal_not_an_empty_one() {
    runtime().block_on(async {
        let mut sim = sim(18);
        drop(five(&mut sim).await);
        run(&mut sim, |provider| async move {
            provider.delete(&format!("{DIR}/meta")).await
        })
        .await
        .expect("delete");
        let opened = reopen_raw(&mut sim).await;
        assert!(matches!(opened, Err(OpenError::MetaLost)), "{opened:?}");
    });
}

async fn reopen_raw(sim: &mut SimWorld) -> Result<Option<(J, Recovery)>, OpenError> {
    run(sim, move |provider| async move {
        Journal::<_>::open(provider, DIR, JOURNAL, config()).await
    })
    .await
}

#[test]
fn a_pair_a_crash_left_half_created_is_deleted() {
    runtime().block_on(async {
        let mut sim = sim(19);
        drop(five(&mut sim).await);
        // The newest pair as a crash between its two files leaves it.
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        let newest = *journal.pairs().last().expect("a pair");
        drop(journal);
        run(&mut sim, move |provider| async move {
            provider.delete(&format!("{DIR}/{newest:020}.hint")).await
        })
        .await
        .expect("delete");
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.files_removed, 1);
        assert_eq!(journal.positions().count(), 5);
    });
}

#[test]
fn a_journal_of_another_format_version_is_unsupported() {
    runtime().block_on(async {
        let mut sim = sim(20);
        drop(create(&mut sim).await);
        // Rewrite copy A of the metainfo as version 6, intact.
        run(&mut sim, |provider| async move {
            let file = provider
                .open(&format!("{DIR}/meta"), OpenOptions::read_write())
                .await?;
            let mut block = vec![0; 4096];
            file.read_at(0, &mut block).await?;
            block[4] = 6;
            let sum = crc32c::crc32c(&block[..4092]);
            block[4092..].copy_from_slice(&sum.to_le_bytes());
            file.write_at(0, &block).await?;
            file.write_at(16 * 4096, &{
                let mut b = block.clone();
                b[6] = 1;
                let sum = crc32c::crc32c(&b[..4092]);
                b[4092..].copy_from_slice(&sum.to_le_bytes());
                b
            })
            .await?;
            file.sync_all().await
        })
        .await
        .expect("rewrite");
        let opened = reopen_raw(&mut sim).await;
        assert!(
            matches!(opened, Err(OpenError::UnsupportedVersion { found: 6, .. })),
            "{opened:?}"
        );
    });
}

/// A journal call that a test drops midway.
#[derive(Clone, Copy, Debug)]
enum Call {
    /// Commit a put of position 20, 3000 bytes.
    Commit,
    /// Merge with a budget that copies every live entry.
    Merge,
    /// Scrub with a budget that ends the pass.
    Scrub,
}

/// How a call ended.
#[derive(Debug, PartialEq)]
enum Outcome {
    Done,
    Poisoned,
    Failed(String),
}

impl Call {
    async fn on(self, journal: &mut J) -> Outcome {
        let result = match self {
            Call::Commit => {
                let mut batch = Batch::new();
                batch.put(20, stamp(20, 1), id(20, 1), payload(20, 1, 3000));
                journal.commit(batch).await
            }
            Call::Merge => journal.merge(1 << 20).await.map(drop),
            Call::Scrub => {
                return match journal.scrub(1 << 20).await {
                    Ok(_) => Outcome::Done,
                    Err(ScrubError::Poisoned) => Outcome::Poisoned,
                    Err(error) => Outcome::Failed(error.to_string()),
                };
            }
        };
        match result {
            Ok(()) => Outcome::Done,
            Err(CommitError::Poisoned) => Outcome::Poisoned,
            Err(error) => Outcome::Failed(error.to_string()),
        }
    }
}

/// Poll `call` on `journal` at most `polls` times, the world stepping
/// between two polls, then drop it. The outcome when it ended first. The
/// world finishes every I/O the call issued before the drop: a drop with
/// I/O in flight is a crash, which the crash loops cover.
async fn drop_after(
    sim: &mut SimWorld,
    journal: J,
    call: Call,
    polls: usize,
) -> (J, Option<Outcome>) {
    run(sim, move |_| async move {
        let mut journal = journal;
        let mut ended = None;
        {
            let mut future = Box::pin(call.on(&mut journal));
            for _ in 0..polls {
                if let std::task::Poll::Ready(outcome) = futures::poll!(future.as_mut()) {
                    ended = Some(outcome);
                    break;
                }
                tokio::task::yield_now().await;
            }
        }
        (journal, ended)
    })
    .await
}

/// The version and payload size of each position of [`old_pairs`].
fn old_pairs_put(position: u64) -> (u64, usize) {
    if position.is_multiple_of(2) {
        (2, 500)
    } else {
        (1, 3000)
    }
}

/// Positions 1 to 12 of 3000 bytes, then the even ones written again with
/// 500 bytes: several pairs, the old ones holding dead entries, so a merge
/// has entries to copy and pairs to delete.
async fn old_pairs(sim: &mut SimWorld) -> J {
    let mut journal = create(sim).await;
    for position in 1..=12 {
        journal = put(sim, journal, &[(position, 1, 3000)]).await;
    }
    for position in (2..=12).step_by(2) {
        journal = put(sim, journal, &[(position, 2, 500)]).await;
    }
    assert!(journal.pairs().len() >= 2, "{:?}", journal.pairs());
    journal
}

/// Read every entry of [`old_pairs`] through `journal`, and position 20:
/// whole, or absent unless `twenty` says a commit of it ended.
async fn assert_old_pairs(sim: &mut SimWorld, mut journal: J, at: &str, twenty: bool) -> J {
    for position in 1..=12 {
        let (version, len) = old_pairs_put(position);
        let (back, read) = read(sim, journal, position).await;
        journal = back;
        assert_eq!(
            read.ok(),
            Some(payload(position, version, len)),
            "{at}: position {position}"
        );
    }
    let (journal, found) = read(sim, journal, 20).await;
    match found {
        Ok(bytes) => assert_eq!(bytes, payload(20, 1, 3000), "{at}"),
        Err(ReadError::Empty { .. }) => {
            assert!(!twenty, "{at}: a commit that ended lost its batch");
        }
        Err(error) => panic!("{at}: position 20: {error}"),
    }
    journal
}

/// Drop `call` after one poll, then two, and so on until it ends by
/// itself. After each drop the kept journal either refuses the next call
/// as poisoned, or serves that call and still reads every entry. A reopen
/// then reads every entry of [`old_pairs`], and position 20 whole when a
/// commit of it ended (whole or absent when it was dropped), and takes
/// writes again. A commit dropped midway always poisons. A scrub runs over
/// a damaged header copy, so its drop points poison in two windows: the
/// metainfo scrub and the header rewrite.
async fn a_dropped_call_poisons_until_reopen(seed: u64, call: Call) {
    let mut poisoned = Vec::new();
    for polls in 1.. {
        let at = format!("{call:?} dropped after {polls} polls");
        let mut sim = sim(seed);
        let journal = old_pairs(&mut sim).await;
        if matches!(call, Call::Scrub) {
            flip(&mut sim, format!("{DIR}/00000000000000000001.hint"), 40).await;
        }
        let (mut journal, ended) = drop_after(&mut sim, journal, call, polls).await;
        if let Some(outcome) = &ended {
            assert_eq!(*outcome, Outcome::Done, "{at}");
        }
        let (back, again) = run(&mut sim, move |_| async move {
            let again = call.on(&mut journal).await;
            (journal, again)
        })
        .await;
        let commit = matches!(call, Call::Commit);
        match &again {
            Outcome::Poisoned => assert!(ended.is_none(), "{at}: poisoned after it ended"),
            Outcome::Done => {
                assert!(
                    !commit || ended.is_some(),
                    "{at}: a dropped commit did not poison"
                );
                // Memory still follows the disk.
                drop(assert_old_pairs(&mut sim, back, &at, commit).await);
            }
            Outcome::Failed(error) => panic!("{at}: the next call failed: {error}"),
        }
        if ended.is_none() {
            poisoned.push(again == Outcome::Poisoned);
        }
        let (journal, _) = reopen(&mut sim).await.expect("reopen after a drop");
        let twenty = commit && again == Outcome::Done;
        let journal = assert_old_pairs(&mut sim, journal, &at, twenty).await;
        let journal = put(&mut sim, journal, &[(21, 1, 100)]).await;
        let (_, last) = read(&mut sim, journal, 21).await;
        assert_eq!(last.ok(), Some(payload(21, 1, 100)), "{at}");
        if ended.is_some() {
            break;
        }
    }
    // Windows of consecutive drop points that poison.
    let windows = poisoned
        .iter()
        .zip(std::iter::once(&false).chain(&poisoned))
        .filter(|(now, before)| **now && !**before)
        .count();
    let want = if matches!(call, Call::Scrub) { 2 } else { 1 };
    assert!(
        windows >= want,
        "{call:?}: {windows} poisoning windows, want {want}: {poisoned:?}"
    );
}

#[test]
fn a_dropped_commit_poisons_the_journal_until_reopen() {
    runtime().block_on(a_dropped_call_poisons_until_reopen(21, Call::Commit));
}

#[test]
fn a_dropped_merge_poisons_the_journal_until_reopen() {
    runtime().block_on(a_dropped_call_poisons_until_reopen(22, Call::Merge));
}

#[test]
fn a_dropped_scrub_poisons_the_journal_until_reopen() {
    runtime().block_on(a_dropped_call_poisons_until_reopen(23, Call::Scrub));
}

/// What a failed commit tries to write: a batch at position 2 (a `len`-byte
/// payload), or only a new metainfo.
#[derive(Clone, Copy, Debug)]
enum Failing {
    Batch(usize),
    Meta,
}

/// A commit fails because the kernel could not write its pages back
/// (fsyncgate): it marks them clean, a later sync is a no-op, and reads go on
/// returning them, in the next process too. What the restart reads must be
/// what the device holds: a later power loss never changes it.
async fn fail_then_restart_then_crash(seed: u64, failing: Failing) {
    let at = format!("seed {seed} {failing:?}");
    let mut sim = sim(seed);
    let journal = create(&mut sim).await;
    let journal = put(&mut sim, journal, &[(1, 1, 100)]).await;

    let mut storage = StorageConfiguration::fast_local();
    storage.writeback_error_probability = 1.0;
    storage.writeback_error_revert_probability = if seed.is_multiple_of(2) { 0.0 } else { 1.0 };
    storage.writeback_error_reporting = [
        WritebackErrorReporting::Errseq,
        WritebackErrorReporting::OpenedBefore,
        WritebackErrorReporting::FirstCaller,
    ][usize::try_from(seed / 2 % 3).expect("small")];
    sim.set_storage_config(storage);
    let mut batch = Batch::new();
    match failing {
        Failing::Batch(len) => {
            batch.put(2, 2, id(2, 1), payload(2, 1, len));
        }
        Failing::Meta => {
            batch.set_meta("never durable");
        }
    }
    match commit(&mut sim, journal, batch).await {
        Err(CommitError::Io { durable, .. }) => assert_eq!(durable, Durable::Unknown, "{at}"),
        Err(other) => panic!("{at}: {other}"),
        Ok(_) => panic!("{at}: every writeback fails, the commit must too"),
    }

    // The disk is healthy again and the process restarts: no power loss,
    // the page cache survives.
    sim.set_storage_config(StorageConfiguration::fast_local());
    let peeked = run(&mut sim, |provider| async move {
        Journal::peek_meta(&provider, DIR, JOURNAL).await
    })
    .await
    .unwrap_or_else(|error| panic!("{at}: peek: {error}"))
    .expect("a journal is there");
    let (journal, _) = reopen(&mut sim)
        .await
        .unwrap_or_else(|error| panic!("{at}: a failed commit must never refuse an open: {error}"));
    let live = matches!(journal.state(2), State::Live);
    let meta = journal.meta().to_vec();
    assert_eq!(
        peeked, meta,
        "{at}: the peek and the open read the same device"
    );
    drop(journal);

    // Then the power is lost: what the restart read must survive it.
    sim.simulate_crash_for_process(ip(), true);
    let (journal, _) = reopen(&mut sim)
        .await
        .unwrap_or_else(|error| panic!("{at}: after the crash: {error}"));
    assert_eq!(
        matches!(journal.state(2), State::Live),
        live,
        "{at}: the restart read the page cache, not the device"
    );
    assert_eq!(journal.meta(), meta.as_slice(), "{at}");
    // A position the restart kept must read back whole from the device: its
    // hint alone, rewritten by the restart, would keep it live.
    if live {
        let (_, read) = read(&mut sim, journal, 2).await;
        assert!(
            read.is_ok(),
            "{at}: the restart kept an entry the device never held: {read:?}"
        );
    }
}

#[test]
fn a_failed_commit_is_never_read_back_from_the_page_cache() {
    runtime().block_on(async {
        for seed in 0..12 {
            for failing in [Failing::Batch(100), Failing::Batch(9000), Failing::Meta] {
                fail_then_restart_then_crash(seed, failing).await;
            }
        }
    });
}

fn seeds(default: u64) -> std::ops::RangeInclusive<u64> {
    let env = |name: &str| std::env::var(name).ok().and_then(|s| s.parse().ok());
    if let Some(seed) = env("JOURNAL_CRASH_SEED") {
        return seed..=seed;
    }
    1..=env("JOURNAL_CRASH_SEEDS").unwrap_or(default)
}

#[test]
fn under_the_papers_fault_model_batches_are_whole_or_absent_and_nothing_acknowledged_is_lost() {
    let mut tally = support::Tally::default();
    for seed in seeds(160) {
        crash_loop(seed, CrashModel::Paper, &mut tally);
    }
    eprintln!("paper: {tally:?}");
    assert!(tally.recoveries > 0 && tally.commits > 0);
    assert!(tally.torn > 0, "no crash ever tore a batch");
    assert!(tally.landed > 0, "no batch in flight ever landed whole");
    assert!(tally.rebuilt > 0, "no hint record was ever rebuilt");
    assert!(tally.hints_rewritten > 0, "no open ever wrote hints back");
    assert!(tally.prefix_dropped > 0, "no pair was ever freed");
    assert!(tally.pairs_merged > 0, "no merge ever deleted a pair");
    assert!(tally.scrub_passes > 0, "no scrub ever finished a pass");
    assert!(tally.hints_scrubbed > 0, "no scrub ever repaired a hint");
    assert!(
        tally.restarts_after_failure > 0,
        "no process ever restarted right after a failed commit"
    );
}

#[test]
fn under_moonpools_full_physics_batches_are_whole_or_absent_and_nothing_acknowledged_is_lost() {
    let mut tally = support::Tally::default();
    for seed in seeds(160) {
        crash_loop(seed, CrashModel::Harsh, &mut tally);
    }
    eprintln!("harsh: {tally:?}");
    assert!(tally.torn > 0, "no crash ever tore a batch");
    assert!(tally.landed > 0, "no batch in flight ever landed whole");
    assert!(tally.prefix_dropped > 0, "no pair was ever freed");
    assert!(tally.pairs_merged > 0, "no merge ever deleted a pair");
    assert!(tally.scrub_passes > 0, "no scrub ever finished a pass");
}

#[test]
fn one_damaged_header_copy_of_an_empty_only_pair_is_served_by_its_twin() {
    runtime().block_on(async {
        let mut sim = sim(31);
        let journal = create(&mut sim).await;
        let journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
        drop(journal);
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        // The floor passes every position: pair 1 holds nothing live and
        // goes, so the empty pair 2 is the only one left.
        let mut batch = Batch::new();
        batch.truncate_prefix(5);
        let journal = commit(&mut sim, journal, batch).await.expect("commit");
        assert_eq!(journal.pairs(), vec![2]);
        drop(journal);
        flip(&mut sim, format!("{DIR}/00000000000000000002.hint"), 40).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("the data file's copy serves");
        assert_eq!(recovery.headers_damaged, 1);
        assert_eq!(*journal.floor(), 5);
        assert_eq!(journal.positions().count(), 0);
    });
}

/// Five batches, then a crash after the data file of a new pair is durable
/// and before its hint file has its header: the pair holds one copy of the
/// header, and nothing else. Its number.
async fn half_made_pair(sim: &mut SimWorld) -> u64 {
    drop(five(sim).await);
    let (journal, _) = reopen(sim).await.expect("reopen");
    let newest = *journal.pairs().last().expect("a pair");
    drop(journal);
    run(sim, move |provider| async move {
        let path = format!("{DIR}/{newest:020}.hint");
        let file = provider.open(&path, OpenOptions::read_write()).await?;
        file.set_len(0).await?;
        file.sync_all().await
    })
    .await
    .expect("empty the hint file");
    newest
}

/// Commit a batch to the pair `newest`, then damage the header copy of its
/// data file: the copy of its hint file must serve.
async fn commit_needs_both_headers(sim: &mut SimWorld, journal: J, newest: u64) {
    let journal = put(sim, journal, &[(6, 1, 100)]).await;
    assert_eq!(journal.pairs().last(), Some(&newest), "no new pair");
    drop(journal);
    flip(sim, format!("{DIR}/{newest:020}.data"), 40).await;
    let (journal, _) = reopen(sim).await.expect("the hint file's copy serves");
    assert_eq!(journal.positions().count(), 6);
}

/// The open writes the missing header copy of a half-made pair and goes on
/// with the pair, so that one damage later does not make the journal
/// unreadable. (Issue #814.)
#[test]
fn an_open_completes_the_headers_of_a_half_made_pair() {
    runtime().block_on(async {
        let mut sim = sim(94);
        let newest = half_made_pair(&mut sim).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.headers_damaged, 1);
        commit_needs_both_headers(&mut sim, journal, newest).await;
    });
}

/// The same with a disk that is full at the open: the header copy waits for
/// the first batch. A scrub on the full disk says so and does no harm.
/// (Issue #814.)
#[test]
fn the_first_batch_completes_the_headers_that_a_full_disk_refused() {
    runtime().block_on(async {
        let mut sim = sim(95);
        let newest = half_made_pair(&mut sim).await;
        leave(&sim, 0);
        let (journal, _) = reopen(&mut sim).await.expect("open on the full disk");
        let (journal, found) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert_eq!((found.headers_repaired, found.headers_unrepaired), (0, 1));
        sim.set_disk_capacity(ip(), None);
        commit_needs_both_headers(&mut sim, journal, newest).await;
    });
}

/// A commit that is dropped after it wrote the header copy it owed leaves
/// the journal poisoned, as any commit that is dropped midway.
#[test]
fn a_commit_dropped_after_the_header_it_owed_poisons() {
    runtime().block_on(async {
        let mut dropped = 0;
        for polls in 1.. {
            let mut sim = sim(96);
            half_made_pair(&mut sim).await;
            leave(&sim, 0);
            let (journal, _) = reopen(&mut sim).await.expect("open on the full disk");
            sim.set_disk_capacity(ip(), None);
            let (mut journal, ended) = drop_after(&mut sim, journal, Call::Commit, polls).await;
            if let Some(outcome) = ended {
                assert_eq!(outcome, Outcome::Done);
                break;
            }
            dropped += 1;
            let next = run(&mut sim, move |_| async move {
                Call::Commit.on(&mut journal).await
            })
            .await;
            assert_eq!(next, Outcome::Poisoned, "dropped after {polls} polls");
        }
        assert!(
            dropped > 4,
            "the header, the growth and both files: {dropped}"
        );
    });
}

async fn merge(sim: &mut SimWorld, mut journal: J, budget: u64) -> (J, Merge) {
    run(sim, move |_| async move {
        let merge = journal.merge(budget).await.expect("merge");
        (journal, merge)
    })
    .await
}

async fn scrub(sim: &mut SimWorld, mut journal: J, budget: u64) -> (J, Result<Scrub, ScrubError>) {
    run(sim, move |_| async move {
        let scrub = journal.scrub(budget).await;
        (journal, scrub)
    })
    .await
}

/// Scrub until a pass ends; return the sum of what the calls did.
async fn scrub_pass(sim: &mut SimWorld, mut journal: J, budget: u64) -> (J, Scrub) {
    let mut total = Scrub::default();
    loop {
        let (back, found) = scrub(sim, journal, budget).await;
        journal = back;
        let found = found.expect("scrub");
        total.batches += found.batches;
        total.damaged.extend(found.damaged);
        total.hints_repaired += found.hints_repaired;
        total.hints_unrepaired += found.hints_unrepaired;
        total.meta_repaired += found.meta_repaired;
        total.headers_repaired += found.headers_repaired;
        total.headers_unrepaired += found.headers_unrepaired;
        total.reserve_repaired |= found.reserve_repaired;
        total.stale += found.stale;
        total.padding_repaired += found.padding_repaired;
        total.grown_repaired |= found.grown_repaired;
        if found.pass_done {
            total.pass_done = true;
            return (journal, total);
        }
    }
}

/// A random source that makes every active buggify site fire.
fn always() -> f64 {
    0.0
}

#[test]
fn a_merge_refuses_a_copy_that_changed_in_memory_and_writes_nothing() {
    runtime().block_on(async {
        let mut sim = sim(41);
        let mut journal = create(&mut sim).await;
        for position in 1..=12 {
            journal = put(&mut sim, journal, &[(position, 1, 3000)]).await;
        }
        // An open starts a new pair: the old one is the merge's input.
        drop(journal);
        let (mut journal, _) = reopen(&mut sim).await.expect("reopen");
        let pairs = journal.pairs().len();
        assert!(pairs >= 2, "{:?}", journal.pairs());
        let data_files = names(&mut sim).await;

        // Only the merge's flip site is on, and it fires on every call: one
        // bit of one copy changes between the merge's read and its commit.
        moonpool_buggify::set_random_source(always);
        moonpool_buggify::buggify_init(0.0);
        moonpool_buggify::set_activation(COPY_FLIP, true);
        let (back, refused) = run(&mut sim, move |_| async move {
            let refused = journal.merge(1 << 20).await;
            (journal, refused)
        })
        .await;
        journal = back;
        moonpool_buggify::buggify_reset();
        moonpool_buggify::clear_random_source();
        let Err(CommitError::CopyChanged { key: position }) = refused else {
            panic!("the changed copy was written: {refused:?}");
        };
        assert!((1..=12).contains(&position), "position {position}");
        // Nothing was written: the same pairs, the same files, and every
        // position reads its own payload from its original entry.
        assert_eq!(journal.pairs().len(), pairs);
        assert_eq!(names(&mut sim).await, data_files);
        for position in 1..=12 {
            let (back, read) = read(&mut sim, journal, position).await;
            journal = back;
            assert_eq!(read.expect("live"), payload(position, 1, 3000));
        }

        // The journal is not poisoned: the same merge now goes through.
        loop {
            let (back, step) = merge(&mut sim, journal, 1 << 20).await;
            journal = back;
            if step.done {
                break;
            }
        }
        drop(journal);
        let (mut journal, _) = reopen(&mut sim).await.expect("reopen");
        for position in 1..=12 {
            let (back, read) = read(&mut sim, journal, position).await;
            journal = back;
            assert_eq!(read.expect("live"), payload(position, 1, 3000));
        }
    });
}

#[test]
fn a_merge_copies_the_live_entries_forward_and_deletes_the_old_pairs() {
    runtime().block_on(async {
        let mut sim = sim(40);
        let mut journal = create(&mut sim).await;
        // Thirty positions over several pairs, then the even ones written
        // again and two cleared: the old pairs hold dead entries and a
        // tombstone that hides a put of the first pair.
        for position in 1..=30 {
            journal = put(&mut sim, journal, &[(position, 1, 3000)]).await;
        }
        for position in (2..=30).step_by(2) {
            journal = put(&mut sim, journal, &[(position, 2, 500)]).await;
        }
        let mut batch = Batch::new();
        batch.clear(3..4, 1).clear(5..6, 1);
        journal = commit(&mut sim, journal, batch).await.expect("clear");
        let pairs = journal.pairs().len();
        assert!(pairs >= 3, "{:?}", journal.pairs());
        let expected: Vec<(u64, Vec<u8>)> = (1..=30)
            .filter(|p| *p != 3 && *p != 5)
            .map(|p| {
                (
                    p,
                    payload(
                        p,
                        if p % 2 == 0 { 2 } else { 1 },
                        if p % 2 == 0 { 500 } else { 3000 },
                    ),
                )
            })
            .collect();

        // A small budget: each call copies a little and makes progress.
        let (back, first) = merge(&mut sim, journal, 0).await;
        journal = back;
        assert_eq!(first.copied, 1, "{first:?}");
        let mut calls = 1;
        loop {
            let (back, step) = merge(&mut sim, journal, 8_000).await;
            journal = back;
            calls += 1;
            assert!(step.damaged.is_empty(), "{step:?}");
            if step.done {
                break;
            }
            assert!(calls < 100, "the merge never finished: {step:?}");
        }
        assert_eq!(journal.pairs().len(), 1, "only the active pair is left");
        assert!(
            !names(&mut sim)
                .await
                .contains(&"00000000000000000001.data".to_string())
        );
        // Nothing more to do.
        let (back, idle) = merge(&mut sim, journal, 1 << 20).await;
        journal = back;
        assert_eq!(
            idle,
            Merge {
                done: true,
                ..Merge::default()
            }
        );
        for (position, bytes) in &expected {
            let (back, read) = read(&mut sim, journal, *position).await;
            journal = back;
            assert_eq!(read.expect("live"), *bytes, "position {position}");
        }
        drop(journal);
        // Reopened: the same positions and payloads, nothing came back.
        let (mut journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.corrupt, Vec::new());
        let positions: Vec<u64> = journal.positions().map(|(p, _)| p).collect();
        assert_eq!(
            positions,
            expected.iter().map(|(p, _)| *p).collect::<Vec<_>>()
        );
        for (position, bytes) in &expected {
            let (back, read) = read(&mut sim, journal, *position).await;
            journal = back;
            assert_eq!(read.expect("live"), *bytes, "position {position}");
            assert_eq!(journal.state(*position), State::Live);
            let version = if position % 2 == 0 { 2 } else { 1 };
            journal = assert_written(&mut sim, journal, *position, version).await;
        }
    });
}

#[test]
fn a_merge_stops_at_a_damaged_entry_and_goes_on_once_it_is_written_again() {
    runtime().block_on(async {
        let mut sim = sim(41);
        let mut journal = five(&mut sim).await;
        let (_, (entry, at)) = spots(&mut sim, &mut journal, 2).await;
        drop(journal);
        flip(&mut sim, entry, at).await;
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        let (journal, found) = merge(&mut sim, journal, 1 << 20).await;
        assert_eq!(found.damaged, vec![(2, id_of(2))], "{found:?}");
        assert_eq!(found.pairs_removed, 0, "the damaged entry keeps its pair");
        assert_eq!(
            journal.state(2),
            State::Corrupt {
                id: id_of(2),
                stamp: stamp(2, 1)
            }
        );
        assert!(journal.pairs().contains(&1));
        // The caller fetches it from a peer and writes it again.
        let journal = put(&mut sim, journal, &[(2, 1, 100)]).await;
        let (journal, found) = merge(&mut sim, journal, 1 << 20).await;
        assert!(found.damaged.is_empty(), "{found:?}");
        assert!(found.pairs_removed >= 1, "{found:?}");
        assert!(!journal.pairs().contains(&1));
        let (_, bytes) = read(&mut sim, journal, 2).await;
        assert_eq!(bytes.expect("intact"), payload(2, 1, 100));
    });
}

/// Which damage a pair with no put survives. The simulator prices damage by
/// these answers (`record::unit`): one damaged file is read around, and two
/// refuse the open once the pair holds a batch. A pair with no batch is
/// deleted.
#[test]
fn damage_in_both_files_of_a_pair_with_no_put_refuses_to_open() {
    runtime().block_on(async {
        let data = format!("{DIR}/{:020}.data", 2);
        let hint = format!("{DIR}/{:020}.hint", 2);
        // The batch of a clear with its hints not written, and the headers.
        for (cleared, spots) in [(true, [4126, 4104]), (true, [8, 8]), (false, [8, 8])] {
            for (data_hit, hint_hit) in [(true, false), (false, true), (true, true)] {
                let mut sim = sim(62);
                let journal = create(&mut sim).await;
                drop(put(&mut sim, journal, &[(1, 1, 100)]).await);
                let (journal, _) = reopen(&mut sim).await.expect("reopen");
                if cleared {
                    let mut batch = Batch::new();
                    batch.clear(5..6, 1);
                    drop(commit(&mut sim, journal, batch).await.expect("clear"));
                    zero(&mut sim, hint.clone(), 4096, 4096).await;
                } else {
                    drop(journal);
                }
                if data_hit {
                    flip(&mut sim, data.clone(), spots[0]).await;
                }
                if hint_hit {
                    flip(&mut sim, hint.clone(), spots[1]).await;
                }
                let opened = reopen(&mut sim).await.map(|_| ());
                let case = format!("cleared {cleared}, data {data_hit}, hint {hint_hit}");
                let refused = cleared && data_hit && hint_hit;
                assert_eq!(opened.is_err(), refused, "{case}, {spots:?}: {opened:?}");
            }
        }
    });
}

type Units = std::rc::Rc<std::cell::RefCell<Vec<Vec<moonpool_buggify::record::Location>>>>;

/// Keeps each unit of writes that the code declared.
struct UnitsSaid(Units);

impl moonpool_buggify::record::Sink for UnitsSaid {
    fn declare(&self, _: moonpool_buggify::record::Record) {}

    fn unit(&self, locations: &[moonpool_buggify::record::Location]) {
        self.0.borrow_mut().push(locations.to_vec());
    }
}

/// Each batch is one unit, tombstones included, and the unit names each byte
/// that the batch writes in the two files of the pair, and only new ones:
/// the simulator prices a torn batch by these ranges.
#[test]
fn a_commit_declares_its_batch_as_one_unit_on_the_bytes_it_writes() {
    runtime().block_on(async {
        let mut sim = sim(61);
        let mut journal = create(&mut sim).await;
        // The first batch makes the pair.
        journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
        let units = Units::default();
        let mut puts = Batch::new();
        puts.put(2, stamp(2, 1), id(2, 1), payload(2, 1, 900));
        let mut clears = Batch::new();
        clears.clear(1..2, 1);
        let mut both = Batch::new();
        both.put(3, stamp(3, 1), id(3, 1), payload(3, 1, 100));
        both.clear(2..3, 2);
        let mut ends = std::collections::BTreeMap::new();
        for (at, batch) in [puts, clears, both].into_iter().enumerate() {
            let disk = |sim: &SimWorld, path: &str| {
                sim.process_file_durable_bytes(ip(), path)
                    .expect("a file of the pair")
            };
            let pair = journal.pairs().last().copied().expect("a pair");
            let paths = ["data", "hint"].map(|kind| format!("{DIR}/{pair:020}.{kind}"));
            let before = paths.clone().map(|path| disk(&sim, &path));
            moonpool_buggify::record::set_sink(Box::new(UnitsSaid(units.clone())));
            journal = commit(&mut sim, journal, batch).await.expect("commit");
            moonpool_buggify::record::clear_sink();
            let said = units.take();
            assert_eq!(said.len(), 1, "batch {at} is one unit");
            for (path, before) in paths.iter().zip(&before) {
                let part = said[0]
                    .iter()
                    .find(|part| *part.path == **path)
                    .expect("a part in each file of the pair");
                let after = disk(&sim, path);
                let written: Vec<u64> = (0u64..)
                    .zip(&after)
                    .filter(|(at, byte)| {
                        let at = usize::try_from(*at).expect("a small file");
                        before.get(at).copied().unwrap_or(0) != **byte
                    })
                    .map(|(at, _)| at)
                    .collect();
                assert!(!written.is_empty(), "batch {at} writes in {path}");
                let outside = written.iter().find(|at| !part.bytes.contains(at));
                assert_eq!(outside, None, "batch {at}, {path}, {part:?}");
                if let Some(end) = ends.insert(path.clone(), part.bytes.end) {
                    assert_eq!(part.bytes.start, end, "batch {at} follows, {path}");
                }
            }
        }
    });
}

/// An open that writes the hints of the last batch back says the batch again,
/// with the entries as bytes that it keeps: it read them whole, also when a
/// crash tore their padding. The simulator then takes a tear of these hints
/// for the one fault that the next open repairs.
#[test]
fn an_open_declares_the_entries_it_keeps_beside_the_hints_it_writes_back() {
    runtime().block_on(async {
        let mut sim = sim(64);
        let journal = create(&mut sim).await;
        let journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
        let units = Units::default();
        moonpool_buggify::record::set_sink(Box::new(UnitsSaid(units.clone())));
        let journal = put(&mut sim, journal, &[(2, 1, 100), (3, 1, 5000)]).await;
        moonpool_buggify::record::clear_sink();
        let batch = units.take().pop().expect("a batch");
        drop(journal);
        moonpool_buggify::record::set_sink(Box::new(UnitsSaid(units.clone())));
        let opened = reopen(&mut sim).await.map(|_| ());
        moonpool_buggify::record::clear_sink();
        opened.expect("reopen");
        let again = units.take();
        let [again] = &again[..] else {
            panic!("the last batch is said once: {again:?}");
        };
        for part in &batch {
            let kept = std::path::Path::new(&part.path)
                .extension()
                .is_some_and(|kind| kind == "data");
            let part = moonpool_buggify::record::Location {
                kept,
                ..part.clone()
            };
            assert!(again.contains(&part), "{part:?} in {again:?}");
        }
    });
}

type Said = (String, std::ops::Range<u64>);

/// Keeps each growth that the code declared: the zeros, and the bytes that
/// must be sound beside garbage in them.
struct GrowthsSaid(std::rc::Rc<std::cell::RefCell<Vec<[Said; 2]>>>);

impl moonpool_buggify::record::Sink for GrowthsSaid {
    fn declare(&self, _: moonpool_buggify::record::Record) {}

    fn grow(
        &self,
        zeros: &moonpool_buggify::record::Location,
        beside: &moonpool_buggify::record::Location,
    ) {
        let said = [zeros, beside].map(|at| (at.path.clone(), at.bytes.clone()));
        self.0.borrow_mut().push(said);
    }
}

/// A commit that grows a file with zeros says where garbage in them can stop
/// an open: anywhere in the hint file, beside the next entry header, and in
/// that header, beside the free slots of the hint file. The first batch of a
/// pair does it too. Zeros past the next header stop nothing.
#[test]
fn a_commit_declares_the_zeros_it_grows_each_file_with() {
    runtime().block_on(async {
        let mut sim = sim(63);
        // With a step this large, a batch of two blocks grows its file too.
        let config = JournalConfig {
            grow_step: 64 << 10,
            max_file_size: 256 << 10,
            ..config()
        };
        let created = run(&mut sim, move |provider| async move {
            Journal::<_>::create(provider, DIR, JOURNAL, config, b"born").await
        });
        let mut journal = created.await.expect("create");
        let said = std::rc::Rc::<std::cell::RefCell<Vec<[Said; 2]>>>::default();
        let mut held = [4096, 4096];
        let mut seen = [0; 3];
        for position in 1..=24 {
            // Some entries are larger than the zeros that are left.
            let len = if position % 3 == 0 { 5000 } else { 100 };
            moonpool_buggify::record::set_sink(Box::new(GrowthsSaid(said.clone())));
            journal = put(&mut sim, journal, &[(position, 1, len)]).await;
            moonpool_buggify::record::clear_sink();
            assert_eq!(journal.pairs(), [1], "one pair holds them all");
            let ((hint, hint_at), _) = spots(&mut sim, &mut journal, position).await;
            let (data, header) = header_spot(&mut sim, &mut journal, position).await;
            let [next_hint, next] = [hint_at, header].map(|at| at / 4096 * 4096);
            let now = [&data, &hint].map(|path| {
                let bytes = sim.process_file_durable_bytes(ip(), path);
                bytes.expect("a file of the pair").len() as u64
            });
            let entry = (data.clone(), next..next + 72);
            let mut expected = Vec::new();
            // A write that ends where its file ends appended, with no zeros.
            let zeros_in_data = now[0] > held[0] && now[0] > next + 4096 * (1 + len as u64 / 4096);
            if zeros_in_data && next == held[0] {
                expected.push([entry.clone(), (hint.clone(), next_hint..held[1])]);
                seen[0] += 1;
            } else if zeros_in_data {
                seen[1] += 1;
            }
            if now[1] > held[1] {
                expected.push([(hint, held[1]..now[1]), entry]);
                seen[2] += 1;
            }
            assert_eq!(said.take(), expected, "batch {position}: {held:?}, {now:?}");
            if position == 1 {
                assert!(seen[2] > 0, "the first batch of a pair");
            }
            held = now;
        }
        assert!(seen.iter().all(|times| *times > 0), "{seen:?}");
    });
}

/// Keeps whether the code gave its store up.
struct GivenUp(std::rc::Rc<std::cell::Cell<bool>>);

impl moonpool_buggify::record::Sink for GivenUp {
    fn declare(&self, _: moonpool_buggify::record::Record) {}

    fn give_up(&self, directory: &str) {
        assert_eq!(directory, DIR);
        self.0.set(true);
    }
}

/// Cut a [`destroy`] of the journal after `budget` steps, in a crash that
/// may undo each delete that was not synced.
async fn cut_destroy(sim: &mut SimWorld, budget: u64) {
    let before = names(sim).await;
    let given_up = std::rc::Rc::new(std::cell::Cell::new(false));
    moonpool_buggify::record::set_sink(Box::new(GivenUp(given_up.clone())));
    let provider = sim.storage_provider(ip());
    let handle = tokio::spawn(async move {
        destroy(&provider, DIR).await.expect("destroy");
    });
    cut_after(sim, handle, budget).await;
    moonpool_buggify::record::clear_sink();
    assert!(
        given_up.get() || names(sim).await == before,
        "a file went before the store was given up"
    );
    sim.simulate_crash_for_process(ip(), true);
}

/// Two crashes cut the deletion of a journal, at each step and again, and can
/// bring back what no sync covers. What is left opens as the whole journal
/// or not at all, never as a journal with fewer batches, and the code gave
/// the store up before its first file went. Calling again finishes the
/// deletion.
#[test]
fn a_crash_in_a_destroy_never_leaves_a_shorter_journal() {
    runtime().block_on(async {
        let (mut whole, mut cut, mut gone) = (0, 0, 0);
        for first in 0..24 {
            for second in (0..24).step_by(3) {
                let mut sim = sim(first * 24 + second);
                sim.set_storage_config(StorageConfiguration {
                    unsynced_dir_entry_loss_probability: 0.5,
                    ..StorageConfiguration::fast_local()
                });
                let journal = five(&mut sim).await;
                drop(journal);
                let (journal, _) = reopen(&mut sim).await.expect("reopen");
                drop(journal);

                cut_destroy(&mut sim, first).await;
                cut_destroy(&mut sim, second).await;
                match reopen_raw(&mut sim).await {
                    Ok(Some((mut journal, _))) => {
                        whole += 1;
                        for position in 1..=5 {
                            let (back, bytes) = read(&mut sim, journal, position).await;
                            journal = back;
                            assert_eq!(
                                bytes.expect("live"),
                                payload(position, 1, 100),
                                "cut at {first}, then {second}"
                            );
                        }
                    }
                    Ok(None) => gone += 1,
                    Err(OpenError::MetaLost) => cut += 1,
                    Err(error) => panic!("cut at {first}, then {second}: {error}"),
                }
                run(&mut sim, |provider| async move {
                    destroy(&provider, DIR).await.expect("destroy again");
                })
                .await;
                assert!(names(&mut sim).await.is_empty(), "{first}, {second}");
                assert!(matches!(reopen_raw(&mut sim).await, Ok(None)));
            }
        }
        assert!(
            whole > 0 && cut > 0 && gone > 0,
            "the cuts miss a stage: {whole} whole, {cut} cut, {gone} gone"
        );
    });
}

#[test]
fn a_crash_after_the_merge_batch_and_before_the_metainfo_keeps_every_entry() {
    runtime().block_on(async {
        let mut sim = sim(42);
        let journal = five(&mut sim).await;
        drop(journal);
        // Cut the merge at every step it takes; each reopen holds the five
        // entries, whichever copy is live.
        for budget in 0..40 {
            let mut journal = journal_at(&mut sim).await;
            let handle = tokio::spawn(async move {
                let _ = journal.merge(1 << 20).await;
            });
            cut_after(&mut sim, handle, budget).await;
            sim.simulate_crash_for_process(ip(), true);
            let (mut journal, _) = reopen(&mut sim).await.expect("reopen");
            for position in 1..=5 {
                let (back, bytes) = read(&mut sim, journal, position).await;
                journal = back;
                assert_eq!(
                    bytes.expect("live"),
                    payload(position, 1, 100),
                    "budget {budget}"
                );
            }
        }
    });
}

async fn journal_at(sim: &mut SimWorld) -> J {
    reopen(sim).await.expect("reopen").0
}

#[test]
fn a_scrub_rewrites_a_rotted_hint_record_from_its_entry() {
    runtime().block_on(async {
        let mut sim = sim(43);
        let mut journal = five(&mut sim).await;
        let ((hint, at), _) = spots(&mut sim, &mut journal, 3).await;
        flip(&mut sim, hint, at).await;
        let (journal, found) = scrub_pass(&mut sim, journal, 0).await;
        assert_eq!(found.hints_repaired, 1, "{found:?}");
        assert_eq!(found.damaged, Vec::new());
        assert_eq!(found.batches, 5);
        // The next pass finds nothing.
        let (journal, again) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert_eq!(again.hints_repaired, 0, "{again:?}");
        drop(journal);
        let (_, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.rebuilt, 0, "the scrub repaired it before the open");
    });
}

#[test]
fn a_scrub_reports_a_damaged_entry_and_leaves_a_hint_block_whose_other_entry_is_damaged() {
    runtime().block_on(async {
        let mut sim = sim(44);
        let journal = create(&mut sim).await;
        let journal = put(&mut sim, journal, &[(1, 1, 100), (2, 1, 100), (3, 1, 100)]).await;
        let mut journal = put(&mut sim, journal, &[(4, 1, 100)]).await;
        // Entry 2's payload rots, and the hint of entry 1 in the same block.
        let (_, (entry, entry_at)) = spots(&mut sim, &mut journal, 2).await;
        let ((hint, hint_at), _) = spots(&mut sim, &mut journal, 1).await;
        flip(&mut sim, entry, entry_at).await;
        flip(&mut sim, hint, hint_at).await;
        let (journal, found) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert_eq!(found.damaged, vec![(2, id_of(2))], "{found:?}");
        assert_eq!(found.hints_unrepaired, 1, "{found:?}");
        assert_eq!(found.hints_repaired, 0, "{found:?}");
        assert_eq!(
            journal.state(2),
            State::Corrupt {
                id: id_of(2),
                stamp: stamp(2, 1)
            }
        );
        // Written again, the block holds a dead entry: still not rewritten,
        // and never reported again.
        let journal = put(&mut sim, journal, &[(2, 2, 10)]).await;
        let (_, found) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert!(found.damaged.is_empty(), "{found:?}");
    });
}

#[test]
fn a_scrub_refuses_a_hint_and_its_entry_both_damaged() {
    runtime().block_on(async {
        let mut sim = sim(45);
        let mut journal = five(&mut sim).await;
        let ((hint, hint_at), _) = spots(&mut sim, &mut journal, 3).await;
        let (entry, entry_at) = header_spot(&mut sim, &mut journal, 3).await;
        flip(&mut sim, hint, hint_at).await;
        flip(&mut sim, entry, entry_at).await;
        let (_, found) = scrub(&mut sim, journal, 1 << 20).await;
        assert!(
            matches!(found, Err(ScrubError::DoubleFault { batch: 3, index: 0 })),
            "{found:?}"
        );
    });
}

#[test]
fn a_scrub_rewrites_metainfo_and_header_copies_even_both_metainfo_copies() {
    runtime().block_on(async {
        let mut sim = sim(46);
        let journal = five(&mut sim).await;
        flip(&mut sim, format!("{DIR}/meta"), 100).await;
        flip(&mut sim, format!("{DIR}/meta"), 16 * 4096 + 100).await;
        flip(&mut sim, format!("{DIR}/00000000000000000001.hint"), 40).await;
        let (journal, found) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert_eq!(found.meta_repaired, 2, "{found:?}");
        assert_eq!(found.headers_repaired, 1, "{found:?}");
        drop(journal);
        let (journal, recovery) = reopen(&mut sim).await.expect("both copies came back");
        assert!(!recovery.meta_repaired);
        assert_eq!(recovery.headers_damaged, 0);
        assert_eq!(journal.meta(), b"born");
    });
}

/// An open ends the last pair and starts one with no batch. Its header copies
/// are checked too, also by a scrub whose budget ends at the last batch.
#[test]
fn a_scrub_checks_the_header_copies_of_a_pair_with_no_batch() {
    runtime().block_on(async {
        for budget in [0, 1 << 20] {
            let mut sim = sim(46);
            drop(five(&mut sim).await);
            let (journal, _) = reopen(&mut sim).await.expect("reopen");
            let newest = *journal.pairs().last().expect("a pair");
            flip(&mut sim, format!("{DIR}/{newest:020}.hint"), 40).await;
            let (journal, found) = scrub_pass(&mut sim, journal, budget).await;
            assert_eq!(found.headers_repaired, 1, "budget {budget}: {found:?}");
            drop(journal);
        }
    });
}

#[test]
fn a_scrub_rewrites_a_damaged_reserve() {
    runtime().block_on(async {
        let mut sim = sim(48);
        let journal = five(&mut sim).await;
        let (journal, found) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert!(!found.reserve_repaired, "{found:?}");
        flip(&mut sim, format!("{DIR}/reserve"), 28 * 512 + 9).await;
        let (journal, found) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert!(found.reserve_repaired, "{found:?}");
        let (_, found) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert!(!found.reserve_repaired, "{found:?}");
    });
}

/// The zeros that the active files grow ahead hold nothing, and an idle journal
/// writes nothing there. Damage in them goes with a scrub, wrong bytes and
/// a sector that does not read alike.
#[test]
fn a_scrub_cuts_damage_past_the_last_batch() {
    runtime().block_on(async {
        for (in_hint, unreadable, budget) in [
            (true, false, 0),
            (true, true, 1 << 20),
            (false, false, 1 << 20),
            (false, true, 0),
        ] {
            let case = format!("hint {in_hint}, unreadable {unreadable}, budget {budget}");
            let mut sim = sim(50);
            let journal = five(&mut sim).await;
            let kind = if in_hint { "hint" } else { "data" };
            let path = format!("{DIR}/{:020}.{kind}", journal.pairs()[0]);
            let at = file_size(&mut sim, path.clone()).await - 100;
            if unreadable {
                let sector = at / 512;
                sim.fail_process_file_with_eio(ip(), &path, sector..sector + 1, EioTarget::Read)
                    .expect("a file");
            } else {
                flip(&mut sim, path.clone(), at).await;
            }
            let (journal, found) = scrub_pass(&mut sim, journal, budget).await;
            assert!(found.grown_repaired, "{case}: {found:?}");
            assert_eq!((found.batches, found.stale), (5, 0), "{case}: {found:?}");
            if unreadable {
                sim.clear_process_file_eio(ip(), &path, EioTarget::Read)
                    .expect("a file");
            }
            let size = file_size(&mut sim, path).await;
            assert!(size < at, "{case}: the damage stays");
            let (journal, again) = scrub_pass(&mut sim, journal, budget).await;
            assert!(!again.grown_repaired, "{case}: {again:?}");
            let journal = put(&mut sim, journal, &[(6, 1, 100)]).await;
            drop(journal);
            let (mut journal, _) = reopen(&mut sim).await.expect("reopen");
            for position in 1..=6 {
                let (back, bytes) = read(&mut sim, journal, position).await;
                journal = back;
                assert_eq!(bytes.expect("live"), payload(position, 1, 100), "{case}");
            }
        }
    });
}

/// The bytes the simulated disk was asked to write so far.
fn written(sim: &SimWorld) -> u64 {
    sim.disk_counters(ip()).write_bytes
}

#[test]
fn a_scrub_of_a_whole_journal_writes_nothing() {
    runtime().block_on(async {
        let mut sim = sim(49);
        let journal = five(&mut sim).await;
        let (journal, _) = scrub_pass(&mut sim, journal, 1 << 20).await;
        let before = written(&sim);
        let (journal, found) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert!(found.pass_done, "{found:?}");
        assert_eq!(written(&sim), before, "{found:?}");
        // The blocks between the two metainfo copies hold no data, but
        // damage there is written over, once.
        flip(&mut sim, format!("{DIR}/meta"), 5 * 4096 + 7).await;
        let before = written(&sim);
        let (journal, _) = scrub_pass(&mut sim, journal, 1 << 20).await;
        let after = written(&sim);
        assert!(after > before, "the damage stays");
        scrub_pass(&mut sim, journal, 1 << 20).await;
        assert_eq!(written(&sim), after);
    });
}

#[test]
fn a_merge_that_rolls_onto_a_new_pair_and_deletes_nothing_counts_no_pair() {
    runtime().block_on(async {
        let mut sim = sim(47);
        let mut journal = create(&mut sim).await;
        // The active pair passes max_file_size: the merge's commit rolls.
        for position in 1..=32 {
            journal = put(&mut sim, journal, &[(position, 1, 3000)]).await;
        }
        let pairs = journal.pairs();
        let (journal, found) = merge(&mut sim, journal, 0).await;
        assert_eq!(found.copied, 1, "{found:?}");
        assert_eq!(found.pairs_removed, 0, "{found:?}");
        assert!(journal.pairs().len() > pairs.len(), "{:?}", journal.pairs());
    });
}

/// Four batches of 64 small puts, positions 1 to 256, sealed in pair 1 by a
/// reopen: eight blocks of hint records.
async fn four_hint_blocks(sim: &mut SimWorld) -> J {
    let mut journal = create(sim).await;
    for batch in 0..4_u64 {
        let puts: Vec<(u64, u64, usize)> = (1..=64).map(|i| (batch * 64 + i, 1, 10)).collect();
        journal = put(sim, journal, &puts).await;
    }
    drop(journal);
    let (journal, _) = reopen(sim).await.expect("reopen");
    assert_eq!(journal.pairs(), vec![1, 2]);
    journal
}

/// Commit `position` alone, small, and merge while the journal says that a
/// merge is due, as a store does after each commit.
async fn put_and_keep_small(sim: &mut SimWorld, journal: J, at: (u64, u64, usize)) -> J {
    let mut journal = put(sim, journal, &[at]).await;
    for calls in 0.. {
        if !journal.needs_merge() {
            break;
        }
        assert!(calls < 100, "a merge stays due: {:?}", journal.pairs());
        journal = merge(sim, journal, 16 << 10).await.0;
    }
    journal
}

/// Batches of one small record are nearly all padding: a journal merged when
/// it says so stays small, with one position written again and again and with
/// many positions, and every entry reads its value.
#[test]
fn a_journal_merged_when_due_stays_small_under_small_batches() {
    runtime().block_on(async {
        let mut sim = sim(97);
        let mut journal = create(&mut sim).await;
        let from = config().merge_from;
        for version in 1..=300 {
            journal = put_and_keep_small(&mut sim, journal, (1, version, 50)).await;
        }
        for position in 10..310 {
            journal = put_and_keep_small(&mut sim, journal, (position, 1, 50)).await;
        }
        // 600 batches of two blocks took 4.8 MB. Of what is left, less than
        // 60 % is dead.
        let most = from.max(journal.live_bytes() * 5 / 2) + (16 << 10);
        assert!(
            journal.written_bytes() <= most,
            "{} bytes for {} live ones",
            journal.written_bytes(),
            journal.live_bytes()
        );
        let written = (journal.written_bytes(), journal.live_bytes());
        let (mut journal, _) = reopen(&mut sim).await.expect("open");
        assert_eq!(
            (journal.written_bytes(), journal.live_bytes()),
            written,
            "an open counts what the life before it counted"
        );
        for (position, version) in (10..310).map(|p| (p, 1)).chain([(1, 300)]) {
            let (back, read) = read(&mut sim, journal, position).await;
            journal = back;
            assert_eq!(read.expect("read"), payload(position, version, 50));
        }
    });
}

/// Live bytes alone never make a merge due, whatever their size, and dead
/// bytes do only from their share on.
#[test]
fn a_merge_is_due_for_dead_bytes_and_not_for_live_ones() {
    runtime().block_on(async {
        let mut sim = sim(98);
        let mut journal = create(&mut sim).await;
        for position in 1..=100 {
            journal = put(&mut sim, journal, &[(position, 1, 30_000)]).await;
            assert!(!journal.needs_merge(), "at {position}");
        }
        assert!(journal.pairs().len() > 8, "many full pairs");
        let mut dead = 0;
        while !journal.needs_merge() {
            dead += 1;
            journal = commit(&mut sim, journal, {
                let mut batch = Batch::new();
                batch.clear(dead..=dead, 0);
                batch
            })
            .await
            .expect("commit");
        }
        // Each clear is a batch of its own, and its padding is dead too.
        assert!((40..=60).contains(&dead), "due at {dead} dead of 100");
        let live = journal.live_bytes();
        for _ in 0..200 {
            if !journal.needs_merge() {
                break;
            }
            journal = merge(&mut sim, journal, 64 << 10).await.0;
        }
        assert!(!journal.needs_merge());
        assert_eq!(journal.live_bytes(), live, "a merge keeps what is live");
    });
}

/// Each open starts a pair: a journal opened many times and hardly written
/// needs a merge for the count of its pairs, and one merge is enough.
#[test]
fn a_merge_is_due_for_many_small_pairs() {
    runtime().block_on(async {
        let mut sim = sim(99);
        let mut journal = create(&mut sim).await;
        let mut opens = 0;
        while !journal.needs_merge() {
            opens += 1;
            assert!(opens < 10, "{:?}", journal.pairs());
            journal = reopen(&mut sim).await.expect("open").0;
            journal = put(&mut sim, journal, &[(opens + 1, 1, 50)]).await;
        }
        let (journal, _) = merge(&mut sim, journal, 64 << 10).await;
        assert!(!journal.needs_merge());
        assert_eq!(journal.pairs().len(), 1);
    });
}

/// Merges with the least budget the journal asks for end the need for them,
/// whatever the size of the entries.
#[test]
fn merges_of_the_least_budget_end_the_need_for_them() {
    runtime().block_on(async {
        for (entries, len) in [(60, 4030), (100, 2100), (1000, 50)] {
            for budget in [MERGE_BATCH, 3 * MERGE_BATCH] {
                let mut sim = sim(100);
                let mut journal = create(&mut sim).await;
                let mut version = 0;
                while !journal.needs_merge() {
                    version += 1;
                    for from in (0..entries).step_by(20) {
                        let puts: Vec<_> = (from..from + 20).map(|p| (p, version, len)).collect();
                        journal = put(&mut sim, journal, &puts).await;
                    }
                }
                let mut calls = 0;
                while journal.needs_merge() {
                    calls += 1;
                    assert!(calls < 50, "{entries} of {len}, budget {budget}");
                    journal = merge(&mut sim, journal, budget).await.0;
                }
            }
        }
    });
}

/// The padding of a few batches is most of a tiny journal: a config that
/// asks for a merge there is refused, because no merge would end the need.
#[test]
fn a_merge_from_below_one_batch_of_copies_is_refused() {
    runtime().block_on(async {
        let mut sim = sim(102);
        for merge_from in [0, MERGE_BATCH - 1] {
            let bad = JournalConfig {
                merge_from,
                ..config()
            };
            let refused = run(&mut sim, move |provider| async move {
                Journal::<_>::create(provider, DIR, JOURNAL, bad, b"")
                    .await
                    .map(|_| ())
            })
            .await;
            assert!(
                matches!(refused, Err(OpenError::InvalidConfig(_))),
                "{merge_from}: {refused:?}"
            );
        }
    });
}

/// A journal with many live bytes that is opened often is not copied to be
/// rid of the small pairs that the opens leave.
#[test]
fn small_pairs_behind_large_live_ones_make_no_merge_due() {
    runtime().block_on(async {
        let mut sim = sim(101);
        let mut journal = create(&mut sim).await;
        for from in [0, 20, 40] {
            let puts: Vec<_> = (from..from + 20).map(|p| (p, 1, 4000)).collect();
            journal = put(&mut sim, journal, &puts).await;
        }
        for position in 100..115 {
            journal = reopen(&mut sim).await.expect("open").0;
            journal = put(&mut sim, journal, &[(position, 1, 50)]).await;
            assert!(!journal.needs_merge(), "{:?}", journal.pairs());
        }
    });
}

#[test]
fn a_merge_goes_on_from_its_cursor() {
    runtime().block_on(async {
        let mut sim = sim(49);
        let mut journal = four_hint_blocks(&mut sim).await;
        // Budget 0: one copy per call, each call reads the hint records
        // of one stretch, the one where the last call stopped: a batch of 64. A call that started at
        // the first record would read the dead first stretch again, and more,
        // from call 65 on.
        for position in 1..=70 {
            let (back, step) = merge(&mut sim, journal, 0).await;
            journal = back;
            assert_eq!(step.copied, 1, "{step:?}");
            assert_eq!(step.hints_read, 64, "{step:?}");
            assert_eq!(journal.state(position), State::Live);
        }
    });
}

#[test]
fn a_merge_stops_reading_hints_once_it_met_every_live_position() {
    runtime().block_on(async {
        let mut sim = sim(53);
        let journal = four_hint_blocks(&mut sim).await;
        // Only position 1 is left live in pair 1: the walk meets it in the
        // first stretch it reads and reads none of the other three.
        let puts: Vec<(u64, u64, usize)> = (2..=256).map(|p| (p, 2, 10)).collect();
        let journal = put(&mut sim, journal, &puts).await;
        let (journal, step) = merge(&mut sim, journal, 1 << 20).await;
        assert_eq!(step.copied, 1, "{step:?}");
        assert_eq!(step.hints_read, 64, "{step:?}");
        assert_eq!(step.pairs_removed, 1, "{step:?}");
        assert!(!journal.pairs().contains(&1));
        let (_, read) = read(&mut sim, journal, 1).await;
        assert_eq!(read.expect("live"), payload(1, 1, 10));
    });
}

#[test]
fn a_merge_copies_a_live_entry_whose_hint_record_rotted() {
    runtime().block_on(async {
        let mut sim = sim(50);
        let mut journal = five(&mut sim).await;
        let ((hint, at), _) = spots(&mut sim, &mut journal, 3).await;
        drop(journal);
        flip(&mut sim, hint, at).await;
        // The open rebuilds position 3 from its entry; the hint file keeps
        // the damaged record.
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.rebuilt, 1);
        let (mut journal, found) = merge(&mut sim, journal, 1 << 20).await;
        assert_eq!(found.copied, 5, "{found:?}");
        assert!(found.damaged.is_empty(), "{found:?}");
        assert!(!journal.pairs().contains(&1), "{:?}", journal.pairs());
        for position in 1..=5 {
            let (back, read) = read(&mut sim, journal, position).await;
            journal = back;
            assert_eq!(read.expect("live"), payload(position, 1, 100));
        }
    });
}

#[test]
fn a_merge_with_a_small_budget_still_copies_a_position_whose_hint_record_rotted() {
    runtime().block_on(async {
        let mut sim = sim(51);
        let mut journal = four_hint_blocks(&mut sim).await;
        // The record of position 70, in the second block, rots: the cursor
        // must not pass it before position 70 is copied from its entry.
        let ((hint, at), _) = spots(&mut sim, &mut journal, 70).await;
        drop(journal);
        flip(&mut sim, hint, at).await;
        let (mut journal, _) = reopen(&mut sim).await.expect("reopen");
        let mut calls = 0;
        loop {
            let (back, step) = merge(&mut sim, journal, 4_000).await;
            journal = back;
            calls += 1;
            assert!(step.damaged.is_empty(), "{step:?}");
            if !journal.pairs().contains(&1) {
                break;
            }
            assert!(calls < 100, "the merge never finished: {step:?}");
        }
        for position in 1..=256 {
            let (back, read) = read(&mut sim, journal, position).await;
            journal = back;
            assert_eq!(read.expect("live"), payload(position, 1, 10), "{position}");
        }
    });
}

/// Both copies of a write are damaged while the journal runs. A merge needs
/// one of them only when a key still points there.
#[test]
fn a_merge_refuses_two_faults_on_a_live_entry_and_passes_them_on_a_dead_one() {
    runtime().block_on(async {
        // Many writes in one batch, and one write alone in its batch.
        for (seed, many, position) in [(54, true, 70), (55, false, 3), (56, true, 1)] {
            let mut sim = sim(seed);
            let mut journal = if many {
                four_hint_blocks(&mut sim).await
            } else {
                let journal = five(&mut sim).await;
                drop(journal);
                reopen(&mut sim).await.expect("reopen").0
            };
            let keys = journal.positions().count() as u64;
            let len = if many { 10 } else { 100 };
            let ((hint, hint_at), _) = spots(&mut sim, &mut journal, position).await;
            let (entry, entry_at) = header_spot(&mut sim, &mut journal, position).await;
            flip(&mut sim, hint, hint_at).await;
            flip(&mut sim, entry, entry_at).await;
            for _ in 0..2 {
                let (back, refused) = run(&mut sim, move |_| async move {
                    let refused = journal.merge(1 << 20).await;
                    (journal, refused)
                })
                .await;
                journal = back;
                assert!(
                    matches!(refused, Err(CommitError::DoubleFault { key }) if key == position),
                    "{position}: {refused:?}"
                );
            }
            // Nothing was written, and the journal goes on. Once the key is
            // written again, nobody wants the damaged write.
            journal = put(&mut sim, journal, &[(position, 2, len)]).await;
            let (back, step) = merge(&mut sim, journal, 1 << 20).await;
            journal = back;
            assert_eq!(u64::from(step.copied), keys - 1, "{position}: {step:?}");
            assert!(!journal.pairs().contains(&1), "{:?}", journal.pairs());
            for at in 1..=keys {
                let version = if at == position { 2 } else { 1 };
                let (back, bytes) = read(&mut sim, journal, at).await;
                journal = back;
                assert_eq!(bytes.expect("live"), payload(at, version, len), "{at}");
            }
        }
    });
}

/// A journal of `batches` writes alone in their batch, reopened with all of
/// them in one stretch.
async fn one_by_one(sim: &mut SimWorld, batches: u64) -> J {
    let mut journal = create(sim).await;
    for position in 1..=batches {
        journal = put(sim, journal, &[(position, 1, 100)]).await;
    }
    drop(journal);
    reopen_in_one_stretch(sim).await
}

async fn reopen_in_one_stretch(sim: &mut SimWorld) -> J {
    let config = JournalConfig {
        stretch: 1 << 20,
        ..config()
    };
    run(sim, move |provider| async move {
        Journal::open(provider, DIR, JOURNAL, config).await
    })
    .await
    .expect("open")
    .expect("a journal is there")
    .0
}

/// Merge the pairs of [`one_by_one`], where only the positions of `again`
/// were written again: every key reads its last value.
async fn merge_keeps_all(sim: &mut SimWorld, journal: J, batches: u64, again: &[u64]) {
    let (mut journal, step) = merge(sim, journal, 1 << 20).await;
    assert_eq!(u64::from(step.copied), batches - again.len() as u64);
    for position in 1..=batches {
        let version = if again.contains(&position) { 2 } else { 1 };
        journal = assert_written(sim, journal, position, version).await;
    }
}

/// A dead write lost both copies, and the live one after it its hint record.
/// The merge still finds the live one, from its entry.
#[test]
fn a_merge_finds_a_live_entry_after_a_dead_one_that_lost_both_copies() {
    runtime().block_on(async {
        for dead in 1..=9 {
            let mut sim = sim(900 + dead);
            let mut journal = one_by_one(&mut sim, 10).await;
            let ((hint, hint_at), _) = spots(&mut sim, &mut journal, dead).await;
            let (entry, entry_at) = header_spot(&mut sim, &mut journal, dead).await;
            let ((next, next_at), _) = spots(&mut sim, &mut journal, dead + 1).await;
            let journal = put(&mut sim, journal, &[(dead, 2, 100)]).await;
            flip(&mut sim, hint, hint_at).await;
            flip(&mut sim, entry, entry_at).await;
            flip(&mut sim, next, next_at).await;
            merge_keeps_all(&mut sim, journal, 10, &[dead]).await;
        }
    });
}

/// After a dead write that lost both copies comes a hint block that belongs to
/// a later batch: a valid record in the wrong place. The merge does not follow
/// it over the live writes between them.
#[test]
fn a_merge_does_not_follow_a_hint_block_written_in_the_wrong_place() {
    runtime().block_on(async {
        for (seed, over) in [(951, 4), (952, 5)] {
            let mut sim = sim(seed);
            let mut journal = one_by_one(&mut sim, 14).await;
            let ((hint, hint_at), _) = spots(&mut sim, &mut journal, 4).await;
            let (entry, entry_at) = header_spot(&mut sim, &mut journal, 4).await;
            let to = layout(&mut sim, &mut journal, over).await.record;
            let from = layout(&mut sim, &mut journal, 9).await.record;
            let journal = put(&mut sim, journal, &[(4, 2, 100), (5, 2, 100)]).await;
            flip(&mut sim, hint, hint_at).await;
            flip(&mut sim, entry, entry_at).await;
            let places = (from.bytes.start, to.bytes.start);
            copy_bytes(&mut sim, &to.path, places, 4096).await;
            merge_keeps_all(&mut sim, journal, 14, &[4, 5]).await;
        }
    });
}

/// Copy `len` bytes of the file at `path` from one offset to another, as a
/// misdirected write does.
async fn copy_bytes(sim: &mut SimWorld, path: &str, (from, to): (u64, u64), len: usize) {
    let path = path.to_string();
    run(sim, move |provider| async move {
        let file = provider.open(&path, OpenOptions::read_write()).await?;
        let mut bytes = vec![0; len];
        file.read_at(from, &mut bytes).await?;
        file.write_at(to, &bytes).await?;
        file.sync_all().await
    })
    .await
    .expect("copy bytes");
}

/// Damage the hint record of the write that is at `at`, its entry header, or
/// both.
async fn damage(sim: &mut SimWorld, at: &Layout, (hint, entry): (bool, bool)) {
    if hint {
        flip(sim, at.record.path.clone(), at.record.bytes.start + 30).await;
    }
    if entry {
        flip(sim, at.entry.path.clone(), at.entry.bytes.start + 30).await;
    }
}

/// The hole after a lost write is at the end of the pair, where no later
/// record shows it.
#[test]
fn a_merge_finds_the_last_entry_after_a_lost_one() {
    runtime().block_on(async {
        let mut sim = sim(955);
        let mut journal = create(&mut sim).await;
        let batch: Vec<_> = (1..=3).map(|at| (at, 1, 100)).collect();
        journal = put(&mut sim, journal, &batch).await;
        drop(journal);
        let mut journal = reopen_in_one_stretch(&mut sim).await;
        let first = layout(&mut sim, &mut journal, 1).await;
        let last = layout(&mut sim, &mut journal, 3).await;
        let journal = put(&mut sim, journal, &[(1, 2, 100)]).await;
        damage(&mut sim, &first, (true, true)).await;
        damage(&mut sim, &last, (true, false)).await;
        merge_keeps_all(&mut sim, journal, 3, &[1]).await;
    });
}

/// The data block of a later batch lies over a dead write, after one that
/// lost both copies. The merge still finds the live writes between them.
#[test]
fn a_merge_does_not_follow_an_entry_written_in_the_wrong_place() {
    runtime().block_on(async {
        let mut sim = sim(953);
        let mut journal = one_by_one(&mut sim, 14).await;
        let two = layout(&mut sim, &mut journal, 2).await;
        let three = layout(&mut sim, &mut journal, 3).await;
        let nine = layout(&mut sim, &mut journal, 9).await;
        let journal = put(&mut sim, journal, &[(2, 2, 100), (3, 2, 100)]).await;
        damage(&mut sim, &two, (true, true)).await;
        damage(&mut sim, &three, (true, false)).await;
        let places = (nine.entry.bytes.start, three.entry.bytes.start);
        copy_bytes(&mut sim, &nine.entry.path, places, 4096).await;
        merge_keeps_all(&mut sim, journal, 14, &[2, 3]).await;
    });
}

/// A dead write of a large batch lost its entry, and the hint block of the
/// next batch lies over its hint block.
#[test]
fn a_merge_keeps_a_batch_whose_hint_block_lies_over_the_one_before() {
    runtime().block_on(async {
        for dead in [33, 36, 40] {
            let mut sim = sim(960 + dead);
            let mut journal = create(&mut sim).await;
            let batch = |range: RangeInclusive<u64>| range.map(|at| (at, 1, 100)).collect();
            let batches: [Vec<_>; 2] = [batch(1..=40), batch(41..=60)];
            for puts in batches {
                journal = put(&mut sim, journal, &puts).await;
            }
            drop(journal);
            let mut journal = reopen_in_one_stretch(&mut sim).await;
            let lost = layout(&mut sim, &mut journal, dead).await;
            // The whole second hint block of the first batch is dead.
            let again: Vec<_> = (33..=40).map(|at| (at, 2, 100)).collect();
            let from = layout(&mut sim, &mut journal, 41).await.record;
            let over = layout(&mut sim, &mut journal, 33).await.record;
            journal = put(&mut sim, journal, &again).await;
            damage(&mut sim, &lost, (false, true)).await;
            let places = (from.bytes.start, over.bytes.start);
            copy_bytes(&mut sim, &from.path, places, 4096).await;
            let again: Vec<u64> = (33..=40).collect();
            merge_keeps_all(&mut sim, journal, 60, &again).await;
        }
    });
}

/// Copies of later entries lie in the payload of a dead write that lost both
/// copies.
#[test]
fn a_merge_passes_entries_copied_into_a_lost_one() {
    runtime().block_on(async {
        let mut sim = sim(954);
        let mut journal = create(&mut sim).await;
        journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
        journal = put(&mut sim, journal, &[(2, 1, 14 << 10)]).await;
        journal = put(&mut sim, journal, &[(3, 1, 100)]).await;
        for first in [4, 44, 84] {
            let puts: Vec<_> = (first..first + 40).map(|at| (at, 1, 100)).collect();
            journal = put(&mut sim, journal, &puts).await;
        }
        drop(journal);
        let mut journal = reopen_in_one_stretch(&mut sim).await;
        let lost = layout(&mut sim, &mut journal, 2).await;
        let from = layout(&mut sim, &mut journal, 84).await.entry;
        let journal = put(&mut sim, journal, &[(2, 2, 100)]).await;
        let places = (from.bytes.start, lost.entry.bytes.start + 4096);
        copy_bytes(&mut sim, &from.path, places, 8192).await;
        damage(&mut sim, &lost, (true, true)).await;
        merge_keeps_all(&mut sim, journal, 123, &[2]).await;
    });
}

/// The search for entry headers reads again too: one read that gives wrong
/// bytes does not make a live write look lost.
#[test]
fn a_wrong_read_after_a_lost_write_is_read_again() {
    runtime().block_on(async {
        let mut refused = 0;
        for seed in 0..100 {
            let mut sim = sim(seed);
            let mut journal = one_by_one(&mut sim, 3).await;
            let two = layout(&mut sim, &mut journal, 2).await;
            let three = layout(&mut sim, &mut journal, 3).await;
            let mut journal = put(&mut sim, journal, &[(2, 2, 100)]).await;
            damage(&mut sim, &two, (true, true)).await;
            damage(&mut sim, &three, (true, false)).await;
            let mut disk = StorageConfiguration::fast_local();
            disk.misdirect_read_probability = 0.1;
            sim.set_storage_config(disk);
            let merge = run(
                &mut sim,
                move |_| async move { journal.merge(1 << 20).await },
            );
            match merge.await {
                Ok(_) => {}
                Err(CommitError::DoubleFault { .. }) => refused += 1,
                Err(error) => panic!("seed {seed}: {error}"),
            }
        }
        assert!(refused <= 5, "{refused} of 100");
    });
}

/// Keys written out of order lie in key order after a merge, but the largest
/// entry, which goes first.
#[test]
fn a_merge_writes_its_copies_in_key_order() {
    runtime().block_on(async {
        let mut sim = sim(57);
        let mut journal = create(&mut sim).await;
        for position in [9, 2, 7, 4, 1, 8, 3, 6, 5] {
            let len = if position == 6 { 200 } else { 100 };
            journal = put(&mut sim, journal, &[(position, 1, len)]).await;
        }
        drop(journal);
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        let (mut journal, step) = merge(&mut sim, journal, 1 << 20).await;
        assert_eq!(step.copied, 9, "{step:?}");
        let mut places = Vec::new();
        for position in 1..=9 {
            let entry = layout(&mut sim, &mut journal, position).await.entry;
            places.push((entry.bytes.start, position));
        }
        places.sort_unstable();
        let order: Vec<u64> = places.into_iter().map(|(_, position)| position).collect();
        assert_eq!(order, [6, 1, 2, 3, 4, 5, 7, 8, 9]);
    });
}

#[test]
fn a_damaged_entry_the_cursor_passed_is_reported_by_every_call_and_pins_nothing() {
    runtime().block_on(async {
        let mut sim = sim(52);
        let mut journal = four_hint_blocks(&mut sim).await;
        let (_, (entry, at)) = spots(&mut sim, &mut journal, 2).await;
        drop(journal);
        flip(&mut sim, entry, at).await;
        let (mut journal, _) = reopen(&mut sim).await.expect("reopen");
        // Budget 0: the first call copies position 1 and stops before 2.
        // Each next call reports position 2 again, copies one entry, and
        // reads one stretch of hints from where the last one stopped, not
        // from position 2's record.
        let (back, first) = merge(&mut sim, journal, 0).await;
        journal = back;
        assert!(first.damaged.is_empty(), "{first:?}");
        for call in 1..100 {
            let (back, step) = merge(&mut sim, journal, 0).await;
            journal = back;
            assert_eq!(step.damaged, vec![(2, id(2, 1))], "call {call}: {step:?}");
            assert_eq!(step.copied, 1, "call {call}: {step:?}");
            assert_eq!(step.hints_read, 64, "call {call}: {step:?}");
        }
        // The caller writes it again: the pair goes once the rest is copied.
        journal = put(&mut sim, journal, &[(2, 2, 10)]).await;
        // The hundred merge commits rolled onto new pairs too: they go as
        // well.
        let (journal, step) = merge(&mut sim, journal, 1 << 20).await;
        assert!(step.damaged.is_empty(), "{step:?}");
        assert!(step.pairs_removed >= 1, "{step:?}");
        assert!(!journal.pairs().contains(&1));
    });
}

#[test]
fn an_open_writes_back_rebuilt_hints_next_to_a_damaged_entry() {
    runtime().block_on(async {
        let mut sim = sim(74);
        let journal = create(&mut sim).await;
        let mut journal = put(&mut sim, journal, &[(1, 1, 100), (2, 1, 100), (3, 1, 100)]).await;
        let ((hint, hint_at), _) = spots(&mut sim, &mut journal, 1).await;
        let (_, (entry, entry_at)) = spots(&mut sim, &mut journal, 2).await;
        drop(journal);
        flip(&mut sim, hint, hint_at).await;
        flip(&mut sim, entry, entry_at).await;
        // The hint of 1 is rebuilt from its entry and written back, though
        // the entry of 2 in the same batch is damaged: a merge walks the
        // hint file to find what is live.
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.rebuilt, 1, "{recovery:?}");
        assert!(recovery.hints_rewritten, "{recovery:?}");
        assert_eq!(recovery.corrupt, vec![(2, id_of(2))]);
        drop(journal);
        // The hint of 2 is kept as it was, valid: the next open rebuilds
        // nothing, and the read of 2 still finds its damage.
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.rebuilt, 0, "{recovery:?}");
        assert_eq!(journal.state(1), State::Live);
        let (_, bytes) = read(&mut sim, journal, 2).await;
        assert!(
            matches!(bytes, Err(ReadError::Damaged { key: 2, .. })),
            "{bytes:?}"
        );
    });
}

/// The open writes the tail's hint region again, the hint record of a
/// damaged entry too: the journal still holds that key, damaged, until the
/// caller writes it again. So the rewrite declares the damaged
/// put's record again, hint record and entry, and the simulator counts the
/// damage that the journal reports. A rewrite that left it out would strip
/// the key from the hint record, and the simulator would hold no copy of
/// the record at all.
#[test]
fn an_open_rewrite_keeps_a_damaged_entry_declared() {
    runtime().block_on(async {
        let mut sim = sim(76);
        let journal = create(&mut sim).await;
        let mut journal = put(&mut sim, journal, &[(1, 1, 100), (2, 1, 100), (3, 1, 100)]).await;
        let ((hint, hint_at), _) = spots(&mut sim, &mut journal, 1).await;
        let (entry, entry_at) = header_spot(&mut sim, &mut journal, 2).await;
        let record = layout(&mut sim, &mut journal, 2).await.record;
        drop(journal);
        sim.corrupt_process_file_bytes(ip(), &hint, hint_at..hint_at + 1)
            .expect("damage the hint of 1");
        sim.corrupt_process_file_bytes(ip(), &entry, entry_at..entry_at + 1)
            .expect("damage the entry of 2");
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert!(recovery.hints_rewritten, "{recovery:?}");
        assert_eq!(recovery.corrupt, vec![(2, id_of(2))]);
        let want = Some((SHARD.to_string(), 2));
        for at in [record.bytes.start, record.bytes.end - 1] {
            assert_eq!(key_at(&sim, &record.path, at), want, "hint of 2 at {at}");
        }
        assert_eq!(key_at(&sim, &entry, entry_at), want, "entry of 2");
        drop(journal);
    });
}

/// A crash can lose the hint of an entry whose payload is damaged. The open
/// reads what the entry was from its header and writes the hint again, so
/// more damage to the same entry costs that entry, not the journal.
#[test]
fn an_open_writes_the_lost_hint_of_a_damaged_entry_again() {
    runtime().block_on(async {
        let mut sim = sim(77);
        let journal = create(&mut sim).await;
        let mut journal = put(&mut sim, journal, &[(1, 1, 100), (2, 1, 100), (3, 1, 100)]).await;
        let ((hint, hint_at), (entry, payload_at)) = spots(&mut sim, &mut journal, 2).await;
        let (_, header_at) = header_spot(&mut sim, &mut journal, 2).await;
        drop(journal);
        flip(&mut sim, hint, hint_at).await;
        flip(&mut sim, entry.clone(), payload_at).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert!(recovery.hints_rewritten, "{recovery:?}");
        assert_eq!(recovery.corrupt, vec![(2, id_of(2))]);
        drop(journal);
        flip(&mut sim, entry, header_at).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("the hint names the entry");
        assert_eq!(recovery.rebuilt, 0, "{recovery:?}");
        let (journal, found) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert_eq!(found.damaged, vec![(2, id_of(2))]);
        drop(journal);
    });
}

/// The same in a sealed batch, where a crash between the fence and the write
/// of the hints can leave them missing, or damage: the open writes them again
/// too, with batches after it or none. (#1015)
#[test]
fn an_open_writes_the_lost_hint_of_a_sealed_batch_again() {
    for later in [false, true] {
        runtime().block_on(async {
            let mut sim = sim(79);
            let journal = create(&mut sim).await;
            let puts = [(1, 1, 100), (2, 1, 100), (3, 1, 100)];
            let mut journal = put(&mut sim, journal, &puts).await;
            let ((hint, hint_at), (entry, payload_at)) = spots(&mut sim, &mut journal, 2).await;
            let (_, header_at) = header_spot(&mut sim, &mut journal, 2).await;
            drop(journal);
            // This open seals the batch.
            let (mut journal, _) = reopen(&mut sim).await.expect("reopen");
            if later {
                journal = put(&mut sim, journal, &[(4, 1, 100)]).await;
            }
            drop(journal);
            flip(&mut sim, hint, hint_at).await;
            flip(&mut sim, entry.clone(), payload_at).await;
            let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
            assert_eq!(recovery.rebuilt, 1, "{recovery:?}");
            assert!(recovery.hints_rewritten, "{recovery:?}");
            assert_eq!(recovery.corrupt, vec![(2, id_of(2))]);
            drop(journal);
            flip(&mut sim, entry, header_at).await;
            let (mut journal, recovery) = reopen(&mut sim).await.expect("the hint names it");
            assert_eq!(recovery.rebuilt, 0, "{recovery:?}");
            for position in [1, 3] {
                journal = assert_written(&mut sim, journal, position, 1).await;
            }
            let (_, bytes) = read(&mut sim, journal, 2).await;
            assert!(
                matches!(bytes, Err(ReadError::Damaged { key: 2, .. })),
                "{bytes:?}"
            );
        });
    }
}

/// A crash can tear the write of a hint block. So an open leaves a block of
/// a sealed batch as it is when it holds the good hint of a damaged entry,
/// which may be the last copy of what the entry was. The other blocks of the
/// batch are written again.
#[test]
fn an_open_leaves_a_sealed_hint_block_with_the_good_hint_of_a_damaged_entry() {
    runtime().block_on(async {
        let mut sim = sim(80);
        let journal = create(&mut sim).await;
        let puts: Vec<(u64, u64, usize)> = (10..80).map(|position| (position, 1, 20)).collect();
        let mut journal = put(&mut sim, journal, &puts).await;
        let ((hint, kept_at), _) = spots(&mut sim, &mut journal, 10).await;
        let (entry, entry_at) = header_spot(&mut sim, &mut journal, 11).await;
        let ((_, other_at), _) = spots(&mut sim, &mut journal, 60).await;
        drop(journal);
        drop(reopen(&mut sim).await.expect("this open seals the batch"));
        // In the first hint block a damaged record beside the good one of a
        // damaged entry, and in the second one a damaged record alone.
        flip(&mut sim, hint.clone(), kept_at).await;
        flip(&mut sim, hint.clone(), other_at).await;
        flip(&mut sim, entry, entry_at).await;
        let left = byte_at(&mut sim, hint.clone(), kept_at).await;
        for (rebuilt, written) in [(2, true), (1, false)] {
            let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
            assert_eq!(recovery.rebuilt, rebuilt, "{recovery:?}");
            assert_eq!(recovery.hints_rewritten, written, "{recovery:?}");
            assert_eq!(recovery.corrupt, vec![(11, id_of(11))]);
            drop(journal);
            let now = byte_at(&mut sim, hint.clone(), kept_at).await;
            assert_eq!(now, left, "the open wrote the block again");
        }
    });
}

/// A scrub follows the same rule as an open: the hint block of a damaged
/// entry whose hint is lost too has nothing left to lose.
#[test]
fn a_scrub_writes_the_lost_hint_of_a_damaged_entry_again() {
    runtime().block_on(async {
        let mut sim = sim(81);
        let mut journal = five(&mut sim).await;
        let ((hint, hint_at), (entry, payload_at)) = spots(&mut sim, &mut journal, 2).await;
        let (_, header_at) = header_spot(&mut sim, &mut journal, 2).await;
        flip(&mut sim, hint, hint_at).await;
        flip(&mut sim, entry.clone(), payload_at).await;
        let (journal, found) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert_eq!(found.damaged, vec![(2, id_of(2))], "{found:?}");
        assert_eq!((found.hints_repaired, found.hints_unrepaired), (1, 0));
        drop(journal);
        flip(&mut sim, entry, header_at).await;
        let (_, recovery) = reopen(&mut sim).await.expect("the hint names the entry");
        assert_eq!(recovery.rebuilt, 0, "{recovery:?}");
    });
}

/// A crash can tear the rest of the last hint block of the tail batch while
/// its hint records survive: no read checks those bytes. The open writes
/// the tail's hint region again, so no byte the crash tore stays.
#[test]
fn an_open_writes_the_tail_hint_region_again_when_nothing_was_rebuilt() {
    runtime().block_on(async {
        let mut sim = sim(75);
        let journal = create(&mut sim).await;
        let mut journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
        let ((hint, at), _) = spots(&mut sim, &mut journal, 1).await;
        drop(journal);
        let padding = at + 200;
        flip(&mut sim, hint.clone(), padding).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.rebuilt, 0, "{recovery:?}");
        assert!(
            !recovery.hints_rewritten,
            "no hint was rebuilt: {recovery:?}"
        );
        drop(journal);
        let byte = run(&mut sim, move |provider| async move {
            let file = provider.open(&hint, OpenOptions::read_write()).await?;
            let mut byte = [0u8; 1];
            file.read_at(padding, &mut byte).await?;
            Ok::<u8, std::io::Error>(byte[0])
        })
        .await
        .expect("read the padding");
        assert_eq!(byte, 0, "the padding is written again");
    });
}

/// The last batch of a journal that rests has no metainfo that names it. A
/// scrub finds each damage of it and leaves none: it writes a hint record
/// or a hint padding again, and a merge removes the damaged padding of an
/// entry.
#[test]
fn a_scrub_leaves_no_damage_in_a_last_batch_that_nothing_witnesses() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Spot {
        Hint,
        HintPadding,
        EntryPadding,
    }
    runtime().block_on(async {
        for spot in [Spot::Hint, Spot::HintPadding, Spot::EntryPadding] {
            let mut sim = sim(48);
            let journal = create(&mut sim).await;
            let mut journal = put(&mut sim, journal, &[(1, 1, 100), (2, 1, 100)]).await;
            let ((hint, at), _) = spots(&mut sim, &mut journal, 1).await;
            let entry = layout(&mut sim, &mut journal, 2).await.entry;
            let (path, at) = match spot {
                Spot::Hint => (hint, at),
                Spot::HintPadding => (hint, at + 1_000),
                Spot::EntryPadding => (entry.path, entry.bytes.end + 1_000),
            };
            flip(&mut sim, path.clone(), at).await;
            let (journal, found) = scrub_pass(&mut sim, journal, 1 << 20).await;
            let expected = (
                u32::from(spot == Spot::Hint),
                u32::from(spot == Spot::HintPadding),
                u32::from(spot == Spot::EntryPadding),
            );
            assert_eq!(
                (found.hints_repaired, found.padding_repaired, found.stale),
                expected,
                "{spot:?}: {found:?}"
            );
            assert_eq!(found.hints_unrepaired, 0, "{spot:?}");
            assert_eq!(journal.holds_stale_damage(), spot == Spot::EntryPadding);
            let (journal, _) = merge(&mut sim, journal, u64::MAX).await;
            assert!(!journal.holds_stale_damage(), "{spot:?}");
            let (journal, again) = scrub_pass(&mut sim, journal, 1 << 20).await;
            assert_eq!(
                (again.hints_repaired, again.padding_repaired, again.stale),
                (0, 0, 0),
                "{spot:?}: {again:?}"
            );
            drop(journal);
            let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
            assert_eq!(recovery.rebuilt, 0, "{spot:?}: {recovery:?}");
            assert_eq!(journal.positions().count(), 2, "{spot:?}");
        }
    });
}

/// The scrub names the last batch in the metainfo before it writes its hints
/// again: two damages later the open refuses, and does not drop the batch as
/// one that a crash tore.
#[test]
fn a_scrub_witnesses_the_last_batch_before_it_writes_its_hints_again() {
    runtime().block_on(async {
        let mut sim = sim(49);
        let journal = create(&mut sim).await;
        let mut journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
        let ((hint, at), _) = spots(&mut sim, &mut journal, 1).await;
        flip(&mut sim, hint.clone(), at).await;
        let (mut journal, found) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert_eq!(found.hints_repaired, 1, "{found:?}");
        let (entry, entry_at) = header_spot(&mut sim, &mut journal, 1).await;
        drop(journal);
        // As a torn rewrite of the block leaves it, and one more fault.
        run(&mut sim, move |provider| async move {
            let file = provider.open(&hint, OpenOptions::read_write()).await?;
            file.write_at(4096, &[0; 4096]).await?;
            file.sync_all().await
        })
        .await
        .expect("empty the hint block");
        flip(&mut sim, entry, entry_at).await;
        let opened = reopen(&mut sim).await.map(|_| ());
        assert!(
            matches!(opened, Err(OpenError::LostBatch { batch: 1 })),
            "{opened:?}"
        );
    });
}

/// One batch of 300 puts of mixed sizes: most a few dozen bytes (many to a
/// block), every seventh 5,000 bytes (across blocks), and position 200
/// larger than one run of reads.
fn mixed_batch() -> Vec<(u64, u64, usize)> {
    (1..=300_u64)
        .map(|position| {
            let len = match position {
                200 => 1_200_000,
                p if p % 7 == 0 => 5_000,
                p => 20 + usize::try_from(p % 40).expect("small"),
            };
            (position, 1, len)
        })
        .collect()
}

/// Damage, in a journal holding [`mixed_batch`], a payload byte of 50, a
/// header byte of 120 and a payload byte of 200: three entries whose
/// neighbours share their blocks and must read intact.
async fn damage_mixed(sim: &mut SimWorld, journal: &mut J) -> Vec<(u64, Id)> {
    let (_, (entry, at)) = spots(sim, journal, 50).await;
    flip(sim, entry, at).await;
    let (entry, at) = header_spot(sim, journal, 120).await;
    flip(sim, entry, at).await;
    let (_, (entry, at)) = spots(sim, journal, 200).await;
    flip(sim, entry, at).await;
    vec![(50, id_of(50)), (120, id_of(120)), (200, id_of(200))]
}

#[test]
fn a_last_batch_read_in_runs_names_each_damaged_entry_and_only_those() {
    runtime().block_on(async {
        let mut sim = sim(60);
        let journal = create(&mut sim).await;
        let mut journal = put(&mut sim, journal, &mixed_batch()).await;
        let damaged = damage_mixed(&mut sim, &mut journal).await;
        drop(journal);
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.corrupt, damaged);
        assert!(!recovery.torn);
        for (position, _, _) in mixed_batch() {
            let corrupt = damaged.iter().any(|(p, _)| *p == position);
            assert_eq!(
                matches!(journal.state(position), State::Corrupt { .. }),
                corrupt,
                "position {position}"
            );
        }
    });
}

#[test]
fn replay_scrub_and_merge_read_in_runs_and_answer_what_each_read_answers() {
    runtime().block_on(async {
        let mut sim = sim(61);
        let journal = create(&mut sim).await;
        let journal = put(&mut sim, journal, &mixed_batch()).await;
        // A later batch: the mixed one is no longer the tail, so the open
        // trusts its hints and only the reads find the damage.
        let mut journal = put(&mut sim, journal, &[(1_000, 1, 10)]).await;
        let damaged = damage_mixed(&mut sim, &mut journal).await;
        drop(journal);
        let (mut journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.corrupt, Vec::new());

        let replay = run(&mut sim, move |_| async move {
            let replay = journal.replay(.., u64::MAX).await;
            (journal, replay)
        })
        .await;
        journal = replay.0;
        let replay = replay.1.expect("replay").entries;
        assert_eq!(replay.len(), 301);
        let mut errors = Vec::new();
        for (position, answer) in replay {
            let (back, read) = read(&mut sim, journal, position).await;
            journal = back;
            match (answer, read) {
                (Ok(entry), Ok(bytes)) => {
                    assert_eq!(entry.payload, bytes, "position {position}");
                    let len = mixed_batch()
                        .iter()
                        .find(|(p, _, _)| *p == position)
                        .map_or(10, |(_, _, len)| *len);
                    assert_eq!(bytes, payload(position, 1, len), "position {position}");
                }
                (Err(ReadError::Damaged { id, .. }), Err(ReadError::Damaged { .. })) => {
                    errors.push((position, id));
                }
                (answer, read) => panic!("position {position}: replay {answer:?}, read {read:?}"),
            }
        }
        assert_eq!(errors, damaged);

        drop(journal);

        // A fresh open trusts the hints again: the merge finds the damage
        // itself, in its runs. The batch at position 1,000 went to the next
        // pair (the mixed batch passed the file size), and the merge stops
        // at the damaged pair: it copies the 297 intact entries of pair 1,
        // and keeps the pair.
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        let (journal, found) = merge(&mut sim, journal, 1 << 30).await;
        assert_eq!(found.damaged, damaged, "{found:?}");
        assert_eq!(found.copied, 297, "{found:?}");
        assert_eq!(found.pairs_removed, 0, "{found:?}");
        assert!(journal.pairs().contains(&1));
        drop(journal);

        // So does the scrub, on another fresh open.
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        let (journal, found) = scrub_pass(&mut sim, journal, 0).await;
        assert_eq!(found.damaged, damaged, "{found:?}");
        assert_eq!(found.hints_repaired, 0);
        assert!(journal.pairs().contains(&1));
    });
}

/// What one open of a journal saw: a refusal on evidence, or the
/// positions it reported damaged.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Refused,
    /// The positions reported damaged, and those that read as absent.
    Read {
        damaged: Vec<u64>,
        lost: Vec<u64>,
    },
}

/// Open the journal and read every position of [`five`].
async fn judge(sim: &mut SimWorld) -> Verdict {
    let mut journal = match reopen(sim).await {
        Ok((journal, _)) => journal,
        Err(error) if error.is_evidence() => return Verdict::Refused,
        Err(error) => panic!("an open either recovers or refuses on evidence: {error}"),
    };
    let (mut damaged, mut lost) = (Vec::new(), Vec::new());
    for position in 1..=5 {
        let (back, bytes) = read(sim, journal, position).await;
        journal = back;
        match bytes {
            Ok(bytes) => assert_eq!(bytes, payload(position, 1, 100)),
            Err(ReadError::Damaged { .. }) => damaged.push(position),
            Err(ReadError::Empty { .. }) => lost.push(position),
            // The hint record failed after the open read it: the next open
            // must refuse this journal.
            Err(ReadError::DoubleFault { .. }) => return Verdict::Refused,
            Err(error) => panic!("position {position}: {error}"),
        }
    }
    Verdict::Read { damaged, lost }
}

/// A read that fails with `EIO` is the medium failing: the journal counts
/// its blocks as damaged and may refuse to open on them. That verdict is
/// evidence only if the medium keeps failing there. A disk that has stopped
/// failing new reads must show the next open the same damage, until the
/// sectors are written again: a refusal that a restart would not see is a
/// node lost for nothing.
#[test]
fn damage_read_through_eio_is_seen_again_by_the_next_open() {
    runtime().block_on(async {
        let mut damaged_runs = 0;
        for seed in 0..40 {
            let mut sim = sim(seed);
            drop(five(&mut sim).await);
            let mut failing = StorageConfiguration::fast_local();
            failing.read_eio_probability = 0.6;
            sim.set_storage_config(failing);
            let first = judge(&mut sim).await;
            sim.set_storage_config(StorageConfiguration::fast_local());
            let second = judge(&mut sim).await;
            if first
                == (Verdict::Read {
                    damaged: Vec::new(),
                    lost: Vec::new(),
                })
            {
                continue;
            }
            damaged_runs += 1;
            match (&first, &second) {
                // The damage is still there; the next open may weigh it
                // harder (the batches the first open dropped as a torn tail
                // now sit before a newer pair).
                (Verdict::Refused | Verdict::Read { .. }, Verdict::Refused) => {}
                (
                    Verdict::Read { damaged, lost },
                    Verdict::Read {
                        damaged: damaged_after,
                        lost: lost_after,
                    },
                ) => {
                    assert!(
                        damaged
                            .iter()
                            .all(|position| damaged_after.contains(position)),
                        "seed {seed}: damage {damaged:?} read through EIO healed by itself: \
                         {damaged_after:?}"
                    );
                    // Every batch was acknowledged: a crash cannot explain
                    // an unreadable sector, so none may read as never written.
                    assert!(
                        lost.is_empty() && lost_after.is_empty(),
                        "seed {seed}: acknowledged positions {lost:?} then {lost_after:?} \
                         read as absent"
                    );
                }
                _ => panic!(
                    "seed {seed}: the open under EIO saw {first:?}, the next open {second:?}"
                ),
            }
        }
        assert!(damaged_runs > 0, "no seed read damage through EIO");
    });
}

/// A record no position names any more stays on disk, and the open still
/// reads it: thirty puts on eight positions and three clears of 0..2
/// overwrite or clear the first put at position 1. Damage to both its hint
/// record and its entry header refuses the open, just as for a live
/// record.
#[test]
fn a_dead_record_damaged_twice_refuses_the_open() {
    runtime().block_on(async {
        let mut sim = sim(13);
        let mut journal = create(&mut sim).await;
        let mut first = None;
        for version in 1..=30 {
            journal = put(&mut sim, journal, &[(version % 8, version, 3000)]).await;
            if version == 1 {
                first = Some(layout(&mut sim, &mut journal, 1).await);
            }
            if version % 10 == 0 {
                let mut batch = Batch::new();
                batch.clear(0..2, 1);
                journal = commit(&mut sim, journal, batch).await.expect("clear");
            }
        }
        assert!(journal.pairs().len() > 1, "the log rolled");
        assert_eq!(journal.positions().count(), 6);
        drop(journal);
        let first = first.expect("the first put is live after its commit");
        flip(
            &mut sim,
            first.record.path.clone(),
            first.record.bytes.start + 8,
        )
        .await;
        flip(
            &mut sim,
            first.entry.path.clone(),
            first.entry.bytes.start + 8,
        )
        .await;
        let opened = reopen(&mut sim).await;
        assert!(
            matches!(opened, Err(OpenError::DoubleFault { .. })),
            "a dead record damaged twice refuses the open: {:?}",
            opened.map(|(_, recovery)| recovery)
        );
    });
}

/// Run `f` against the storage of `owner` in `sim`.
async fn run_on<F, Fut, T>(sim: &mut SimWorld, owner: IpAddr, f: F) -> T
where
    F: FnOnce(SimStorageProvider) -> Fut,
    Fut: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let handle = tokio::spawn(f(sim.storage_provider(owner)));
    while !handle.is_finished() {
        while sim.pending_event_count() > 0 {
            sim.step();
        }
        tokio::task::yield_now().await;
    }
    handle.await.expect("task panicked")
}

/// The record whose key is on byte `at` of `path`, as the simulator keeps it.
fn key_at(sim: &SimWorld, path: &str, at: u64) -> Option<(String, u64)> {
    sim.record_at(ip(), path, at).expect("the file is there")
}

/// Every byte of `position`'s hint record and entry carries its key.
async fn assert_keyed(sim: &mut SimWorld, journal: &mut J, position: u64) {
    let layout = layout(sim, journal, position).await;
    let want = Some((SHARD.to_string(), position));
    for region in [&layout.record, &layout.entry] {
        for at in [region.bytes.start, region.bytes.end - 1] {
            assert_eq!(
                key_at(sim, &region.path, at),
                want,
                "{} at {at}",
                region.path
            );
        }
    }
}

#[test]
fn a_commit_declares_each_put_and_gives_the_padding_to_the_last() {
    runtime().block_on(async {
        let mut sim = sim(70);
        let journal = create(&mut sim).await;
        let mut journal = put(&mut sim, journal, &[(1, 1, 100), (2, 1, 5000), (3, 1, 10)]).await;
        for position in 1..=3 {
            assert_keyed(&mut sim, &mut journal, position).await;
        }
        // The rest of the batch's last block, in both files, is the last
        // put's: every byte the batch wrote has a key.
        let last = layout(&mut sim, &mut journal, 3).await;
        for region in [&last.record, &last.entry] {
            let block_end = region.bytes.end.next_multiple_of(4096);
            assert_eq!(
                key_at(&sim, &region.path, block_end - 1),
                Some((SHARD.to_string(), 3)),
                "{}",
                region.path
            );
        }
        // A merge copies a live entry forward through a commit: declared
        // again where it lands.
        drop(journal);
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        let (mut journal, merged) = merge(&mut sim, journal, 1 << 20).await;
        assert!(merged.copied > 0, "{merged:?}");
        for position in 1..=3 {
            assert_keyed(&mut sim, &mut journal, position).await;
        }
    });
}

#[test]
fn a_journal_with_no_shard_declares_nothing() {
    runtime().block_on(async {
        let mut sim = sim(71);
        let journal = run(&mut sim, move |provider| async move {
            let config = JournalConfig {
                shard: None,
                ..config()
            };
            Journal::<_>::create(provider, DIR, JOURNAL, config, b"born").await
        })
        .await
        .expect("create");
        let mut journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
        let layout = layout(&mut sim, &mut journal, 1).await;
        assert_eq!(
            key_at(&sim, &layout.record.path, layout.record.bytes.start),
            None
        );
        assert_eq!(
            key_at(&sim, &layout.entry.path, layout.entry.bytes.start),
            None
        );
    });
}

#[test]
fn the_open_declares_the_hints_it_writes_back() {
    runtime().block_on(async {
        let mut sim = sim(72);
        // The last batch lost its hint block; the open rebuilds the hints
        // from the entries and writes them back.
        let mut journal = last_batch_without_hints(&mut sim, false, false).await;
        for position in [2, 3] {
            assert_keyed(&mut sim, &mut journal, position).await;
        }
    });
}

#[test]
fn a_scrub_declares_the_hint_block_it_repairs() {
    runtime().block_on(async {
        let mut sim = sim(73);
        let mut journal = five(&mut sim).await;
        let ((hint, at), _) = spots(&mut sim, &mut journal, 3).await;
        flip(&mut sim, hint, at).await;
        let (mut journal, found) = scrub_pass(&mut sim, journal, 0).await;
        assert_eq!(found.hints_repaired, 1, "{found:?}");
        for position in 1..=5 {
            assert_keyed(&mut sim, &mut journal, position).await;
        }
    });
}

/// A crash in an unsynced growth can leave a file that ends inside a block:
/// the file system kept the growth up to a sector. The hint records before
/// that end were written, and the open reads them: a damaged entry under
/// one is corruption it reports, not a double fault it refuses.
#[test]
fn a_hint_file_that_ends_inside_a_block_keeps_the_records_before_its_end() {
    runtime().block_on(async {
        let mut sim = sim(11);
        let mut journal = create(&mut sim).await;
        let puts: Vec<(u64, u64, usize)> = (0..40).map(|position| (position, 1, 100)).collect();
        journal = put(&mut sim, journal, &puts).await;
        // Slot 35 sits in the batch's second slot block, before the cut.
        let hint = layout(&mut sim, &mut journal, 35).await.record;
        let entry = layout(&mut sim, &mut journal, 35).await.entry;
        let cut = hint.bytes.end + 128;
        assert_ne!(cut % 4096, 0);
        drop(journal);
        let path = hint.path.clone();
        run(&mut sim, move |provider| async move {
            let file = provider.open(&path, OpenOptions::read_write()).await?;
            file.set_len(cut).await?;
            file.sync_all().await
        })
        .await
        .expect("cut the hint file inside a block");
        flip(&mut sim, entry.path, entry.bytes.end - 1).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("one fault never refuses");
        assert_eq!(recovery.corrupt, vec![(35, id(35, 1))]);
        let (_, bytes) = read(&mut sim, journal, 34).await;
        assert_eq!(bytes.expect("intact"), payload(34, 1, 100));
    });
}

async fn byte_at(sim: &mut SimWorld, path: String, offset: u64) -> u8 {
    run(sim, move |provider| async move {
        let file = provider.open(&path, OpenOptions::read_write()).await?;
        let mut byte = [0u8; 1];
        file.read_at(offset, &mut byte).await?;
        Ok::<u8, std::io::Error>(byte[0])
    })
    .await
    .expect("read one byte")
}

/// No read checks the padding of a batch, so rot there stays until a scrub.
/// A hint block is written again; a data block holds entries, which have no
/// second copy, so it waits for a merge.
#[test]
fn a_scrub_clears_the_padding_of_a_batch_that_rotted() {
    runtime().block_on(async {
        let mut sim = sim(76);
        let mut journal = five(&mut sim).await;
        let layout = layout(&mut sim, &mut journal, 3).await;
        let data = (layout.entry.path.clone(), layout.entry.bytes.end + 10);
        let hint = (layout.record.path.clone(), layout.record.bytes.start + 200);
        flip(&mut sim, data.0.clone(), data.1).await;
        flip(&mut sim, hint.0.clone(), hint.1).await;
        let (journal, found) = scrub_pass(&mut sim, journal, 0).await;
        assert_eq!(found.padding_repaired, 1, "{found:?}");
        assert_eq!(found.damaged, Vec::new());
        assert_eq!(found.stale, 1, "{found:?}");
        assert_eq!(byte_at(&mut sim, hint.0, hint.1).await, 0);
        assert_ne!(
            byte_at(&mut sim, data.0, data.1).await,
            0,
            "the scrub wrote a block that holds an entry"
        );
        assert!(journal.holds_stale_damage());
        let (journal, _) = merge(&mut sim, journal, u64::MAX).await;
        assert!(!journal.holds_stale_damage());
        let (journal, again) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert_eq!((again.padding_repaired, again.stale), (0, 0), "{again:?}");
        let (_, bytes) = read(&mut sim, journal, 3).await;
        assert_eq!(bytes.expect("read").len(), 100);
    });
}

/// The journal of a machine that belongs to no shard (a manifest) holds
/// damage, which costs the machine its copy of a shard. The program clears it
/// with a scrub and a merge: the damaged file is gone from the disk once the
/// merge returns, so the machine has its copy back with no crash.
#[test]
fn a_machine_has_its_copy_back_once_a_merge_removed_the_damage() {
    runtime().block_on(async {
        let mut sim = sim(76);
        let shards = sim.install_shard_book(&[ip()]);
        moonpool_buggify::shard!(
            "other",
            keep = moonpool_buggify::shard::Keep::AtLeast(0),
            members = [ip()],
            repairs = false
        );
        let mut journal = run(&mut sim, |provider| async move {
            let unnamed = JournalConfig::small();
            Journal::<_>::create(provider, DIR, JOURNAL, unnamed, b"born").await
        })
        .await
        .expect("create");
        for position in 1..=5 {
            journal = put(&mut sim, journal, &[(position, 1, 100)]).await;
        }
        assert!(shards.lost("other").is_empty(), "no fault yet");
        let entry = layout(&mut sim, &mut journal, 3).await.entry;
        let padding = entry.bytes.end + 10;
        sim.corrupt_process_file_bytes(ip(), &entry.path, padding..padding + 1)
            .expect("corrupt");
        assert_eq!(shards.lost("other"), BTreeSet::from([ip()]));
        let (journal, found) = scrub_pass(&mut sim, journal, 0).await;
        assert_eq!(found.stale, 1, "{found:?}");
        let (journal, _) = merge(&mut sim, journal, u64::MAX).await;
        assert!(!journal.holds_stale_damage());
        assert!(
            shards.lost("other").is_empty(),
            "a crash can bring the damage back"
        );
        moonpool_buggify::shard::clear_sink();
    });
}

/// The fault engine counts damage past the last batch as the loss of the copy,
/// and nothing but a scrub ends it while the journal is idle.
#[test]
fn a_machine_has_its_copy_back_once_a_scrub_cut_the_damage() {
    runtime().block_on(async {
        for kind in ["hint", "data"] {
            let mut sim = sim(77);
            let shards = sim.install_shard_book(&[ip()]);
            moonpool_buggify::shard!(
                "s",
                keep = moonpool_buggify::shard::Keep::AtLeast(0),
                members = [ip()]
            );
            let mut journal = run(&mut sim, |provider| async move {
                let named = JournalConfig {
                    shard: Some("s".to_string()),
                    ..JournalConfig::small()
                };
                Journal::<_>::create(provider, DIR, JOURNAL, named, b"born").await
            })
            .await
            .expect("create");
            for position in 1..=5 {
                journal = put(&mut sim, journal, &[(position, 1, 100)]).await;
            }
            assert!(shards.lost("s").is_empty(), "no fault yet");
            let path = format!("{DIR}/{:020}.{kind}", journal.pairs()[0]);
            let at = file_size(&mut sim, path.clone()).await - 100;
            sim.corrupt_process_file_bytes(ip(), &path, at..at + 1)
                .expect("corrupt");
            assert_eq!(shards.lost("s"), BTreeSet::from([ip()]), "{kind}");
            let (journal, _) = scrub_pass(&mut sim, journal, 0).await;
            assert!(shards.lost("s").is_empty(), "{kind}: the copy stays lost");
            drop(journal);
            moonpool_buggify::shard::clear_sink();
        }
    });
}

/// The zeros between two entries of one batch, which align the second, are
/// no part of either checksum. Rot there is damage that only a merge removes.
#[test]
fn a_scrub_finds_rot_between_two_entries_of_a_batch() {
    runtime().block_on(async {
        let mut sim = sim(76);
        let journal = create(&mut sim).await;
        // A payload of 101 bytes leaves some padding before the next entry.
        let journal = put(&mut sim, journal, &[(1, 1, 101), (2, 1, 100)]).await;
        // One more batch witnesses the first one.
        let mut journal = put(&mut sim, journal, &[(3, 1, 100)]).await;
        let entry = layout(&mut sim, &mut journal, 1).await.entry;
        let padding = entry.bytes.end;
        let next = layout(&mut sim, &mut journal, 2).await.entry;
        assert!(padding < next.bytes.start, "some padding: {entry:?}");
        assert_eq!(byte_at(&mut sim, entry.path.clone(), padding).await, 0);
        flip(&mut sim, entry.path.clone(), padding).await;
        let (journal, found) = scrub_pass(&mut sim, journal, 0).await;
        assert_eq!(found.damaged, Vec::new(), "both entries read right");
        assert_eq!(found.stale, 1, "{found:?}");
        assert!(journal.holds_stale_damage());
        let (journal, _) = merge(&mut sim, journal, u64::MAX).await;
        assert!(!journal.holds_stale_damage());
        let (journal, again) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert_eq!(again.stale, 0, "{again:?}");
        let (_, bytes) = read(&mut sim, journal, 1).await;
        assert_eq!(bytes.expect("read"), payload(1, 1, 101));
    });
}

/// A power loss at any point of a scrub loses no durable entry, also when
/// the padding after the entry is damaged. A scrub that wrote the block
/// again, entry included, lost the entry when the crash tore that write.
#[test]
fn a_crash_during_a_scrub_keeps_an_entry_whose_padding_rotted() {
    runtime().block_on(async {
        for seed in 0..40 {
            for budget in 0..60 {
                let mut sim = sim(seed);
                let journal = create(&mut sim).await;
                let journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
                let mut journal = put(&mut sim, journal, &[(2, 1, 39)]).await;
                let entry = layout(&mut sim, &mut journal, 2).await.entry;
                let mut journal = put(&mut sim, journal, &[(3, 1, 100)]).await;
                flip(&mut sim, entry.path, entry.bytes.end + 2000).await;
                let mut harsh = StorageConfiguration::fast_local();
                harsh.clean_crash_probability = 0.0;
                harsh.crash_lost_probability = 0.3;
                sim.set_storage_config(harsh);
                let scrub = tokio::spawn(async move { journal.scrub(1 << 20).await.map(drop) });
                cut_after(&mut sim, scrub, budget).await;
                sim.simulate_crash_for_process(ip(), true);
                sim.set_storage_config(StorageConfiguration::fast_local());
                let (journal, _) = reopen(&mut sim).await.expect("reopen");
                let (_, bytes) = read(&mut sim, journal, 2).await;
                assert_eq!(
                    bytes.expect("intact"),
                    payload(2, 1, 39),
                    "seed {seed}, crash after {budget} steps"
                );
            }
        }
    });
}

/// A power loss at any point of a scrub that cuts damage past the last batch
/// loses no entry, and the open after it refuses nothing.
#[test]
fn a_crash_during_the_cut_of_a_scrub_keeps_every_entry() {
    runtime().block_on(async {
        for seed in 0..20 {
            for budget in 0..60 {
                let mut sim = sim(seed);
                let journal = create(&mut sim).await;
                let mut journal = put(&mut sim, journal, &[(1, 1, 100), (2, 1, 39)]).await;
                let layout = layout(&mut sim, &mut journal, 1).await;
                let path = if seed % 2 == 0 {
                    layout.entry.path
                } else {
                    layout.record.path
                };
                let size = file_size(&mut sim, path.clone()).await;
                flip(&mut sim, path, size - 100).await;
                let mut harsh = StorageConfiguration::fast_local();
                harsh.clean_crash_probability = 0.0;
                harsh.crash_lost_probability = 0.3;
                sim.set_storage_config(harsh);
                let scrub = tokio::spawn(async move { journal.scrub(1 << 20).await.map(drop) });
                cut_after(&mut sim, scrub, budget).await;
                sim.simulate_crash_for_process(ip(), true);
                sim.set_storage_config(StorageConfiguration::fast_local());
                let (mut journal, _) = reopen(&mut sim).await.expect("reopen");
                for (position, len) in [(1, 100), (2, 39)] {
                    let bytes;
                    (journal, bytes) = read(&mut sim, journal, position).await;
                    assert_eq!(
                        bytes.expect("intact"),
                        payload(position, 1, len),
                        "seed {seed}, crash after {budget} steps"
                    );
                }
            }
        }
    });
}

/// Damage on an entry that no key points at any more cannot be repaired
/// from it: the scrub notes the pair, and the next merge copies its live
/// entries out and deletes it, the active pair too.
#[test]
fn a_merge_deletes_a_pair_whose_dead_entry_rotted() {
    runtime().block_on(async {
        let mut sim = sim(77);
        let journal = create(&mut sim).await;
        let mut journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
        let dead = header_spot(&mut sim, &mut journal, 1).await;
        let journal = put(&mut sim, journal, &[(2, 1, 100)]).await;
        let journal = put(&mut sim, journal, &[(1, 2, 100)]).await;
        flip(&mut sim, dead.0, dead.1).await;
        let (journal, found) = scrub_pass(&mut sim, journal, 0).await;
        assert!(found.stale >= 1, "{found:?}");
        assert_eq!(found.damaged, Vec::new());
        assert!(journal.holds_stale_damage());
        let (journal, merged) = merge(&mut sim, journal, u64::MAX).await;
        assert!(merged.pairs_removed >= 1, "{merged:?}");
        assert!(!journal.holds_stale_damage());
        let (journal, again) = scrub_pass(&mut sim, journal, 0).await;
        assert_eq!(again.stale, 0, "{again:?}");
        drop(journal);
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        let (journal, one) = read(&mut sim, journal, 1).await;
        assert_eq!(one.expect("read 1").len(), 100);
        let (_, two) = read(&mut sim, journal, 2).await;
        assert_eq!(two.expect("read 2").len(), 100);
    });
}

/// The open writes back a torn hint padding of the tail batch only when
/// every entry of the batch is intact: a crash of that write could tear
/// the hint of the intact entries too, and next to a damaged entry the
/// next open would then drop the batch or refuse.
#[test]
fn an_open_leaves_the_hint_padding_of_a_tail_batch_with_a_damaged_entry() {
    runtime().block_on(async {
        let mut sim = sim(78);
        let journal = create(&mut sim).await;
        let mut journal = put(&mut sim, journal, &[(1, 1, 100), (2, 1, 100)]).await;
        let ((hint, at), _) = spots(&mut sim, &mut journal, 1).await;
        let entry = header_spot(&mut sim, &mut journal, 2).await;
        drop(journal);
        let padding = at + 300;
        flip(&mut sim, hint.clone(), padding).await;
        flip(&mut sim, entry.0, entry.1).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.corrupt, vec![(2, id_of(2))]);
        assert!(!recovery.hints_rewritten, "{recovery:?}");
        drop(journal);
        assert_ne!(
            byte_at(&mut sim, hint, padding).await,
            0,
            "the open left it"
        );
    });
}

/// A journal that names no shard and is a copy of the shards it claims
/// declares each put's entry alone, and its meta file's two copies as one
/// record, all with no shard: the simulator counts them for each shard
/// claimed in the directory.
#[test]
fn a_journal_of_claimed_copies_declares_its_entries_and_its_meta_with_no_shard() {
    runtime().block_on(async {
        let mut sim = sim(71);
        let claimed = || JournalConfig {
            families: vec!["mm ".to_string()],
            ..JournalConfig::small()
        };
        let journal = run(&mut sim, move |provider| async move {
            Journal::<_>::create(provider, DIR, JOURNAL, claimed(), b"born").await
        })
        .await
        .expect("create");
        let mut journal = put(&mut sim, journal, &[(1, 1, 100), (2, 1, 5000)]).await;
        for position in [1, 2] {
            let layout = layout(&mut sim, &mut journal, position).await;
            for at in [layout.entry.bytes.start, layout.entry.bytes.end - 1] {
                assert_eq!(
                    key_at(&sim, &layout.entry.path, at),
                    Some((String::new(), position)),
                    "the entry of {position} at {at}"
                );
            }
            assert_eq!(
                key_at(&sim, &layout.record.path, layout.record.bytes.start),
                None,
                "the open rebuilds a hint record from its entry: no key"
            );
        }
        let meta = format!("{DIR}/meta");
        for at in [0, 8191, 16 * 4096, 18 * 4096 - 1] {
            assert_eq!(
                key_at(&sim, &meta, at),
                Some((String::new(), u64::MAX - 1)),
                "copy byte {at} of the meta"
            );
        }
        // A commit that writes the meta again keeps both copies keyed.
        let mut batch = Batch::new();
        batch.set_meta("vote=3");
        drop(commit(&mut sim, journal, batch).await.expect("commit"));
        for at in [0, 16 * 4096] {
            assert_eq!(key_at(&sim, &meta, at), Some((String::new(), u64::MAX - 1)));
        }
        assert_eq!(
            key_at(&sim, &meta, 8192),
            None,
            "between the copies: nothing"
        );
    });
}

/// A journal of claimed copies declares the header of each file pair as one
/// record with no shard, its two copies (block 0 of the data file and of the
/// hint file) its locations: damage on one copy is read around, and on both
/// the pair does not open. The record of pair `n` is `u64::MAX - 1 - n`,
/// below the meta file's record. A scrub that rewrites one copy declares
/// the record again, so the copy stays keyed.
#[test]
fn a_journal_of_claimed_copies_declares_each_pair_header_as_one_record() {
    runtime().block_on(async {
        let mut sim = sim(72);
        let claimed = || JournalConfig {
            families: vec!["mm ".to_string()],
            ..JournalConfig::small()
        };
        let mut journal = run(&mut sim, move |provider| async move {
            Journal::<_>::create(provider, DIR, JOURNAL, claimed(), b"born").await
        })
        .await
        .expect("create");
        for position in 1..=32 {
            journal = put(&mut sim, journal, &[(position, 1, 3000)]).await;
        }
        let pairs = journal.pairs();
        assert!(pairs.len() > 1, "the log rolled: {pairs:?}");
        let header = |number: u64| Some((String::new(), u64::MAX - 1 - number));
        for &number in &pairs {
            for path in [
                format!("{DIR}/{number:020}.data"),
                format!("{DIR}/{number:020}.hint"),
            ] {
                for at in [0, 4095] {
                    assert_eq!(key_at(&sim, &path, at), header(number), "{path} at {at}");
                }
            }
        }
        let hint = format!("{DIR}/00000000000000000001.hint");
        sim.corrupt_process_file_bytes(ip(), &hint, 40..41)
            .expect("damage one header copy");
        let (journal, found) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert_eq!(found.headers_repaired, 1, "{found:?}");
        assert_eq!(key_at(&sim, &hint, 40), header(1), "the rewritten copy");
        drop(journal);
    });
}

/// A crash takes a sector in the middle of a header copy. It held zeros, and
/// reads as zeros again, so the header still checks out. The pair stays in
/// use, and the next open writes both copies again: the simulator then knows
/// them as one whole record, and prices damage on both. (Issue #814.)
#[test]
fn an_open_declares_again_the_header_of_a_pair_with_no_batch() {
    runtime().block_on(async {
        let mut sim = sim(95);
        let claimed = || JournalConfig {
            families: vec!["mm ".to_string()],
            ..JournalConfig::small()
        };
        let created = run(&mut sim, move |provider| async move {
            Journal::<_>::create(provider, DIR, JOURNAL, claimed(), b"born").await
        });
        drop(created.await.expect("create"));
        let hint = format!("{DIR}/00000000000000000001.hint");
        let path = hint.clone();
        run(&mut sim, move |provider| async move {
            let file = provider.open(&path, OpenOptions::read_write()).await?;
            file.write_at(512, &[0; 512]).await?;
            file.sync_all().await
        })
        .await
        .expect("take a sector of the block");
        let header = Some((String::new(), u64::MAX - 2));
        assert_ne!(key_at(&sim, &hint, 1000), header, "lost");
        let opened = run(&mut sim, move |provider| async move {
            Journal::<_>::open(provider, DIR, JOURNAL, claimed()).await
        });
        let (journal, recovery) = opened.await.expect("open").expect("a journal");
        assert_eq!(recovery.headers_damaged, 0, "the header reads");
        assert_eq!(journal.pairs(), vec![1]);
        for path in [hint.clone(), hint.replace(".hint", ".data")] {
            for at in [0, 1000, 4095] {
                assert_eq!(key_at(&sim, &path, at), header, "{path} at {at}");
            }
        }
    });
}

/// A flipped bit in the last batch's only hint record and one in its entry:
/// two faults on an acknowledged batch that nothing after it names. The
/// damaged hint proves the batch durable, since hints follow durable
/// entries. The open refuses when the entry header is gone, reports the
/// entry when only its payload is, and never drops the batch in silence.
#[test]
fn a_damaged_hint_witnesses_the_last_batch() {
    runtime().block_on(async {
        for header in [true, false] {
            let mut sim = sim(80);
            let mut journal = five(&mut sim).await;
            let ((hint, hint_at), payload) = spots(&mut sim, &mut journal, 5).await;
            let (entry, entry_at) = if header {
                header_spot(&mut sim, &mut journal, 5).await
            } else {
                payload
            };
            drop(journal);
            flip(&mut sim, hint, hint_at).await;
            flip(&mut sim, entry, entry_at).await;
            match reopen(&mut sim).await {
                Err(OpenError::DoubleFault { batch: 5, index: 0 }) if header => {}
                Ok((_, recovery)) if !header => {
                    assert_eq!(recovery.corrupt, vec![(5, id_of(5))]);
                    assert!(!recovery.torn, "{recovery:?}");
                }
                other => panic!("header {header}: {:?}", other.map(|(_, r)| r)),
            }
        }
    });
}

/// A disk that loses most of what a crash leaves unsynced, as garbage or as
/// the old bytes.
fn harsh_crash(garbage: bool) -> StorageConfiguration {
    let mut config = StorageConfiguration::fast_local();
    config.clean_crash_probability = 0.0;
    config.crash_lost_probability = 0.9;
    config.garbage_fill_probability = f64::from(u8::from(garbage));
    config
}

/// Cut an open after `budget` events with a crash, on the harsh disk. What
/// the lost sectors of a file read is drawn when the file is created: create
/// the journal on [`harsh_crash`] too.
async fn crash_an_open(sim: &mut SimWorld, budget: u64, garbage: bool) {
    sim.set_storage_config(harsh_crash(garbage));
    let open = Journal::<_>::open(sim.storage_provider(ip()), DIR, JOURNAL, config());
    let handle = tokio::spawn(open);
    cut_after(sim, handle, budget).await;
    sim.simulate_crash_for_process(ip(), true);
    sim.set_storage_config(StorageConfiguration::fast_local());
}

/// The open writes the rebuilt hints of the last batch back next to a
/// damaged entry. A crash that tears this write loses no entry: the fence
/// is durable first, so the batch stays witnessed.
#[test]
fn a_crash_in_the_opens_hint_rewrite_drops_no_batch_with_a_damaged_entry() {
    runtime().block_on(async {
        for seed in 0..10 {
            for budget in 0..60 {
                let mut sim = sim(seed);
                sim.set_storage_config(harsh_crash(seed % 2 == 0));
                let journal = create(&mut sim).await;
                let mut journal =
                    put(&mut sim, journal, &[(1, 1, 100), (2, 1, 100), (3, 1, 100)]).await;
                let ((hint, hint_at), _) = spots(&mut sim, &mut journal, 1).await;
                let (_, (entry, entry_at)) = spots(&mut sim, &mut journal, 2).await;
                drop(journal);
                flip(&mut sim, hint, hint_at).await;
                flip(&mut sim, entry, entry_at).await;
                crash_an_open(&mut sim, budget, seed % 2 == 0).await;
                let case = format!("seed {seed}, crash after {budget} events");
                let (journal, recovery) = reopen(&mut sim).await.expect(&case);
                assert!(!recovery.torn, "{case}: {recovery:?}");
                for position in [1, 3] {
                    let state = journal.state(position);
                    assert!(matches!(state, State::Live), "{case}: {state:?}");
                }
                // Reported by this open, or found by the read when the cut
                // open already fenced the batch.
                let (_, bytes) = read(&mut sim, journal, 2).await;
                assert!(
                    matches!(bytes, Err(ReadError::Damaged { key: 2, .. })),
                    "{case}: {bytes:?}"
                );
            }
        }
    });
}

/// The other order holds for an intact batch: a crash of an open that
/// rebuilds its hints never leaves them missing in a sealed pair, where one
/// more fault would refuse the journal.
#[test]
fn a_crash_in_an_open_leaves_no_hint_of_an_intact_batch_missing() {
    runtime().block_on(async {
        for seed in 0..4 {
            for budget in 0..80 {
                let mut sim = sim(seed);
                sim.set_storage_config(harsh_crash(seed % 2 == 0));
                let journal = create(&mut sim).await;
                let journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
                let mut journal = put(&mut sim, journal, &[(2, 1, 100)]).await;
                let record = layout(&mut sim, &mut journal, 2).await.record;
                drop(journal);
                // A crash cut the commit before its hints.
                zero(&mut sim, record.path, record.bytes.start, 4096).await;
                crash_an_open(&mut sim, budget, seed % 2 == 0).await;
                let case = format!("seed {seed}, crash after {budget} events");
                drop(reopen(&mut sim).await.expect(&case));
                let (journal, recovery) = reopen(&mut sim).await.expect(&case);
                assert_eq!(recovery.rebuilt, 0, "{case}: {recovery:?}");
                assert_eq!(journal.state(2), State::Live, "{case}");
            }
        }
    });
}

/// The bytes the disk uses.
fn used(sim: &SimWorld) -> u64 {
    sim.set_disk_capacity(ip(), Some(DiskCapacity::new(u64::MAX)));
    let space = sim.disk_space(ip()).expect("a limited disk");
    space.total_bytes - space.free_bytes
}

/// Limit the disk to what it uses now and `free` bytes more.
fn leave(sim: &SimWorld, free: u64) {
    let used = used(sim);
    sim.set_disk_capacity(ip(), Some(DiskCapacity::new(used + free)));
}

/// A merge closes an active pair that holds stale damage, and the disk
/// refuses the second file of the new pair: another program took the space
/// the reserve gave back. The journal goes on in the old pair. A crash may
/// undo a delete that no directory sync covered, and the header of the half
/// pair must not come back to fence the batches committed since.
#[test]
fn a_refused_pair_does_not_come_back_over_later_batches() {
    runtime().block_on(async {
        for seed in 0..40 {
            let at = format!("seed {seed}");
            let mut sim = sim(seed);
            let mut storage = StorageConfiguration::fast_local();
            storage.unsynced_dir_entry_loss_probability = 1.0;
            sim.set_storage_config(storage);
            let mut journal = five(&mut sim).await;
            let entry = layout(&mut sim, &mut journal, 3).await.entry;
            flip(&mut sim, entry.path, entry.bytes.end + 10).await;
            let (mut journal, _) = scrub_pass(&mut sim, journal, 0).await;
            assert!(journal.holds_stale_damage(), "{at}");
            let pairs = journal.pairs();

            // The reserve gives eight blocks back, and all but one are gone.
            let limit = used(&sim) - 7 * 4096;
            sim.set_disk_capacity(ip(), Some(DiskCapacity::new(limit)));
            let (back, merged) = run(&mut sim, move |_| async move {
                let merged = journal.merge(u64::MAX).await;
                (journal, merged)
            })
            .await;
            journal = back;
            assert!(
                matches!(merged, Err(CommitError::NoSpace { .. })),
                "{at}: {merged:?}"
            );
            assert_eq!(journal.pairs(), pairs, "{at}");

            sim.set_disk_capacity(ip(), None);
            journal = put(&mut sim, journal, &[(6, 1, 100)]).await;
            assert_eq!(journal.pairs(), pairs, "{at}: the batch is in the old pair");
            drop(journal);
            sim.simulate_crash_for_process(ip(), true);
            let (journal, recovery) = reopen(&mut sim).await.expect(&at);
            assert!(recovery.corrupt.is_empty(), "{at}: {recovery:?}");
            assert_eq!(journal.positions().count(), 6, "{at}: {recovery:?}");
        }
    });
}

fn one(position: u64, len: usize) -> Batch {
    let mut batch = Batch::new();
    batch.put(
        position,
        stamp(position, 1),
        id(position, 1),
        payload(position, 1, len),
    );
    batch
}

async fn try_commit(
    sim: &mut SimWorld,
    mut journal: J,
    batch: Batch,
) -> (J, Result<(), CommitError>) {
    run(sim, move |_| async move {
        let committed = journal.commit(batch).await;
        (journal, committed)
    })
    .await
}

/// A batch of one block needs two blocks, not a whole step of zeros.
#[test]
fn a_small_batch_lands_while_the_disk_has_room_for_it() {
    runtime().block_on(async {
        let mut sim = sim(61);
        let config = JournalConfig::default();
        let mut journal = run(&mut sim, move |provider| async move {
            Journal::<_>::create(provider, DIR, JOURNAL, config, b"born").await
        })
        .await
        .expect("create");
        journal = put(&mut sim, journal, &[(0, 1, 3000)]).await;
        for position in 1..200 {
            leave(&sim, 100 * 1024);
            let (back, committed) = try_commit(&mut sim, journal, one(position, 3000)).await;
            journal = back;
            committed.unwrap_or_else(|error| panic!("position {position}: {error}"));
        }
    });
}

/// The disk fills up. Each batch that does not fit is refused and absent,
/// the journal opens as often as the process restarts, with and without a
/// power loss, and a floor raise frees the space.
async fn fill_up_restart_and_free(seed: u64, len: usize) {
    let at = format!("seed {seed}, payloads of {len} bytes");
    let mut sim = sim(seed);
    let mut journal = create(&mut sim).await;
    // The space left is not whole blocks: a write that takes the last sectors
    // may hold a whole entry that ends in the first sector of its last block.
    sim.set_disk_capacity(
        ip(),
        Some(DiskCapacity::new((400 << 10) + seed * (4096 + 512))),
    );
    let mut next = 0;
    let mut refused = 0;
    for restart in 0..12 {
        // Small batches after large ones: they fill what is left.
        for len in [len, 10] {
            loop {
                let (back, committed) = try_commit(&mut sim, journal, one(next, len)).await;
                journal = back;
                match committed {
                    Ok(()) => next += 1,
                    Err(CommitError::NoSpace { .. }) => break,
                    Err(error) => panic!("{at}, restart {restart}: {error}"),
                }
            }
            refused += 1;
            assert_eq!(journal.state(next), State::Empty, "{at}");
        }
        drop(journal);
        if restart % 2 == 1 {
            sim.simulate_crash_for_process(ip(), true);
        }
        let (back, recovery) = reopen(&mut sim)
            .await
            .unwrap_or_else(|error| panic!("{at}, restart {restart}: {error}"));
        journal = back;
        assert!(recovery.corrupt.is_empty(), "{at}: {recovery:?}");
        assert_eq!(journal.state(next), State::Empty, "{at}");
        let live = journal.positions().count();
        assert_eq!(live as u64, next, "{at}: every acknowledged entry");
    }
    assert!(refused > 0 && next > 0, "{at}");

    let mut raise = Batch::new();
    raise.truncate_prefix(next);
    let mut journal = commit(&mut sim, journal, raise)
        .await
        .unwrap_or_else(|error| panic!("{at}: the floor raise: {error}"));
    for position in next..next + 5 {
        journal = commit(&mut sim, journal, one(position, len))
            .await
            .unwrap_or_else(|error| panic!("{at}: after the floor raise: {error}"));
    }
    let (_, bytes) = read(&mut sim, journal, next).await;
    assert_eq!(bytes.expect("intact"), payload(next, 1, len), "{at}");
}

#[test]
fn a_full_disk_never_locks_the_journal() {
    for seed in 0..8 {
        for len in [100, 3000, 9000, 40_000] {
            runtime().block_on(fill_up_restart_and_free(seed, len));
        }
    }
}

/// A creation that the full disk stops leaves no journal, or an empty one
/// that opens while the disk is still full.
#[test]
fn a_creation_on_a_full_disk_leaves_a_journal_that_opens() {
    runtime().block_on(async {
        let (mut stopped, mut opened) = (0, 0);
        for blocks in 0..40 {
            for crash in [false, true] {
                let mut sim = sim(blocks);
                sim.set_disk_capacity(ip(), Some(DiskCapacity::new(blocks * 4096)));
                let created = run(&mut sim, move |provider| async move {
                    Journal::<_>::create(provider, DIR, JOURNAL, config(), b"born").await
                })
                .await;
                stopped += u64::from(created.is_err());
                drop(created);
                if crash {
                    sim.simulate_crash_for_process(ip(), true);
                }
                let found = reopen_raw(&mut sim)
                    .await
                    .unwrap_or_else(|error| panic!("{blocks} blocks, crash {crash}: {error}"));
                opened += u64::from(found.is_some());
            }
        }
        assert!(stopped > 0 && opened > 0, "{stopped} {opened}");
    });
}

/// A crash after a batch's entries are durable leaves the open to write its
/// hints. Their blocks are on the disk before the entries, so the open needs
/// no room for them, however many they are.
#[test]
fn an_open_on_a_full_disk_writes_back_the_hints_a_crash_cut() {
    runtime().block_on(async {
        let mut rebuilt = 0;
        for budget in 0..20 {
            let mut sim = sim(budget);
            let journal = create(&mut sim).await;
            let mut journal = put(&mut sim, journal, &[(0, 1, 100)]).await;
            let mut wide = Batch::new();
            for position in 1..=200 {
                let bytes = payload(position, 1, 10);
                wide.put(position, stamp(position, 1), id(position, 1), bytes);
            }
            let handle = tokio::spawn(async move { journal.commit(wide).await });
            cut_after(&mut sim, handle, budget).await;
            sim.simulate_crash_for_process(ip(), true);
            leave(&sim, 0);
            let (journal, recovery) = reopen(&mut sim)
                .await
                .unwrap_or_else(|error| panic!("crash after {budget} events: {error}"));
            rebuilt += u64::from(recovery.hints_rewritten);
            assert!(matches!(journal.state(0), State::Live), "{budget}");
        }
        assert!(
            rebuilt > 0,
            "no crash fell between the entries and the hints"
        );
    });
}

/// Reopen eight times on a full disk. Opens after the first start no pair:
/// it left an unused one as the active pair.
async fn eight_opens_on_a_full_disk(sim: &mut SimWorld, what: &str) {
    leave(sim, 0);
    let mut kept = None;
    for round in 0..8 {
        let (journal, _) = reopen(sim)
            .await
            .unwrap_or_else(|error| panic!("{what}: open {round} on the full disk: {error}"));
        assert_eq!(journal.positions().count(), 6, "{what}: open {round}");
        let pairs = kept.get_or_insert_with(|| journal.pairs());
        assert_eq!(*pairs, journal.pairs(), "{what}: open {round}");
    }
}

/// A damaged header copy, whose twin serves, costs an open no room: neither
/// in a sealed pair, nor in an unused last one, whose copy the open repairs.
#[test]
fn a_damaged_header_copy_never_locks_a_journal_on_a_full_disk() {
    runtime().block_on(async {
        for (damaged, name) in [
            (None, ""),
            (Some(1), "hint"),
            (Some(3), "hint"),
            (Some(3), "data"),
        ] {
            let mut sim = sim(71);
            drop(five(&mut sim).await);
            // Pair 1 is sealed by this open, pair 2 by the next.
            let (journal, _) = reopen(&mut sim).await.expect("reopen");
            drop(put(&mut sim, journal, &[(9, 1, 100)]).await);
            let (journal, _) = reopen(&mut sim).await.expect("reopen");
            assert_eq!(journal.pairs(), vec![1, 2, 3]);
            drop(journal);
            if let Some(pair) = damaged {
                flip(&mut sim, format!("{DIR}/{pair:020}.{name}"), 40).await;
            }
            eight_opens_on_a_full_disk(&mut sim, &format!("pair {damaged:?} {name}")).await;
            let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
            assert_eq!(journal.pairs(), vec![1, 2, 3]);
            // The rewrite in place needed no room.
            assert_eq!(recovery.headers_damaged, 0);
        }
    });
}

/// The same with no rot: a power loss inside the creation of a pair, between
/// its two header writes, leaves one torn copy.
#[test]
fn a_crash_in_a_pair_creation_never_locks_a_journal_on_a_full_disk() {
    runtime().block_on(async {
        let mut damaged = 0;
        for budget in 10..40 {
            for seed in 0..4 {
                let mut sim = SimWorld::new_with_seed(1000 + seed);
                let mut storage = StorageConfiguration::fast_local();
                storage.garbage_fill_probability = 0.5;
                sim.set_storage_config(storage);
                drop(five(&mut sim).await);
                // A power loss somewhere inside this open, which creates pair 2.
                let handle = tokio::spawn(Journal::<_>::open(
                    sim.storage_provider(ip()),
                    DIR,
                    JOURNAL,
                    config(),
                ));
                cut_after(&mut sim, handle, budget).await;
                sim.simulate_crash_for_process(ip(), true);
                let (journal, recovery) = reopen(&mut sim).await.expect("after the crash");
                damaged += recovery.headers_damaged;
                drop(put(&mut sim, journal, &[(9, 1, 100)]).await);
                let what = format!("crash after {budget} events, seed {seed}");
                eight_opens_on_a_full_disk(&mut sim, &what).await;
            }
        }
        assert!(damaged > 0, "no crash left a damaged header copy");
    });
}

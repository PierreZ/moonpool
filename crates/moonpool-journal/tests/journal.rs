//! The journal on the simulator's storage: positions in any order, reopen,
//! rolls, the floor and tombstones, every row of the recovery table, the
//! metainfo copies, and crash loops under two fault models.

use std::future::Future;
use std::net::IpAddr;

use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_journal::{
    Batch, COPY_FLIP, CommitError, Durable, ID_SIZE, Id, Journal, JournalConfig, JournalId, Layout,
    LayoutShard, Merge, OpenError, ReadError, Recovery, Scrub, ScrubError, State,
};
use moonpool_sim::{SimStorageProvider, SimWorld, StorageConfiguration, WritebackErrorReporting};

mod support;
use support::{CrashModel, crash_loop, cut_after};

pub(crate) const DIR: &str = "wal";
pub(crate) const JOURNAL: JournalId = JournalId(0x00C0_FFEE);

pub(crate) fn ip() -> IpAddr {
    "10.0.0.1".parse().expect("valid IP")
}

pub(crate) fn config() -> JournalConfig {
    JournalConfig::small()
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

pub(crate) fn payload(position: u64, version: u64, len: usize) -> Vec<u8> {
    let seed = position.wrapping_mul(31) ^ version.wrapping_mul(131);
    (0..len)
        .map(|at| (seed.wrapping_add(at as u64) % 251) as u8)
        .collect()
}

type J = Journal<SimStorageProvider>;

async fn create(sim: &mut SimWorld) -> J {
    run(sim, move |provider| async move {
        Journal::create(provider, DIR, JOURNAL, config(), b"born").await
    })
    .await
    .expect("create")
}

async fn reopen(sim: &mut SimWorld) -> Result<(J, Recovery), OpenError> {
    run(sim, move |provider| async move {
        Journal::open(provider, DIR, JOURNAL, config()).await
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

async fn read(sim: &mut SimWorld, journal: J, position: u64) -> (J, Result<Vec<u8>, ReadError>) {
    run(sim, move |_| async move {
        let read = journal.read(position).await.map(|entry| entry.payload);
        (journal, read)
    })
    .await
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

/// A byte of `position`'s hint record, and a byte of its payload.
fn spots(journal: &J, position: u64) -> ((String, u64), (String, u64)) {
    let layout = journal.layout(position).expect("a live position");
    // A double fault on a hint and its entry header costs the whole copy:
    // the hint counts against it, the entry against its position.
    assert_eq!(layout.record.stripe, None);
    assert_eq!(layout.entry.stripe, Some(position));
    (
        (layout.record.path, layout.record.bytes.start + 30),
        (layout.entry.path, layout.entry.bytes.end - 1),
    )
}

/// A byte of `position`'s entry header: damage there leaves nothing of the
/// entry, where a payload byte leaves its header.
fn header_spot(journal: &J, position: u64) -> (String, u64) {
    let layout = journal.layout(position).expect("a live position");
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
            assert_eq!(
                journal.state(position),
                State::Live {
                    id: id(position, version),
                    len: u32::try_from(len).expect("small"),
                }
            );
        }
    });
}

#[test]
fn an_empty_directory_holds_no_journal_and_create_refuses_an_existing_one() {
    runtime().block_on(async {
        let mut sim = sim(2);
        let none = run(&mut sim, |provider| async move {
            Journal::open(provider, DIR, JOURNAL, config())
                .await
                .map(|found| found.is_none())
        })
        .await;
        assert!(none.expect("open"), "no journal yet");
        drop(create(&mut sim).await);
        let again = run(&mut sim, |provider| async move {
            Journal::create(provider, DIR, JOURNAL, config(), b"")
                .await
                .map(drop)
        })
        .await;
        assert!(matches!(again, Err(OpenError::AlreadyExists)), "{again:?}");
        let wrong = run(&mut sim, |provider| async move {
            Journal::open(provider, DIR, JournalId(7), config())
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
        // An open with no commit after it leaves an empty pair; the next
        // open fences it as well.
        drop(journal);
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(journal.pairs().len(), rolled + 2);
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
                Journal::open(provider, DIR, JOURNAL, bad).await.map(|_| ())
            })
            .await;
            assert!(
                matches!(refused, Err(OpenError::InvalidConfig(_))),
                "{grow_step}: {refused:?}"
            );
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
        batch.clear(25..27);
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
        assert_eq!(journal.floor(), 24);
        let positions: Vec<u64> = journal.positions().map(|(p, _)| p).collect();
        assert_eq!(positions, vec![24, 27, 28, 29, 30], "nothing came back");
        let below = commit(&mut sim, journal, {
            let mut batch = Batch::new();
            batch.put(3, id(3, 9), b"x".to_vec());
            batch
        })
        .await;
        assert!(
            matches!(
                below,
                Err(CommitError::BelowFloor {
                    position: 3,
                    floor: 24
                })
            ),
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
        batch.clear(last - 1..);
        journal = commit(&mut sim, journal, batch).await.expect("clear");
        assert_eq!(journal.state(last - 1), State::Empty);
        assert_eq!(journal.state(last), State::Empty);
        // Each form of range ends where it says.
        journal = put(&mut sim, journal, &[(last, 2, 10)]).await;
        let mut batch = Batch::new();
        batch.clear(last..last).clear(5..last);
        journal = commit(&mut sim, journal, batch)
            .await
            .expect("exclusive end");
        let positions: Vec<u64> = journal.positions().map(|(p, _)| p).collect();
        assert_eq!(positions, vec![4, last], "an exclusive end keeps its end");
        let mut batch = Batch::new();
        batch.clear(last..=last);
        journal = commit(&mut sim, journal, batch).await.expect("inclusive");
        let positions: Vec<u64> = journal.positions().map(|(p, _)| p).collect();
        assert_eq!(positions, vec![4]);
        journal = put(&mut sim, journal, &[(last, 3, 10)]).await;
        let mut batch = Batch::new();
        batch.clear(..);
        journal = commit(&mut sim, journal, batch).await.expect("all");
        assert_eq!(journal.positions().count(), 0, "`..` clears every position");
        journal = put(&mut sim, journal, &[(7, 4, 10), (last, 4, 10)]).await;
        let mut batch = Batch::new();
        batch.clear(8..=last);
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
        let journal = five(&mut sim).await;
        let ((hint, at), _) = spots(&journal, 3);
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
        let journal = five(&mut sim).await;
        let (_, (entry, at)) = spots(&journal, 2);
        drop(journal);
        flip(&mut sim, entry, at).await;
        // Before the last batch, the open trusts the hint; the read finds
        // the damage and names the entry.
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        assert!(matches!(journal.state(2), State::Live { .. }));
        let (journal, bytes) = read(&mut sim, journal, 2).await;
        assert!(
            matches!(bytes, Err(ReadError::Damaged { position: 2, id }) if id == id_of(2)),
            "{bytes:?}"
        );
        let replay = run(&mut sim, move |_| async move { journal.replay(..).await })
            .await
            .expect("replay");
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

fn id_of(position: u64) -> Id {
    id(position, 1)
}

#[test]
fn a_damaged_entry_in_the_last_batch_with_an_intact_hint_is_corrupt() {
    runtime().block_on(async {
        let mut sim = sim(7);
        let journal = create(&mut sim).await;
        let journal = put(&mut sim, journal, &[(1, 1, 100), (2, 1, 100)]).await;
        let (_, (entry, at)) = spots(&journal, 2);
        drop(journal);
        flip(&mut sim, entry, at).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.corrupt, vec![(2, id_of(2))]);
        assert_eq!(journal.state(2), State::Corrupt { id: id_of(2) });
        assert!(matches!(journal.state(1), State::Live { .. }));
        // It stays corrupt across opens until the caller writes it again.
        drop(journal);
        // Sealed now: the open trusts its hint and the read finds the
        // damage again.
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        let (journal, bytes) = read(&mut sim, journal, 2).await;
        assert!(
            matches!(bytes, Err(ReadError::Damaged { position: 2, .. })),
            "{bytes:?}"
        );
        let journal = put(&mut sim, journal, &[(2, 2, 10)]).await;
        assert!(matches!(journal.state(2), State::Live { .. }));
    });
}

#[test]
fn a_damaged_hint_and_entry_before_the_last_batch_refuse_to_open() {
    runtime().block_on(async {
        let mut sim = sim(8);
        let journal = five(&mut sim).await;
        let ((hint, hint_at), _) = spots(&journal, 3);
        let (entry, entry_at) = header_spot(&journal, 3);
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
        let journal = five(&mut sim).await;
        let ((hint, hint_at), (entry, entry_at)) = spots(&journal, 3);
        drop(journal);
        flip(&mut sim, hint, hint_at).await;
        flip(&mut sim, entry, entry_at).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("the header names the entry");
        assert_eq!(recovery.corrupt, vec![(3, id_of(3))]);
        assert_eq!(journal.state(3), State::Corrupt { id: id_of(3) });
    });
}

/// The last batch, its hint block lost (zeros, as a crash before the hint
/// write leaves it): the entries alone decide.
async fn last_batch_without_hints(sim: &mut SimWorld, tear_entry: bool, witnessed: bool) -> J {
    let journal = create(sim).await;
    let journal = put(sim, journal, &[(1, 1, 100)]).await;
    let mut batch = Batch::new();
    batch
        .put(2, id(2, 1), payload(2, 1, 100))
        .put(3, id(3, 1), payload(3, 1, 100));
    if witnessed {
        batch.set_meta("witness");
    }
    let journal = commit(sim, journal, batch).await.expect("commit");
    let layout = journal.layout(2).expect("live");
    let (entry, entry_at) = header_spot(&journal, 3);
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
        let journal = last_batch_without_hints(&mut sim, false, false).await;
        assert!(matches!(journal.state(2), State::Live { .. }));
        assert!(matches!(journal.state(3), State::Live { .. }));
        // The hints are back on disk: a fault on an entry now is one fault.
        let (_, (entry, at)) = spots(&journal, 2);
        drop(journal);
        flip(&mut sim, entry, at).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("one fault");
        assert!(!recovery.torn);
        let (_, bytes) = read(&mut sim, journal, 2).await;
        assert!(
            matches!(bytes, Err(ReadError::Damaged { position: 2, .. })),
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
        assert!(matches!(journal.state(1), State::Live { .. }));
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

#[test]
fn a_witnessed_last_batch_with_two_faults_refuses_to_open() {
    runtime().block_on(async {
        let mut sim = sim(12);
        let journal = create(&mut sim).await;
        let journal = put(&mut sim, journal, &[(1, 1, 100)]).await;
        let mut batch = Batch::new();
        batch
            .put(2, id(2, 1), payload(2, 1, 100))
            .set_meta("witness");
        let journal = commit(&mut sim, journal, batch).await.expect("commit");
        let ((hint, hint_at), _) = spots(&journal, 2);
        let (entry, entry_at) = header_spot(&journal, 2);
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
        // 70 writes: hint records 0 to 63 in the first block, 64 to 69 in
        // the second. No metainfo in the batch, so only its hints witness it.
        let puts: Vec<(u64, u64, usize)> = (10..80).map(|position| (position, 1, 20)).collect();
        let journal = put(&mut sim, journal, &puts).await;
        let first = journal.layout(10).expect("live");
        assert_eq!(
            first.record.bytes.start % 4096,
            0,
            "a batch starts a hint block"
        );
        let second = journal.layout(74).expect("live");
        assert_eq!(second.record.bytes.start, first.record.bytes.start + 4096);
        let (entry, entry_at) = header_spot(&journal, 10);
        drop(journal);
        zero(&mut sim, first.record.path, first.record.bytes.start, 4096).await;
        flip(&mut sim, entry, entry_at).await;
        let opened = reopen(&mut sim).await;
        assert!(
            matches!(opened, Err(OpenError::DoubleFault { batch: 2, index: 0 })),
            "hint records 64 to 69 witness batch 2: {opened:?}"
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
        let journal = put(&mut sim, journal, &puts).await;
        let first = journal.layout(10).expect("live");
        drop(journal);
        zero(&mut sim, first.record.path, first.record.bytes.start, 4096).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("one fault");
        assert!(!recovery.torn && recovery.corrupt.is_empty());
        assert_eq!(recovery.rebuilt, 64);
        for position in 10..80 {
            assert!(
                matches!(journal.state(position), State::Live { .. }),
                "{position}"
            );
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
        let layout = journal.layout(2).expect("live");
        drop(journal);
        zero(&mut sim, layout.record.path, layout.record.bytes.start, 64).await;
        zero(&mut sim, layout.entry.path, layout.entry.bytes.start, 64).await;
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
        flip(&mut sim, format!("{DIR}/00000000000000000001.hint"), 40).await;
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
        batch.put(2, id(2, 1), b"x".to_vec()).set_meta("vote=4");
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
        Journal::open(provider, DIR, JOURNAL, config()).await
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

#[test]
fn a_dropped_commit_poisons_the_journal() {
    runtime().block_on(async {
        let mut sim = sim(21);
        let journal = create(&mut sim).await;
        let (sender, receiver) = std::sync::mpsc::channel();
        let handle = tokio::spawn(async move {
            let mut journal = journal;
            let mut batch = Batch::new();
            batch.put(1, id(1, 1), vec![7; 3000]);
            let commit = journal.commit(batch);
            // Dropped at its first await.
            let mut commit = Box::pin(commit);
            let _ = futures::poll!(commit.as_mut());
            drop(commit);
            sender.send(journal).expect("send");
        });
        cut_after(&mut sim, handle, 1000).await;
        let mut journal = receiver.recv().expect("the journal");
        let again = run(&mut sim, move |_| async move {
            journal.commit(Batch::new()).await
        })
        .await;
        assert!(matches!(again, Err(CommitError::Poisoned)), "{again:?}");
    });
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
            batch.put(2, id(2, 1), payload(2, 1, len));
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
    let live = matches!(journal.state(2), State::Live { .. });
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
        matches!(journal.state(2), State::Live { .. }),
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
        assert_eq!(journal.floor(), 5);
        assert_eq!(journal.positions().count(), 0);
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
        let Err(CommitError::CopyChanged { position }) = refused else {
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
        batch.clear(3..4).clear(5..6);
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
            assert_eq!(step.keydir_walks, 0, "intact hints: {step:?}");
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
            assert_eq!(
                journal.state(*position),
                State::Live {
                    id: id(*position, if position % 2 == 0 { 2 } else { 1 }),
                    len: u32::try_from(bytes.len()).expect("small")
                }
            );
        }
    });
}

#[test]
fn a_merge_stops_at_a_damaged_entry_and_goes_on_once_it_is_written_again() {
    runtime().block_on(async {
        let mut sim = sim(41);
        let journal = five(&mut sim).await;
        let (_, (entry, at)) = spots(&journal, 2);
        drop(journal);
        flip(&mut sim, entry, at).await;
        let (journal, _) = reopen(&mut sim).await.expect("reopen");
        let (journal, found) = merge(&mut sim, journal, 1 << 20).await;
        assert_eq!(found.damaged, vec![(2, id_of(2))], "{found:?}");
        assert_eq!(found.pairs_removed, 0, "the damaged entry keeps its pair");
        assert_eq!(journal.state(2), State::Corrupt { id: id_of(2) });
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
        let journal = five(&mut sim).await;
        let ((hint, at), _) = spots(&journal, 3);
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
        let journal = put(&mut sim, journal, &[(4, 1, 100)]).await;
        // Entry 2's payload rots, and the hint of entry 1 in the same block.
        let (_, (entry, entry_at)) = spots(&journal, 2);
        let ((hint, hint_at), _) = spots(&journal, 1);
        flip(&mut sim, entry, entry_at).await;
        flip(&mut sim, hint, hint_at).await;
        let (journal, found) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert_eq!(found.damaged, vec![(2, id_of(2))], "{found:?}");
        assert_eq!(found.hints_unrepaired, 1, "{found:?}");
        assert_eq!(found.hints_repaired, 0, "{found:?}");
        assert_eq!(journal.state(2), State::Corrupt { id: id_of(2) });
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
        let journal = five(&mut sim).await;
        let ((hint, hint_at), _) = spots(&journal, 3);
        let (entry, entry_at) = header_spot(&journal, 3);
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
/// reopen: four blocks of hint records.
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

#[test]
fn a_merge_goes_on_from_its_cursor() {
    runtime().block_on(async {
        let mut sim = sim(49);
        let mut journal = four_hint_blocks(&mut sim).await;
        // Budget 0: one copy per call, each call reads one block of hint
        // records from where the last one stopped. A call that started at
        // the first record would read the dead first block again, and more,
        // from call 65 on.
        for position in 1..=70 {
            let (back, step) = merge(&mut sim, journal, 0).await;
            journal = back;
            assert_eq!(step.copied, 1, "{step:?}");
            assert_eq!(step.hints_read, 64, "{step:?}");
            assert_eq!(step.keydir_walks, 0, "{step:?}");
            assert!(matches!(journal.state(position), State::Live { .. }));
        }
    });
}

#[test]
fn a_merge_stops_reading_hints_once_it_met_every_live_position() {
    runtime().block_on(async {
        let mut sim = sim(53);
        let journal = four_hint_blocks(&mut sim).await;
        // Only position 1 is left live in pair 1: the walk meets it in the
        // first block it reads and reads none of the other three.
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
fn a_merge_walks_the_keydir_for_a_live_entry_whose_hint_record_rotted() {
    runtime().block_on(async {
        let mut sim = sim(50);
        let journal = five(&mut sim).await;
        let ((hint, at), _) = spots(&journal, 3);
        drop(journal);
        flip(&mut sim, hint, at).await;
        // The open rebuilds position 3 from its entry; the hint file keeps
        // the damaged record.
        let (journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.rebuilt, 1);
        let (mut journal, found) = merge(&mut sim, journal, 1 << 20).await;
        assert_eq!(found.copied, 5, "{found:?}");
        assert_eq!(found.keydir_walks, 1, "{found:?}");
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
        let journal = four_hint_blocks(&mut sim).await;
        // The record of position 70, in the second block, rots: the cursor
        // passes it, and the keydir walk must still copy position 70.
        let ((hint, at), _) = spots(&journal, 70);
        drop(journal);
        flip(&mut sim, hint, at).await;
        let (mut journal, _) = reopen(&mut sim).await.expect("reopen");
        let mut walks = 0;
        let mut calls = 0;
        loop {
            let (back, step) = merge(&mut sim, journal, 4_000).await;
            journal = back;
            walks += step.keydir_walks;
            calls += 1;
            assert!(step.damaged.is_empty(), "{step:?}");
            if !journal.pairs().contains(&1) {
                break;
            }
            assert!(calls < 100, "the merge never finished: {step:?}");
        }
        assert!(walks >= 1, "the rotted record was never met");
        for position in 1..=256 {
            let (back, read) = read(&mut sim, journal, position).await;
            journal = back;
            assert_eq!(read.expect("live"), payload(position, 1, 10), "{position}");
        }
    });
}

#[test]
fn a_damaged_entry_the_cursor_passed_is_reported_by_every_call_and_pins_nothing() {
    runtime().block_on(async {
        let mut sim = sim(52);
        let journal = four_hint_blocks(&mut sim).await;
        let (_, (entry, at)) = spots(&journal, 2);
        drop(journal);
        flip(&mut sim, entry, at).await;
        let (mut journal, _) = reopen(&mut sim).await.expect("reopen");
        // Budget 0: the first call copies position 1 and stops before 2.
        // Each next call reports position 2 again, copies one entry, and
        // reads one block of hints from where the last one stopped, not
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
            assert_eq!(step.keydir_walks, 0, "call {call}: {step:?}");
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
fn a_scrub_leaves_the_hints_of_an_unwitnessed_last_batch_to_the_next_open() {
    runtime().block_on(async {
        let mut sim = sim(48);
        let journal = create(&mut sim).await;
        let journal = put(&mut sim, journal, &[(1, 1, 100), (2, 1, 100)]).await;
        let ((hint, at), _) = spots(&journal, 1);
        flip(&mut sim, hint, at).await;
        let (journal, found) = scrub_pass(&mut sim, journal, 1 << 20).await;
        assert_eq!(found.hints_repaired, 0, "{found:?}");
        assert_eq!(found.hints_unrepaired, 1, "{found:?}");
        drop(journal);
        let (_, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.rebuilt, 1);
        assert!(recovery.hints_rewritten);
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
async fn damage_mixed(sim: &mut SimWorld, journal: &J) -> Vec<(u64, Id)> {
    let (_, (entry, at)) = spots(journal, 50);
    flip(sim, entry, at).await;
    let (entry, at) = header_spot(journal, 120);
    flip(sim, entry, at).await;
    let (_, (entry, at)) = spots(journal, 200);
    flip(sim, entry, at).await;
    vec![(50, id_of(50)), (120, id_of(120)), (200, id_of(200))]
}

#[test]
fn a_last_batch_read_in_runs_names_each_damaged_entry_and_only_those() {
    runtime().block_on(async {
        let mut sim = sim(60);
        let journal = create(&mut sim).await;
        let journal = put(&mut sim, journal, &mixed_batch()).await;
        let damaged = damage_mixed(&mut sim, &journal).await;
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
        let journal = put(&mut sim, journal, &[(1_000, 1, 10)]).await;
        let damaged = damage_mixed(&mut sim, &journal).await;
        drop(journal);
        let (mut journal, recovery) = reopen(&mut sim).await.expect("reopen");
        assert_eq!(recovery.corrupt, Vec::new());

        let replay = run(&mut sim, move |_| async move {
            let replay = journal.replay(..).await;
            (journal, replay)
        })
        .await;
        journal = replay.0;
        let replay = replay.1.expect("replay");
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

/// A journal file created, with the regions published at that time.
type Created = (String, Vec<moonpool_core::LayoutRegion>);

/// The simulator's provider, watching that every file the journal creates
/// (the meta file, under its temporary name, and each pair file) already
/// has its first block published: a simulator may rot both copies of a
/// structure it does not know.
#[derive(Clone)]
struct Watched {
    inner: SimStorageProvider,
    /// The regions last published, and every pair file created before its
    /// header region was among them.
    seen: std::sync::Arc<std::sync::Mutex<(Vec<moonpool_core::LayoutRegion>, Vec<String>)>>,
    /// Each journal file created, with the regions published at that time.
    created: std::sync::Arc<std::sync::Mutex<Vec<Created>>>,
}

impl Watched {
    fn new(sim: &SimWorld) -> Self {
        Self {
            inner: sim.storage_provider(ip()),
            seen: std::sync::Arc::default(),
            created: std::sync::Arc::default(),
        }
    }

    fn unpublished(&self) -> Vec<String> {
        self.seen.lock().expect("Mutex poisoned").1.clone()
    }

    /// The regions published when `path` was created.
    fn published_at_creation(&self, path: &str) -> Vec<moonpool_core::LayoutRegion> {
        self.created
            .lock()
            .expect("Mutex poisoned")
            .iter()
            .find(|(created, _)| created == path)
            .map_or_else(Vec::new, |(_, regions)| regions.clone())
    }
}

impl moonpool_core::LocalStorageProvider for Watched {
    type File = <SimStorageProvider as moonpool_core::LocalStorageProvider>::File;

    async fn open(&self, path: &str, options: OpenOptions) -> std::io::Result<Self::File> {
        let journal_file = path.starts_with(&format!("{DIR}/"));
        if journal_file && !StorageProvider::exists(&self.inner, path).await? {
            let mut seen = self.seen.lock().expect("Mutex poisoned");
            let known = seen
                .0
                .iter()
                .any(|region| region.path == path && region.bytes.start == 0);
            if !known {
                seen.1.push(path.to_string());
            }
            let published = seen.0.clone();
            self.created
                .lock()
                .expect("Mutex poisoned")
                .push((path.to_string(), published));
        }
        StorageProvider::open(&self.inner, path, options).await
    }

    async fn exists(&self, path: &str) -> std::io::Result<bool> {
        StorageProvider::exists(&self.inner, path).await
    }

    async fn delete(&self, path: &str) -> std::io::Result<()> {
        StorageProvider::delete(&self.inner, path).await
    }

    async fn rename(&self, from: &str, to: &str) -> std::io::Result<()> {
        StorageProvider::rename(&self.inner, from, to).await
    }

    async fn create_dir_all(&self, path: &str) -> std::io::Result<()> {
        StorageProvider::create_dir_all(&self.inner, path).await
    }

    async fn list_dir(&self, path: &str) -> std::io::Result<Vec<String>> {
        StorageProvider::list_dir(&self.inner, path).await
    }

    async fn sync_dir(&self, path: &str) -> std::io::Result<()> {
        StorageProvider::sync_dir(&self.inner, path).await
    }

    fn publish_store_layout(
        &self,
        store: &str,
        regions: impl FnOnce() -> Vec<moonpool_core::LayoutRegion>,
    ) {
        let regions = regions();
        self.seen
            .lock()
            .expect("Mutex poisoned")
            .0
            .clone_from(&regions);
        StorageProvider::publish_store_layout(&self.inner, store, || regions);
    }
}

/// Create, roll and reopen a journal published from the start, on
/// `watched`; or published after `create` and after the open when `late`.
async fn create_roll_reopen(sim: &mut SimWorld, watched: &Watched, late: bool) {
    let provider = watched.clone();
    let mut journal = run(sim, move |_| async move {
        let journal = if late {
            let mut journal = Journal::create(provider, DIR, JOURNAL, config(), b"born").await?;
            journal.publish_layout(Some(LayoutShard::Whole("s".into())));
            journal
        } else {
            Journal::create_published(
                provider,
                DIR,
                JOURNAL,
                config(),
                b"born",
                LayoutShard::Whole("s".into()),
            )
            .await?
        };
        Ok::<_, OpenError>(journal)
    })
    .await
    .expect("create");
    for version in 1..=40 {
        let mut batch = Batch::new();
        batch.put(
            version,
            id(version, version),
            payload(version, version, 3000),
        );
        journal = run(sim, move |_| async move {
            journal.commit(batch).await.map(|()| journal)
        })
        .await
        .expect("commit");
    }
    assert!(journal.pairs().len() > 1, "the log rolled");
    drop(journal);
    let provider = watched.clone();
    let (journal, _) = run(sim, move |_| async move {
        let opened = if late {
            Journal::open(provider, DIR, JOURNAL, config()).await?
        } else {
            Journal::open_published(
                provider,
                DIR,
                JOURNAL,
                config(),
                LayoutShard::Whole("s".into()),
            )
            .await?
        };
        let (mut journal, recovery) = opened.expect("a journal is there");
        if late {
            journal.publish_layout(Some(LayoutShard::Whole("s".into())));
        }
        Ok::<_, OpenError>((journal, recovery))
    })
    .await
    .expect("reopen");
    assert!(journal.pairs().len() > 2, "the open started a pair");
}

/// A journal published from its creation publishes the header regions of
/// every pair before the pair is written: the first pair, each roll, and
/// the pair each open starts. Published after `open`, the pair the open
/// started was written while the simulator did not know its headers.
#[test]
fn every_new_pair_is_published_before_its_first_write() {
    runtime().block_on(async {
        let mut sim = sim(11);
        let watched = Watched::new(&sim);
        create_roll_reopen(&mut sim, &watched, false).await;
        assert_eq!(watched.unpublished(), Vec::<String>::new());

        let mut sim = self::sim(11);
        let late = Watched::new(&sim);
        create_roll_reopen(&mut sim, &late, true).await;
        // Published late: the meta file, the first pair and the pair of the
        // open were written unknown; the rolls in between were published.
        let unpublished = late.unpublished();
        let opened = unpublished
            .last()
            .and_then(|path| path.strip_prefix("wal/"))
            .and_then(|name| name.split('.').next())
            .expect("the open's pair is the last");
        assert_eq!(
            unpublished,
            vec![
                "wal/meta.tmp".to_string(),
                "wal/00000000000000000001.data".to_string(),
                "wal/00000000000000000001.hint".to_string(),
                format!("wal/{opened}.data"),
                format!("wal/{opened}.hint"),
            ]
        );
    });
}

/// While an open starts its pair, the last pair is not fenced yet: an open
/// after a crash there reads its hint file to the end and refuses an
/// unreadable sector past the last record. That tail stays published
/// until the new pair's fence lands.
#[test]
fn the_unfenced_tail_stays_published_while_the_open_starts_its_pair() {
    runtime().block_on(async {
        let mut sim = sim(11);
        let watched = Watched::new(&sim);
        create_roll_reopen(&mut sim, &watched, false).await;
        let mut created = watched
            .created
            .lock()
            .expect("Mutex poisoned")
            .iter()
            .map(|(path, _)| path.clone())
            .filter(|path| {
                std::path::Path::new(path)
                    .extension()
                    .is_some_and(|ext| ext == "hint")
            })
            .collect::<Vec<_>>();
        let opened = created.pop().expect("the open's pair");
        let last = created.pop().expect("the pair before the open");
        let published = watched.published_at_creation(&opened);
        let tail = published
            .iter()
            .find(|region| region.path == last && region.kind == Layout::DEAD)
            .unwrap_or_else(|| panic!("no tail of {last} when {opened} was created"));
        assert!(tail.bytes.start < tail.bytes.end, "{tail:?}");
    });
}

/// Every record no position names any more is published: its hint record
/// and its entry header, as `Layout::DEAD` with no stripe. Thirty puts on
/// eight positions and three clears of 0..2 leave six live positions, 24
/// overwritten or cleared puts and three clear records. A simulator lets
/// damage land on bytes no region names, and the open refuses a dead
/// record damaged in both places just as a live one.
#[test]
fn every_dead_record_is_published_and_its_double_fault_refuses_the_open() {
    runtime().block_on(async {
        let mut sim = sim(13);
        let mut journal = create(&mut sim).await;
        for version in 1..=30 {
            journal = put(&mut sim, journal, &[(version % 8, version, 3000)]).await;
            if version % 10 == 0 {
                let mut batch = Batch::new();
                batch.clear(0..2);
                journal = commit(&mut sim, journal, batch).await.expect("clear");
            }
        }
        drop(journal);
        let (journal, _) = run(&mut sim, move |provider| async move {
            Journal::open_published(
                provider,
                DIR,
                JOURNAL,
                config(),
                LayoutShard::Whole("s".into()),
            )
            .await
        })
        .await
        .expect("reopen")
        .expect("a journal is there");
        assert!(journal.pairs().len() > 2, "the log rolled");
        assert_eq!(journal.positions().count(), 6);
        let dead = journal
            .regions()
            .into_iter()
            .filter(|region| region.kind == Layout::DEAD)
            .collect::<Vec<_>>();
        assert_eq!(
            dead.len(),
            2 * 27,
            "a hint record and an entry header each: {dead:?}"
        );
        assert!(dead.iter().all(|region| region.stripe.is_none()));
        // The first dead record: damage both its hint and its entry header.
        let (hint, entry) = (&dead[0], &dead[1]);
        let ext = |path: &str| {
            std::path::Path::new(path)
                .extension()
                .and_then(|ext| ext.to_str())
                .map(str::to_owned)
        };
        assert_eq!(
            (ext(&hint.path), ext(&entry.path)),
            (Some("hint".into()), Some("data".into()))
        );
        drop(journal);
        flip(&mut sim, hint.path.clone(), hint.bytes.start + 8).await;
        flip(&mut sim, entry.path.clone(), entry.bytes.start + 8).await;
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

/// Three replicas of shard `s`, each a journal published `Striped` with
/// positions 0..4, in a shard that needs two clean copies of each
/// position: the world, the replicas and each replica's layouts.
async fn three_striped_replicas() -> (SimWorld, Vec<IpAddr>, Vec<Vec<Layout>>) {
    use moonpool_sim::ShardFaults;
    use moonpool_sim::shard::{Replica, Replication};

    let nodes: Vec<IpAddr> = (1..=3)
        .map(|at| format!("10.0.1.{at}").parse().expect("ip"))
        .collect();
    let mut sim = sim(17);
    drop(sim.install_shard_book(ShardFaults::default()));
    let replicas = nodes
        .iter()
        .map(|ip| Replica::new(ip.to_string()))
        .collect::<Vec<_>>();
    moonpool_sim::shard!("s", current = Replication::tolerates(replicas, 1, 1));
    let mut layouts = Vec::new();
    for &node in &nodes {
        let layout = run_on(&mut sim, node, |provider| async move {
            let mut journal = Journal::create_published(
                provider,
                DIR,
                JOURNAL,
                config(),
                b"born",
                LayoutShard::Striped("s".into()),
            )
            .await
            .expect("create");
            let mut batch = Batch::new();
            for position in 0..4 {
                batch.put(position, id(position, 1), payload(position, 1, 100));
            }
            journal.commit(batch).await?;
            let layouts = (0..4)
                .map(|position| journal.layout(position).expect("live"))
                .collect::<Vec<_>>();
            Ok::<_, CommitError>(layouts)
        })
        .await
        .expect("create and commit");
        layouts.push(layout);
    }
    (sim, nodes, layouts)
}

/// One byte at the start of `region`, past its first eight.
fn byte_of(region: &moonpool_core::LayoutRegion) -> std::ops::Range<u64> {
    region.bytes.start + 8..region.bytes.start + 9
}

/// A journal published `Striped` costs its whole copy when one record's
/// hint and entry header are both damaged: the open refuses it. Three
/// replicas keep a shard that needs two clean copies of each position.
/// Once one replica holds that double fault, damage to another position
/// on a second replica would leave that position one clean copy: the
/// simulator must refuse it. With the hint striped by its position, the
/// simulator counted the double fault against that one position and let
/// the second damage land.
#[test]
fn a_double_fault_on_a_striped_record_costs_the_whole_copy() {
    runtime().block_on(async {
        let (mut sim, nodes, layouts) = three_striped_replicas().await;
        let first = sim.storage_provider(nodes[0]);
        let second = sim.storage_provider(nodes[1]);
        let zero = &layouts[0][0];
        assert!(
            first
                .corrupt_bytes(&zero.record.path, byte_of(&zero.record))
                .expect("corrupt")
        );
        assert!(
            first
                .corrupt_bytes(&zero.entry.path, byte_of(&zero.entry))
                .expect("corrupt")
        );
        let one = &layouts[1][1];
        assert!(
            !second
                .corrupt_bytes(&one.entry.path, byte_of(&one.entry))
                .expect("corrupt"),
            "the first copy is lost whole: position 1 has two clean copies left and cannot lose one"
        );
        let opened = run_on(&mut sim, nodes[0], |provider| async move {
            Journal::open(provider, DIR, JOURNAL, config()).await
        })
        .await;
        assert!(
            matches!(opened, Err(OpenError::DoubleFault { .. })),
            "the first copy is refused whole: {:?}",
            opened.map(|found| found.map(|(_, recovery)| recovery))
        );
        moonpool_sim::shard::clear_sink();
    });
}

/// The same double fault in the other order: damage to position 1 on the
/// second replica first, then to position 0's entry on the first. The
/// first replica's hint at 0 would now cost its whole copy while position
/// 1 has one clean copy left: the simulator refuses it.
#[test]
fn a_double_fault_landing_last_on_the_hint_is_refused_when_the_copy_is_needed() {
    runtime().block_on(async {
        let (sim, nodes, layouts) = three_striped_replicas().await;
        let first = sim.storage_provider(nodes[0]);
        let second = sim.storage_provider(nodes[1]);
        let one = &layouts[1][1];
        assert!(
            second
                .corrupt_bytes(&one.entry.path, byte_of(&one.entry))
                .expect("corrupt")
        );
        let zero = &layouts[0][0];
        assert!(
            first
                .corrupt_bytes(&zero.entry.path, byte_of(&zero.entry))
                .expect("corrupt"),
            "position 0 keeps two clean copies"
        );
        assert!(
            !first
                .corrupt_bytes(&zero.record.path, byte_of(&zero.record))
                .expect("corrupt"),
            "a double fault would cost the first copy, and position 1 needs it"
        );
        moonpool_sim::shard::clear_sink();
    });
}

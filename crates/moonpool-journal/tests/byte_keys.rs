//! A journal of byte keys on the simulator's storage: keys of every length
//! the format cares about (empty, prefixes, inline, in the key area, the
//! largest), clears with every kind of bound, a floor between prefix keys,
//! the stamp kept through reopen, merge and scrub, damage to a key's copy
//! in the key area, and a journal opened under the wrong key type.

use std::future::Future;
use std::ops::Bound;

use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_journal::{
    Batch, CommitError, ID_SIZE, INLINE_KEY, Id, Journal, JournalConfig, JournalId, Layout,
    MAX_KEY, OpenError, ReadError, Recovery, State,
};
use moonpool_sim::{SimStorageProvider, SimWorld, StorageConfiguration};

const DIR: &str = "wal";
const JOURNAL: JournalId = JournalId(0x000B_77E5);

type J = Journal<SimStorageProvider, Vec<u8>>;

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

fn config() -> JournalConfig {
    JournalConfig {
        shard: Some("journal".to_string()),
        ..JournalConfig::small()
    }
}

async fn run<F, Fut, T>(sim: &mut SimWorld, f: F) -> T
where
    F: FnOnce(SimStorageProvider) -> Fut,
    Fut: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let provider = sim.storage_provider("10.0.0.1".parse().expect("valid IP"));
    sim.drive(f(provider)).await
}

/// A key of `len` bytes that starts with `tag`.
fn key(tag: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|at| {
            if at == 0 {
                tag
            } else {
                u8::try_from(at % 251).unwrap_or(0)
            }
        })
        .collect()
}

/// The id of a put of `key` at `version`.
fn id(key: &[u8], version: u64) -> Id {
    let mut id = [0; ID_SIZE];
    let hash = key.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
    });
    id[..8].copy_from_slice(&hash.to_le_bytes());
    id[8..16].copy_from_slice(&version.to_le_bytes());
    id
}

/// A stamp the journal must keep as given: zero, the largest, falling.
fn stamp(key: &[u8], version: u64) -> u64 {
    match key.len() % 3 {
        0 => 0,
        1 => u64::MAX,
        _ => u64::MAX - version,
    }
}

fn payload(key: &[u8], version: u64) -> Vec<u8> {
    let mut payload = key.to_vec();
    payload.extend_from_slice(&version.to_le_bytes());
    payload
}

async fn create(sim: &mut SimWorld) -> J {
    run(sim, |provider| async move {
        Journal::<_, Vec<u8>>::create(provider, DIR, JOURNAL, config(), b"m").await
    })
    .await
    .expect("create")
}

async fn reopen(sim: &mut SimWorld) -> Result<(J, Recovery<Vec<u8>>), OpenError> {
    run(sim, |provider| async move {
        Journal::<_, Vec<u8>>::open(provider, DIR, JOURNAL, config()).await
    })
    .await
    .map(|found| found.expect("a journal is there"))
}

async fn commit(
    sim: &mut SimWorld,
    mut journal: J,
    batch: Batch<Vec<u8>>,
) -> Result<J, CommitError<Vec<u8>>> {
    run(sim, move |_| async move {
        journal.commit(batch).await.map(|()| journal)
    })
    .await
}

/// Commit one batch of puts of `keys` at `version`.
async fn put(sim: &mut SimWorld, journal: J, keys: &[Vec<u8>], version: u64) -> J {
    let mut batch = Batch::new();
    for key in keys {
        batch.put(
            key.clone(),
            stamp(key, version),
            id(key, version),
            payload(key, version),
        );
    }
    commit(sim, journal, batch).await.expect("commit")
}

/// Every live key reads its value at `version`, with its stamp and id.
async fn check(sim: &mut SimWorld, mut journal: J, keys: &[Vec<u8>], version: u64) -> J {
    let keys = keys.to_vec();
    run(sim, move |_| async move {
        for key in &keys {
            let entry = journal.read(key.clone()).await.expect("live");
            assert_eq!(&entry.key, key);
            assert_eq!(entry.id, id(key, version), "key of {} bytes", key.len());
            assert_eq!(entry.stamp, stamp(key, version));
            assert_eq!(entry.payload, payload(key, version));
            assert_eq!(journal.state(key), State::Live);
            let layout = journal.layout(key).await.expect("read").expect("live");
            assert_eq!(layout.id, id(key, version));
        }
        journal
    })
    .await
}

/// Where the live `key` is on the disk.
async fn layout(sim: &mut SimWorld, journal: &mut J, key: Vec<u8>) -> Layout {
    sim.drive(journal.layout(key))
        .await
        .expect("the journal knows its places")
        .expect("live")
}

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

/// Keys of every length the format cares about, prefixes of each other
/// among them.
fn every_length() -> Vec<Vec<u8>> {
    vec![
        Vec::new(),
        b"a".to_vec(),
        b"ab".to_vec(),
        key(b'c', INLINE_KEY),
        key(b'c', INLINE_KEY + 1),
        key(b'd', 700),
        key(b'e', MAX_KEY),
    ]
}

#[test]
fn keys_of_every_length_survive_reopen_in_byte_order() {
    runtime().block_on(async {
        let mut sim = sim(1);
        let keys = every_length();
        let mut journal = create(&mut sim).await;
        journal = put(&mut sim, journal, &keys, 1).await;
        // Long keys only, many in one batch: its key area spans blocks.
        let wide: Vec<Vec<u8>> = (0..12).map(|i| key(b'f' + i, 900)).collect();
        journal = put(&mut sim, journal, &wide, 2).await;
        let layout = layout(&mut sim, &mut journal, wide[11].clone()).await;
        assert!(layout.key.expect("a long key").bytes.start >= 4096);
        drop(journal);
        let mut all: Vec<Vec<u8>> = keys.iter().chain(&wide).cloned().collect();
        all.sort();
        // The first open reads the hint file whole, and seals the pair. The
        // second one reads it in windows.
        for _ in 0..2 {
            let (journal, recovery) = reopen(&mut sim).await.expect("open");
            assert_eq!(recovery.rebuilt, 0);
            let journal = check(&mut sim, journal, &keys, 1).await;
            let journal = check(&mut sim, journal, &wide, 2).await;
            assert!(journal.keys().map(|(k, _)| k).eq(all.iter().cloned()));
        }
    });
}

#[test]
fn clears_take_every_bound_and_floors_sit_between_prefix_keys() {
    runtime().block_on(async {
        let mut sim = sim(2);
        let keys: Vec<Vec<u8>> = [&b""[..], b"a", b"ab", b"abc", b"b", b"ba", b"c"]
            .iter()
            .map(|k| k.to_vec())
            .collect();
        let mut journal = create(&mut sim).await;
        journal = put(&mut sim, journal, &keys, 1).await;
        let mut batch = Batch::new();
        // ("ab", "b"]: abc and b go, ab and ba stay.
        batch.clear(
            (
                Bound::Excluded(b"ab".to_vec()),
                Bound::Included(b"b".to_vec()),
            ),
            9,
        );
        // ["c", ..): c goes.
        batch.clear(b"c".to_vec().., 9);
        // An empty range: nothing.
        batch.clear(b"x".to_vec()..b"x".to_vec(), 9);
        journal = commit(&mut sim, journal, batch).await.expect("clears");
        let mut floor = Batch::new();
        // Between "" and "a": only the empty key goes.
        floor.truncate_prefix(vec![0]);
        journal = commit(&mut sim, journal, floor).await.expect("floor");
        drop(journal);
        let (journal, _) = reopen(&mut sim).await.expect("open");
        assert_eq!(journal.floor(), &vec![0]);
        let live: Vec<Vec<u8>> = journal.keys().map(|(k, _)| k).collect();
        assert_eq!(live, vec![b"a".to_vec(), b"ab".to_vec(), b"ba".to_vec()]);
        let journal = check(&mut sim, journal, &live, 1).await;
        // Below the floor and too long: refused before any write.
        let mut below = Batch::new();
        below.put(Vec::new(), 0, id(b"", 3), b"x".to_vec());
        let Err(CommitError::BelowFloor { key, floor }) = commit(&mut sim, journal, below).await
        else {
            panic!("a put below the floor is refused");
        };
        assert!(key.is_empty() && floor == vec![0]);
        let (journal, _) = reopen(&mut sim).await.expect("open");
        let mut long = Batch::new();
        long.put(key_of_len(MAX_KEY + 1), 0, id(b"", 3), b"x".to_vec());
        assert!(matches!(
            commit(&mut sim, journal, long).await,
            Err(CommitError::KeyTooLarge { len }) if len == MAX_KEY + 1
        ));
    });
}

fn key_of_len(len: usize) -> Vec<u8> {
    vec![b'k'; len]
}

#[test]
fn merge_and_scrub_keep_long_keys_and_their_stamps() {
    runtime().block_on(async {
        let mut sim = sim(3);
        let keys = every_length();
        let mut journal = create(&mut sim).await;
        // Several pairs: each version rolls over the small pairs.
        for version in 1..=40 {
            journal = put(&mut sim, journal, &keys, version).await;
        }
        let pairs = journal.pairs().len();
        assert!(pairs > 2, "{pairs} pairs");
        let journal = run(&mut sim, move |_| async move {
            loop {
                let merge = journal_merge(&mut journal).await;
                if merge.done {
                    return journal;
                }
            }
        })
        .await;
        let journal = check(&mut sim, journal, &keys, 40).await;
        let journal = run(&mut sim, move |_| async move {
            let mut journal = journal;
            loop {
                let scrub = journal.scrub(1 << 20).await.expect("scrub");
                assert_eq!(scrub.damaged, Vec::new());
                if scrub.pass_done {
                    return journal;
                }
            }
        })
        .await;
        drop(journal);
        let (journal, _) = reopen(&mut sim).await.expect("open");
        check(&mut sim, journal, &keys, 40).await;
    });
}

/// The hint records a merge of 1,000 keys of `len` bytes reads, in calls of
/// a small budget, until the pair that held them is gone. Between two calls
/// one key is written again and one is cleared.
async fn hints_read_by_a_merge(len: usize) -> u64 {
    let name = move |n: u64| format!("{n:0len$}").into_bytes();
    let mut sim = sim(9);
    let journal = run(&mut sim, |provider| async move {
        Journal::<_, Vec<u8>>::create(provider, DIR, JOURNAL, JournalConfig::default(), b"m").await
    })
    .await
    .expect("create");
    let keys: Vec<Vec<u8>> = (0..1_000).map(name).collect();
    drop(put(&mut sim, journal, &keys, 1).await);
    // The open starts a new pair: the one with the keys is an input now.
    let (mut journal, _) = reopen(&mut sim).await.expect("open");
    let old = journal.pairs()[0];
    let (mut hints, mut calls) = (0, 0);
    while journal.pairs()[0] == old {
        let (back, merge) = run(&mut sim, move |_| async move {
            let merge = journal.merge(8 << 10).await.expect("merge");
            (journal, merge)
        })
        .await;
        journal = back;
        assert_eq!(merge.damaged, Vec::new());
        hints += merge.hints_read;
        calls += 1;
        assert!(calls < 1_000, "the merge never ends");
        if calls == 2 {
            journal = put(&mut sim, journal, &[name(700)], 2).await;
            let mut clear = Batch::new();
            clear.clear(name(800)..=name(800), 2);
            journal = commit(&mut sim, journal, clear).await.expect("clear");
        }
    }
    assert!(calls > 10, "{calls} calls show no cursor");
    assert_eq!(journal.keys().count(), 999);
    let journal = check(&mut sim, journal, &[name(700)], 2).await;
    let others: Vec<Vec<u8>> = keys
        .into_iter()
        .filter(|key| ![name(700), name(800)].contains(key))
        .collect();
    check(&mut sim, journal, &others, 1).await;
    hints
}

/// A merge reads the long keys of a stretch together with its hint records:
/// they cost about the hint reads of short ones.
#[test]
fn a_merge_reads_the_long_keys_of_a_stretch_with_its_hints() {
    runtime().block_on(async {
        let short = hints_read_by_a_merge(50).await;
        let long = hints_read_by_a_merge(60).await;
        assert!(
            long <= 2 * short,
            "{long} hint records, {short} for short keys"
        );
    });
}

async fn journal_merge(journal: &mut J) -> moonpool_journal::Merge<Vec<u8>> {
    journal.merge(u64::MAX).await.expect("merge")
}

#[test]
fn a_damaged_key_area_is_written_back_from_the_entry_by_an_open_and_by_a_scrub() {
    runtime().block_on(async {
        let mut sim = sim(4);
        let long = key(b'q', 300);
        let mut journal = create(&mut sim).await;
        journal = put(&mut sim, journal, &[long.clone(), b"s".to_vec()], 1).await;
        // A later batch: the damaged one is not the last.
        journal = put(&mut sim, journal, &[b"t".to_vec()], 1).await;
        let area = layout(&mut sim, &mut journal, long.clone())
            .await
            .key
            .expect("long");
        drop(journal);
        flip(&mut sim, area.path.clone(), area.bytes.start + 7).await;
        let (journal, recovery) = reopen(&mut sim).await.expect("one fault never refuses");
        assert_eq!(recovery.rebuilt, 1);
        assert!(recovery.hints_rewritten, "{recovery:?}");
        drop(journal);
        let (journal, recovery) = reopen(&mut sim).await.expect("open");
        assert_eq!(recovery.rebuilt, 0, "the open wrote the key area again");
        let journal = check(&mut sim, journal, std::slice::from_ref(&long), 1).await;
        // The same damage while the journal runs.
        flip(&mut sim, area.path.clone(), area.bytes.start + 7).await;
        let journal = run(&mut sim, move |_| async move {
            let mut journal = journal;
            let mut repaired = 0;
            loop {
                let scrub = journal.scrub(1 << 20).await.expect("scrub");
                repaired += scrub.hints_repaired;
                if scrub.pass_done {
                    assert_eq!(repaired, 1);
                    return journal;
                }
            }
        })
        .await;
        drop(journal);
        let (journal, recovery) = reopen(&mut sim).await.expect("open");
        assert_eq!(recovery.rebuilt, 0, "the scrub wrote the key area again");
        check(&mut sim, journal, &[long], 1).await;
    });
}

#[test]
fn a_scrub_repairs_both_the_hint_and_the_key_area_of_a_long_key() {
    runtime().block_on(async {
        let mut sim = sim(9);
        let long = key(b'q', 300);
        let mut journal = create(&mut sim).await;
        journal = put(&mut sim, journal, &[long.clone(), b"s".to_vec()], 1).await;
        journal = put(&mut sim, journal, &[b"t".to_vec()], 1).await;
        let layout = layout(&mut sim, &mut journal, long.clone()).await;
        let area = layout.key.expect("long");
        // The hint record and the key area copy: only the entry holds the
        // key now.
        flip(
            &mut sim,
            layout.record.path.clone(),
            layout.record.bytes.start + 3,
        )
        .await;
        flip(&mut sim, area.path.clone(), area.bytes.start + 7).await;
        let journal = check(&mut sim, journal, std::slice::from_ref(&long), 1).await;
        let journal = run(&mut sim, move |_| async move {
            let mut journal = journal;
            let (mut repaired, mut unrepaired) = (0, 0);
            loop {
                let scrub = journal.scrub(1 << 20).await.expect("scrub");
                repaired += scrub.hints_repaired;
                unrepaired += scrub.hints_unrepaired;
                if scrub.pass_done {
                    assert_eq!((repaired, unrepaired), (1, 0));
                    return journal;
                }
            }
        })
        .await;
        drop(journal);
        let (journal, recovery) = reopen(&mut sim).await.expect("open");
        assert_eq!(
            recovery.rebuilt, 0,
            "one pass wrote the hint and the key area again"
        );
        check(&mut sim, journal, &[long], 1).await;
    });
}

/// The zeros after the last long key of a batch rot: a scrub writes the
/// block again, as it does for the zeros after the last hint record.
#[test]
fn a_scrub_repairs_the_padding_of_the_key_area() {
    runtime().block_on(async {
        let mut sim = sim(12);
        let long = key(b'q', 100);
        let mut journal = create(&mut sim).await;
        // A short key last: the last long key owns the padding.
        journal = put(&mut sim, journal, &[long.clone(), b"s".to_vec()], 1).await;
        journal = put(&mut sim, journal, &[b"t".to_vec()], 1).await;
        let layout = layout(&mut sim, &mut journal, long.clone()).await;
        let area = layout.key.expect("long");
        flip(&mut sim, area.path.clone(), area.bytes.end + 1000).await;
        let journal = run(&mut sim, move |_| async move {
            let mut journal = journal;
            for expected in [1, 0] {
                let scrub = journal.scrub(u64::MAX).await.expect("scrub");
                assert!(scrub.pass_done, "{scrub:?}");
                assert_eq!(scrub.padding_repaired, expected, "{scrub:?}");
                assert_eq!((scrub.stale, scrub.hints_repaired), (0, 0), "{scrub:?}");
            }
            journal
        })
        .await;
        check(&mut sim, journal, &[long], 1).await;
    });
}

#[test]
fn a_long_key_lost_in_both_copies_refuses_to_open() {
    runtime().block_on(async {
        let mut sim = sim(5);
        let long = key(b'q', 300);
        let mut journal = create(&mut sim).await;
        journal = put(&mut sim, journal, std::slice::from_ref(&long), 1).await;
        journal = put(&mut sim, journal, &[b"t".to_vec()], 1).await;
        let layout = layout(&mut sim, &mut journal, long).await;
        let area = layout.key.expect("long");
        drop(journal);
        flip(&mut sim, area.path.clone(), area.bytes.start + 7).await;
        // The entry's copy of the key, after its 72-byte header.
        flip(
            &mut sim,
            layout.entry.path.clone(),
            layout.entry.bytes.start + 80,
        )
        .await;
        let error = reopen(&mut sim).await.expect_err("both copies lost");
        assert!(error.is_evidence(), "{error:?}");
    });
}

#[test]
fn damage_reports_the_key_and_its_stamp() {
    runtime().block_on(async {
        let mut sim = sim(6);
        let long = key(b'q', 300);
        let mut journal = create(&mut sim).await;
        // The last batch: the open reads its entries and finds the damage.
        journal = put(&mut sim, journal, std::slice::from_ref(&long), 5).await;
        let entry = layout(&mut sim, &mut journal, long.clone()).await.entry;
        drop(journal);
        // The payload's last byte: header and key stay whole.
        flip(&mut sim, entry.path.clone(), entry.bytes.end - 1).await;
        let (mut journal, recovery) = reopen(&mut sim).await.expect("open");
        assert_eq!(recovery.corrupt, vec![(long.clone(), id(&long, 5))]);
        let want = long.clone();
        run(&mut sim, move |_| async move {
            assert!(matches!(
                journal.state(&want),
                State::Corrupt { stamp: s, .. } if s == stamp(&want, 5)
            ));
            let answer = journal.read(want.clone()).await;
            assert!(matches!(
                answer,
                Err(ReadError::Damaged { key, stamp: s, .. }) if key == want && s == stamp(&want, 5)
            ));
        })
        .await;
    });
}

#[test]
fn a_journal_opened_under_another_key_type_is_refused() {
    runtime().block_on(async {
        let mut sim = sim(7);
        let mut journal = create(&mut sim).await;
        journal = put(&mut sim, journal, &[b"abc".to_vec()], 1).await;
        drop(journal);
        let answer = run(&mut sim, |provider| async move {
            Journal::<_, u64>::open(provider, DIR, JOURNAL, config())
                .await
                .map(|found| found.is_some())
        })
        .await;
        // The floor of a new byte journal is the empty key: no u64.
        assert!(
            matches!(answer, Err(OpenError::WrongKeyType { len: 0, .. })),
            "{answer:?}"
        );
        // The byte journal is untouched. Under a floor of 8 bytes, which a
        // u64 can read, the key of 3 bytes is what gives it away.
        let (mut journal, _) = reopen(&mut sim).await.expect("open");
        journal = check(&mut sim, journal, &[b"abc".to_vec()], 1).await;
        let mut floor = Batch::new();
        floor.truncate_prefix(b"aaaaaaaa".to_vec());
        journal = commit(&mut sim, journal, floor).await.expect("floor");
        drop(journal);
        let answer = run(&mut sim, |provider| async move {
            Journal::<_, u64>::open(provider, DIR, JOURNAL, config())
                .await
                .map(|found| found.is_some())
        })
        .await;
        assert!(
            matches!(answer, Err(OpenError::WrongKeyType { len: 3, .. })),
            "{answer:?}"
        );
        let (journal, _) = reopen(&mut sim).await.expect("open");
        check(&mut sim, journal, &[b"abc".to_vec()], 1).await;
    });
}

/// Merges of one live key of `len` bytes whose entry is damaged, on a disk
/// where one read in ten gives the bytes of another place: how many found
/// both copies damaged.
async fn two_faults_seen(len: usize) -> usize {
    let mut refused = 0;
    for seed in 0..150 {
        let mut sim = sim(seed);
        let key = key(b'k', len);
        let journal = create(&mut sim).await;
        drop(put(&mut sim, journal, std::slice::from_ref(&key), 1).await);
        let (mut journal, _) = reopen(&mut sim).await.expect("reopen");
        let entry = layout(&mut sim, &mut journal, key).await.entry;
        flip(&mut sim, entry.path, entry.bytes.start + 30).await;
        let mut disk = StorageConfiguration::fast_local();
        disk.misdirect_read_probability = 0.1;
        sim.set_storage_config(disk);
        match run(
            &mut sim,
            move |_| async move { journal.merge(1 << 20).await },
        )
        .await
        {
            Ok(merge) => assert_eq!(merge.damaged.len(), 1, "seed {seed}"),
            Err(CommitError::DoubleFault { .. }) => refused += 1,
            Err(error) => panic!("seed {seed}: {error}"),
        }
    }
    refused
}

/// A read can give wrong bytes once. The merge reads the hint records and the
/// key area again before it takes a write for lost, so it refuses about one
/// time in a hundred here, not one in ten.
#[test]
fn a_wrong_read_of_a_hint_is_read_again() {
    runtime().block_on(async {
        for len in [8, 200] {
            let refused = two_faults_seen(len).await;
            assert!(refused <= 7, "{refused} of 150, keys of {len} bytes");
        }
    });
}

async fn open_with(sim: &mut SimWorld, config: JournalConfig) -> J {
    run(sim, move |provider| async move {
        Journal::open(provider, DIR, JOURNAL, config).await
    })
    .await
    .expect("one fault never refuses")
    .expect("a journal")
    .0
}

/// A clear holds two keys, so a lost one can take the room of two longest
/// keys before the next key.
#[test]
fn a_merge_finds_a_long_key_after_a_lost_clear_with_long_bounds() {
    runtime().block_on(async {
        for (start, end) in [(57, 57), (MAX_KEY, 1), (MAX_KEY, 100), (MAX_KEY, MAX_KEY)] {
            let mut sim = sim(1);
            let mut config = config();
            config.stretch = 1 << 20;
            drop(create(&mut sim).await);
            let mut journal = open_with(&mut sim, config.clone()).await;
            let mut batch = Batch::new();
            batch.clear(vec![1; start]..=vec![2; end], 1);
            let live = key(3, 200);
            batch.put(live.clone(), 1, id(&live, 1), vec![7; 40]);
            journal = commit(&mut sim, journal, batch).await.expect("commit");
            drop(journal);
            let mut journal = open_with(&mut sim, config).await;
            let at = layout(&mut sim, &mut journal, live.clone()).await;
            let clear = (72 + start + end).next_multiple_of(8) as u64;
            flip(&mut sim, at.record.path, at.record.bytes.start - 100).await;
            flip(
                &mut sim,
                at.entry.path.clone(),
                at.entry.bytes.start - clear + 30,
            )
            .await;
            flip(&mut sim, at.entry.path, at.entry.bytes.start + 30).await;
            let merge = run(
                &mut sim,
                move |_| async move { journal.merge(1 << 20).await },
            )
            .await
            .unwrap_or_else(|error| panic!("{start} {end}: {error}"));
            let found: Vec<Vec<u8>> = merge.damaged.into_iter().map(|(key, _)| key).collect();
            assert_eq!(found, [live], "{start} {end}");
        }
    });
}

/// The bytes before a live key can have the CRC of that key.
#[test]
fn a_merge_tells_two_keys_with_one_crc_apart() {
    runtime().block_on(async {
        for entry_lost in [false, true] {
            let mut sim = sim(1);
            let mut config = config();
            config.stretch = 1 << 20;
            drop(create(&mut sim).await);
            let mut journal = open_with(&mut sim, config.clone()).await;
            let live = key(3, 200);
            // A multiple of the polynomial of CRC32C changes no CRC.
            let mut dead = live.clone();
            let multiple = 1 | 0x82F6_3B78_u64 << 1;
            for (byte, change) in dead.iter_mut().zip(multiple.to_le_bytes()) {
                *byte ^= change;
            }
            assert_eq!(crc32c::crc32c(&live), crc32c::crc32c(&dead));
            journal = put(&mut sim, journal, &[dead.clone(), live.clone()], 1).await;
            drop(journal);
            let mut journal = open_with(&mut sim, config).await;
            let lost = layout(&mut sim, &mut journal, dead.clone()).await;
            let at = layout(&mut sim, &mut journal, live.clone()).await;
            assert!(lost.entry.bytes.start < at.entry.bytes.start);
            journal = put(&mut sim, journal, &[dead], 2).await;
            let mut spots = vec![lost.record, lost.entry];
            spots.extend(entry_lost.then_some(at.entry));
            for region in spots {
                flip(&mut sim, region.path, region.bytes.start + 30).await;
            }
            let merge = run(
                &mut sim,
                move |_| async move { journal.merge(1 << 20).await },
            )
            .await
            .unwrap_or_else(|error| panic!("{entry_lost}: {error}"));
            assert_eq!(merge.damaged.len(), usize::from(entry_lost));
        }
    });
}

/// Two dead writes lost a copy of their key and their entry, and both keys lie
/// in a later batch again. That copy does not change what the merge knows of
/// the live key after them.
#[test]
fn a_merge_finds_a_live_key_when_a_later_batch_repeats_the_lost_ones() {
    runtime().block_on(async {
        let mut sim = sim(7);
        let mut config = config();
        config.stretch = 1 << 20;
        let keys: Vec<Vec<u8>> = (0..20).map(|tag| key(tag, 100)).collect();
        let mut journal = create(&mut sim).await;
        journal = put(&mut sim, journal, &keys, 1).await;
        let first = layout(&mut sim, &mut journal, keys[0].clone()).await;
        let dead = layout(&mut sim, &mut journal, keys[15].clone()).await;
        let live = layout(&mut sim, &mut journal, keys[16].clone()).await;
        journal = put(&mut sim, journal, &keys[..16], 2).await;
        drop(journal);
        let mut journal = open_with(&mut sim, config).await;
        let dead_key = dead.key.expect("a long key");
        for region in [first.record, first.entry, dead_key, dead.entry, live.entry] {
            flip(&mut sim, region.path, region.bytes.start + 30).await;
        }
        let merge = run(
            &mut sim,
            move |_| async move { journal.merge(1 << 20).await },
        );
        let merge = merge.await.expect("each live write has a copy");
        assert_eq!((merge.copied, merge.damaged.len()), (19, 1));
    });
}

/// An entry of a later batch lies over a live one, after a lost write. The
/// hint record of the live one still names it.
#[test]
fn a_merge_names_a_live_write_under_an_entry_in_the_wrong_place() {
    runtime().block_on(async {
        for len in [8, 200] {
            let mut sim = sim(8);
            let mut config = config();
            config.stretch = 1 << 20;
            let keys: Vec<Vec<u8>> = (0..4).map(|tag| key(tag, len)).collect();
            let mut journal = create(&mut sim).await;
            for key in &keys {
                journal = put(&mut sim, journal, std::slice::from_ref(key), 1).await;
            }
            drop(journal);
            let mut journal = open_with(&mut sim, config).await;
            let lost = layout(&mut sim, &mut journal, keys[0].clone()).await;
            let over = layout(&mut sim, &mut journal, keys[1].clone()).await.entry;
            let from = layout(&mut sim, &mut journal, keys[2].clone()).await.entry;
            let mut journal = put(&mut sim, journal, &keys[..1], 2).await;
            for region in [lost.record, lost.entry] {
                flip(&mut sim, region.path, region.bytes.start + 30).await;
            }
            run(&mut sim, move |provider| async move {
                let file = provider.open(&from.path, OpenOptions::read_write()).await?;
                let mut block = vec![0; 4096];
                file.read_at(from.bytes.start, &mut block).await?;
                file.write_at(over.bytes.start, &block).await?;
                file.sync_all().await
            })
            .await
            .expect("copy a block");
            let merge = run(
                &mut sim,
                move |_| async move { journal.merge(1 << 20).await },
            );
            let merge = merge.await.expect("each live write has a copy");
            let damaged: Vec<_> = merge.damaged.into_iter().map(|(key, _)| key).collect();
            assert_eq!(damaged, [keys[1].clone()]);
        }
    });
}

/// A dead write lost both copies, and a live one after it one copy: its hint
/// record, its key in the key area, or its entry. The merge finds it, in the
/// batch of the lost write and in the next ones.
#[test]
fn a_merge_finds_long_keys_after_a_lost_write() {
    runtime().block_on(async {
        for len in [8, 200] {
            for (seed, damaged) in [(1, "record"), (2, "key"), (3, "entry")] {
                let mut sim = sim(seed);
                let mut config = config();
                config.stretch = 1 << 20;
                drop(create(&mut sim).await);
                let mut journal = open_with(&mut sim, config.clone()).await;
                let keys: Vec<Vec<u8>> = (0..9).map(|tag| key(tag, len)).collect();
                for batch in keys.chunks(3) {
                    journal = put(&mut sim, journal, batch, 1).await;
                }
                drop(journal);
                let mut journal = open_with(&mut sim, config).await;
                let lost = layout(&mut sim, &mut journal, keys[0].clone()).await;
                let mut spots = vec![lost.record, lost.entry];
                for live in [1, 2, 4, 6] {
                    let at = layout(&mut sim, &mut journal, keys[live].clone()).await;
                    spots.push(match damaged {
                        "record" => at.record,
                        "key" => at.key.unwrap_or(at.record),
                        _ => at.entry,
                    });
                }
                journal = put(&mut sim, journal, &keys[..1], 2).await;
                for region in spots {
                    flip(&mut sim, region.path, region.bytes.start + 30).await;
                }
                let merge = run(
                    &mut sim,
                    move |_| async move { journal.merge(1 << 20).await },
                )
                .await
                .unwrap_or_else(|error| panic!("{len} {damaged}: {error}"));
                let found: Vec<Vec<u8>> = merge.damaged.into_iter().map(|(key, _)| key).collect();
                let wanted = if damaged == "entry" { 4 } else { 0 };
                assert_eq!(found.len(), wanted, "{len} {damaged}");
                assert_eq!(merge.copied, 8 - u32::try_from(wanted).expect("small"));
            }
        }
    });
}

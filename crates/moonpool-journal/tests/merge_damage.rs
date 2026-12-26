//! Merges of random journals whose files were damaged at random while the
//! journal ran, dead writes and live ones, with blocks written to wrong
//! places. The judge compares the bytes of each write before and after the
//! damage, so it knows which live writes still have a copy.
//!
//! `MERGE_DAMAGE_SEEDS=20000 cargo nextest run --release -p moonpool-journal
//! --test merge_damage` runs more journals. Do it after a change of how a
//! merge names its writes.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::ops::RangeInclusive;

use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_journal::{
    Batch, CommitError, ID_SIZE, INLINE_KEY, Id, Journal, JournalConfig, JournalId, Layout,
    MAX_KEY, Region,
};
use moonpool_sim::{SimStorageProvider, SimWorld, StorageConfiguration};

const DIR: &str = "wal";
const JOURNAL: JournalId = JournalId(0x000B_77E5);
const BLOCK: usize = 4096;
/// The bytes of an entry's header.
const ENTRY_HEADER: u64 = 72;
/// The bytes of a hint record.
const RECORD: u64 = 128;
/// The keys of a journal, by their first byte.
const KEYS: u64 = 150;

type J = Journal<SimStorageProvider, Vec<u8>>;
type Key = Vec<u8>;
/// The bytes of each file, by path.
type Files = BTreeMap<String, Vec<u8>>;

/// A small random generator, for the shape of a case.
struct Draw(u64);

impl Draw {
    fn new(seed: u64) -> Self {
        let mut draw = Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for _ in 0..5 {
            draw.below(2);
        }
        draw
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % limit
    }

    fn index(&mut self, len: usize) -> usize {
        usize_of(self.below(len as u64))
    }

    fn one_in(&mut self, odds: u64) -> bool {
        self.below(odds) == 0
    }

    fn of<T: Copy>(&mut self, choices: &[T]) -> T {
        choices[self.index(choices.len())]
    }
}

fn usize_of(n: u64) -> usize {
    usize::try_from(n).expect("small")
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

async fn open(sim: &mut SimWorld, config: &JournalConfig) -> J {
    let config = config.clone();
    run(sim, move |provider| async move {
        Journal::open(provider, DIR, JOURNAL, config).await
    })
    .await
    .expect("open")
    .expect("a journal is there")
    .0
}

async fn layout(sim: &mut SimWorld, journal: &mut J, key: &Key) -> Layout {
    let at = sim.drive(journal.layout(key)).await;
    at.expect("layout").expect("the key is live")
}

async fn file_bytes(sim: &mut SimWorld, path: &str) -> Vec<u8> {
    let path = path.to_string();
    run(sim, move |provider| async move {
        let file = provider.open(&path, OpenOptions::read_write()).await?;
        let mut bytes = vec![0; usize_of(file.size().await?)];
        let mut at = 0;
        while at < bytes.len() {
            at += file.read_at(at as u64, &mut bytes[at..]).await?;
        }
        Ok::<_, std::io::Error>(bytes)
    })
    .await
    .expect("read a file")
}

async fn set_file(sim: &mut SimWorld, path: &str, bytes: Vec<u8>) {
    let path = path.to_string();
    run(sim, move |provider| async move {
        let file = provider.open(&path, OpenOptions::read_write()).await?;
        let mut at = 0;
        while at < bytes.len() {
            at += file.write_at(at as u64, &bytes[at..]).await?;
        }
        file.sync_all().await
    })
    .await
    .expect("write a file");
}

fn key(tag: u64, len: usize) -> Key {
    let mut key: Key = (0..=250).cycle().take(len).collect();
    key[0] = u8::try_from(tag).expect("small");
    key
}

fn id(key: &Key, version: u64) -> Id {
    let mut id = [0; ID_SIZE];
    id[0] = key[0];
    id[8..16].copy_from_slice(&version.to_le_bytes());
    id
}

fn payload(key: &Key, version: u64, len: usize) -> Vec<u8> {
    let mut payload = vec![key[0]];
    payload.extend_from_slice(&version.to_le_bytes());
    payload.resize(payload.len() + len, 7);
    payload
}

/// A clear of `key` and of no other key of a journal, with bounds up to the
/// longest: a clear holds both, so it takes the most room of all writes.
fn clear_range(key: &Key, draw: &mut Draw) -> RangeInclusive<Key> {
    let (mut start, mut end) = (key.clone(), key.clone());
    let longest = draw.of(&[0, 100, MAX_KEY]);
    if longest > 0 && key[0] > 0 {
        start = vec![255; 1 + draw.index(longest)];
        start[0] = key[0] - 1;
    }
    end.resize(key.len().max(longest), 255);
    start..=end
}

/// Where a write with `key_len` bytes of keys and no payload is, just before
/// the one at `next` in the same batch, with no long key of another write
/// between.
fn layout_before(next: &Layout, key_len: usize) -> Layout {
    let before = |region: &Region, len: u64| Region {
        path: region.path.clone(),
        bytes: region.bytes.start - len..region.bytes.start,
    };
    let len = key_len as u64;
    let footprint = (ENTRY_HEADER + len).next_multiple_of(8);
    let mut entry = before(&next.entry, footprint);
    entry.bytes.end = entry.bytes.start + ENTRY_HEADER + len;
    Layout {
        id: next.id,
        record: before(&next.record, RECORD),
        // With no long key in `next`, the test does not know where it is.
        key: next
            .key
            .as_ref()
            .filter(|_| key_len > INLINE_KEY)
            .map(|key| before(key, len)),
        entry,
    }
}

/// A journal, every write of it that a file still holds, and what is live.
struct Case {
    journal: J,
    config: JournalConfig,
    live: BTreeMap<Key, Vec<u8>>,
    writes: Vec<(Key, Layout)>,
}

/// Batches of one write or many, keys inside the hint record or in the key
/// area, clears and a floor, and an open at the end or none.
async fn build(sim: &mut SimWorld, draw: &mut Draw) -> Case {
    let config = JournalConfig {
        shard: Some("journal".to_string()),
        stretch: draw.of(&[1, 4 << 10, 10_000, 32 << 10, 1 << 20]),
        max_file_size: draw.of(&[32 << 10, 256 << 10, 4 << 20]),
        ..JournalConfig::small()
    };
    let with = config.clone();
    let mut journal = run(sim, move |provider| async move {
        Journal::create(provider, DIR, JOURNAL, with, b"").await
    })
    .await
    .expect("create");
    let lens: &[usize] = draw.of(&[
        &[1, 8, 56, 57, 200, 900][..],
        &[57, 58, 200],
        &[8],
        &[60, 60, 1000],
    ]);
    let counts: &[u64] = draw.of(&[&[1, 1, 2, 5][..], &[1, 3, 31, 32, 33, 64, 97, 140]]);
    let pool: Vec<Key> = (0..KEYS).map(|tag| key(tag, draw.of(lens))).collect();
    let mut live = BTreeMap::new();
    let mut writes = Vec::new();
    let mut floor = Vec::new();
    for version in 1..=3 + draw.below(10) {
        let mut batch = Batch::new();
        let mut bounds = None;
        if draw.one_in(4) {
            let range = clear_range(&pool[draw.index(pool.len())], draw);
            if *range.start() >= floor {
                batch.clear(range.clone(), version);
                live.retain(|key, _| !range.contains(key));
                bounds = Some([range.start().as_slice(), range.end()].concat());
            }
        }
        if draw.one_in(12) {
            bounds = None;
            floor = vec![20];
            batch.truncate_prefix(floor.clone());
            live.retain(|key, _| *key >= floor);
        }
        let (count, first) = (draw.of(counts), draw.below(KEYS));
        let most = draw.of(&[0, 10, 10, 300, 5000]);
        let mut puts = Vec::new();
        for at in 0..count {
            let key = &pool[usize_of((first + at * 7) % KEYS)];
            if *key >= floor {
                let bytes = payload(key, version, draw.index(most + 1));
                batch.put(key.clone(), version, id(key, version), bytes.clone());
                puts.push((key.clone(), bytes));
            }
        }
        if batch.is_empty() {
            continue;
        }
        journal = run(sim, move |_| async move {
            journal.commit(batch).await.map(|()| journal)
        })
        .await
        .expect("commit");
        for (key, bytes) in puts {
            let at = layout(sim, &mut journal, &key).await;
            if let Some(bounds) = bounds.take() {
                let clear = layout_before(&at, bounds.len());
                let data = file_bytes(sim, &clear.entry.path).await;
                let from = usize_of(clear.entry.bytes.start + ENTRY_HEADER);
                assert_eq!(
                    data[from..from + bounds.len()],
                    bounds,
                    "the clear is there"
                );
                writes.push((bounds, clear));
            }
            writes.push((key.clone(), at));
            live.insert(key, bytes);
        }
    }
    if !draw.one_in(4) {
        drop(journal);
        journal = open(sim, &config).await;
    }
    // Only a closed pair is merged, and its files do not change any more.
    let mut closed = journal.pairs();
    closed.pop();
    writes.retain(|(_, at)| {
        let in_pair = |pair: &u64| at.entry.path.ends_with(&format!("{pair:020}.data"));
        closed.iter().any(in_pair)
    });
    Case {
        journal,
        config,
        live,
        writes,
    }
}

/// Copy blocks of `files` to wrong places and flip bits of the parts of some
/// writes. With `spare`, a block does not land on a live write, so the live
/// writes lose less.
fn damage(files: &Files, case: &Case, live_at: &BTreeMap<Key, Layout>, draw: &mut Draw) -> Files {
    let mut now = files.clone();
    let spare = !draw.one_in(4);
    let is_live = |(key, at): &&(Key, Layout)| live_at.get(key) == Some(at);
    for _ in 0..draw.of(&[0, 0, 1, 2, 4]) {
        let (path, before) = files.iter().nth(draw.index(files.len())).expect("a file");
        let blocks = before.len() / BLOCK;
        if blocks < 3 {
            continue;
        }
        let (from, to) = (1 + draw.index(blocks - 1), 1 + draw.index(blocks - 1));
        for next in 0..=draw.index(3) {
            let (from, to) = ((from + next) * BLOCK, (to + next) * BLOCK);
            let over = to as u64..(to + BLOCK) as u64;
            let hits = |region: &Region| {
                region.path == *path
                    && region.bytes.start < over.end
                    && over.start < region.bytes.end
            };
            let hits_live = case.writes.iter().filter(is_live).any(|(_, at)| {
                hits(&at.record) || hits(&at.entry) || at.key.as_ref().is_some_and(hits)
            });
            if from.max(to) + BLOCK <= before.len() && !(spare && hits_live) {
                let bytes = now.get_mut(path).expect("the file");
                bytes[to..to + BLOCK].copy_from_slice(&before[from..from + BLOCK]);
            }
        }
    }
    let odds = draw.of(&[3, 10, 40]);
    let mut flip = |region: &Region, into: u64| {
        let bytes = now.get_mut(&region.path).expect("the file");
        bytes[usize_of(region.bytes.start + into)] ^= 0x10;
    };
    for write in &case.writes {
        if !draw.one_in(odds) {
            continue;
        }
        let (key, at) = write;
        let key_len = key.len() as u64;
        // The hint record, the key area, the entry's header, its key, any
        // byte of the entry.
        let parts: &[u8] = if spare && is_live(&write) {
            draw.of(&[
                &[0][..],
                &[0],
                &[0],
                &[1],
                &[2],
                &[0, 1],
                &[3],
                &[4],
                &[0, 2],
            ])
        } else {
            let both: &[u8] = &[0, 2];
            draw.of(&[both, both, both, &[0], &[1, 2], &[0, 3], &[0, 1], &[4]])
        };
        for part in parts {
            match (part, &at.key) {
                (0, _) => flip(&at.record, draw.below(128)),
                (1, Some(area)) => flip(area, draw.below(key_len)),
                (1, None) => {}
                (2, _) => flip(&at.entry, draw.below(ENTRY_HEADER)),
                (3, _) => flip(&at.entry, ENTRY_HEADER + draw.below(key_len)),
                _ => {
                    let len = at.entry.bytes.end - at.entry.bytes.start;
                    flip(&at.entry, draw.below(len));
                }
            }
        }
    }
    now
}

/// The live keys that lost both copies, and those whose entry is damaged.
fn judge(
    before: &Files,
    now: &Files,
    live_at: &BTreeMap<Key, Layout>,
) -> (BTreeSet<Key>, BTreeSet<Key>) {
    let same = |region: &Region, len: Option<u64>| {
        let end = len.map_or(region.bytes.end, |len| region.bytes.start + len);
        let bytes = usize_of(region.bytes.start)..usize_of(end);
        before[&region.path][bytes.clone()] == now[&region.path][bytes]
    };
    let (mut lost, mut damaged) = (BTreeSet::new(), BTreeSet::new());
    for (key, at) in live_at {
        let area = at.key.as_ref().is_none_or(|area| same(area, None));
        let hint = area && same(&at.record, None);
        let entry = same(&at.entry, Some(ENTRY_HEADER + key.len() as u64));
        if !hint && !entry {
            lost.insert(key.clone());
        }
        if !same(&at.entry, None) {
            damaged.insert(key.clone());
        }
    }
    (lost, damaged)
}

/// Whether a file holds `wanted` anywhere: a merge can know a lost write by a
/// copy of its hint record in a wrong place, or by its key in another write.
fn held(files: &Files, wanted: &[u8]) -> bool {
    let holds = |bytes: &Vec<u8>| bytes.windows(wanted.len()).any(|part| part == wanted);
    files.values().any(holds)
}

/// How many live writes the merges refused and reported.
#[derive(Default)]
struct Met {
    refused: u32,
    reported: u32,
}

async fn one_case(seed: u64, met: &mut Met) {
    let mut draw = Draw::new(seed);
    let mut sim = SimWorld::new_with_seed(seed);
    sim.set_storage_config(StorageConfiguration::fast_local());
    let mut case = build(&mut sim, &mut draw).await;
    let mut live_at = BTreeMap::new();
    for key in case.live.keys() {
        let at = layout(&mut sim, &mut case.journal, key).await;
        if case.writes.iter().any(|(_, write)| *write == at) {
            live_at.insert(key.clone(), at);
        }
    }
    let mut files = Files::new();
    for (_, at) in &case.writes {
        for path in [&at.record.path, &at.entry.path] {
            if !files.contains_key(path) {
                files.insert(path.clone(), file_bytes(&mut sim, path).await);
            }
        }
    }
    if files.is_empty() {
        return;
    }
    let now = damage(&files, &case, &live_at, &mut draw);
    for (path, bytes) in &now {
        set_file(&mut sim, path, bytes.clone()).await;
    }
    let (mut lost, mut damaged) = judge(&files, &now, &live_at);

    let Case {
        mut journal,
        config,
        mut live,
        ..
    } = case;
    // Each write that a merge refuses or reports is written again, once.
    let mut version = 1000;
    let mut done = false;
    for _ in 0..600 {
        let budget = draw.of(&[0, 3000, 100_000, 1 << 20]);
        let (back, merge) = run(&mut sim, move |_| async move {
            let merge = journal.merge(budget).await;
            (journal, merge)
        })
        .await;
        journal = back;
        let refused = merge.is_err();
        let again = match merge {
            Ok(merge) => {
                done = merge.done;
                merge.damaged.into_iter().map(|(key, _)| key).collect()
            }
            Err(CommitError::DoubleFault { key }) => {
                assert!(
                    lost.contains(&key),
                    "seed {seed}: refused {key:?}, which has a copy"
                );
                met.refused += 1;
                vec![key]
            }
            Err(error) => panic!("seed {seed}: {error}"),
        };
        for key in again {
            assert!(damaged.remove(&key), "seed {seed}: {key:?} is whole");
            if lost.remove(&key) && !refused {
                let record = &live_at[&key].record;
                let bytes = usize_of(record.bytes.start)..usize_of(record.bytes.end);
                let known = held(&now, &files[&record.path][bytes])
                    && (key.len() <= INLINE_KEY || held(&now, &key));
                assert!(known, "seed {seed}: {key:?} is reported, not refused");
            }
            met.reported += 1;
            version += 1;
            let bytes = payload(&key, version, 3);
            let mut batch = Batch::new();
            batch.put(key.clone(), version, id(&key, version), bytes.clone());
            journal = run(&mut sim, move |_| async move {
                journal.commit(batch).await.map(|()| journal)
            })
            .await
            .expect("commit");
            live.insert(key, bytes);
        }
        if done {
            break;
        }
    }
    assert!(done, "seed {seed}: the merges never end");
    assert!(lost.is_empty(), "seed {seed}: not refused: {lost:?}");
    drop(journal);
    let mut journal = open(&mut sim, &config).await;
    assert!(journal.keys().map(|(key, _)| key).eq(live.keys().cloned()));
    for (key, bytes) in live {
        let (back, entry) = run(&mut sim, move |_| async move {
            let entry = journal.read(&key).await;
            (journal, entry)
        })
        .await;
        journal = back;
        assert_eq!(entry.expect("whole").payload, bytes, "seed {seed}");
    }
}

/// Every eighth seed from `first` on.
fn cases(first: u64) {
    let seeds = std::env::var("MERGE_DAMAGE_SEEDS").map_or(96, |seeds| {
        seeds.parse().expect("MERGE_DAMAGE_SEEDS is a number")
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let mut met = Met::default();
    for seed in (first..=seeds).step_by(8) {
        runtime.block_on(one_case(seed, &mut met));
    }
    assert!(
        met.refused > 0 && met.reported > met.refused,
        "the damage is too weak: {} refused, {} reported",
        met.refused,
        met.reported
    );
}

#[test]
fn a_merge_refuses_only_live_writes_that_lost_both_copies_1() {
    cases(1);
}

#[test]
fn a_merge_refuses_only_live_writes_that_lost_both_copies_2() {
    cases(2);
}

#[test]
fn a_merge_refuses_only_live_writes_that_lost_both_copies_3() {
    cases(3);
}

#[test]
fn a_merge_refuses_only_live_writes_that_lost_both_copies_4() {
    cases(4);
}

#[test]
fn a_merge_refuses_only_live_writes_that_lost_both_copies_5() {
    cases(5);
}

#[test]
fn a_merge_refuses_only_live_writes_that_lost_both_copies_6() {
    cases(6);
}

#[test]
fn a_merge_refuses_only_live_writes_that_lost_both_copies_7() {
    cases(7);
}

#[test]
fn a_merge_refuses_only_live_writes_that_lost_both_copies_8() {
    cases(8);
}

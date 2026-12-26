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
    Answer, Batch, CommitError, ID_SIZE, INLINE_KEY, Id, Journal, JournalConfig, JournalId, Key,
    Layout, MAX_KEY, ReadError, Region,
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

type J<K> = Journal<SimStorageProvider, K>;
/// The bytes of each file, by path.
type Files = BTreeMap<String, Vec<u8>>;
/// The bytes of the key of a write, or of its bounds, and where it is.
type Written = (Vec<u8>, Layout);

/// A small random generator, for the shape of a case.
struct Draw(u64);

impl Draw {
    /// The end of `splitmix64`: seeds that follow each other give cases that
    /// have nothing in common.
    fn new(seed: u64) -> Self {
        let mut mixed = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        Self((mixed ^ (mixed >> 31)) | 1)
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

async fn open<K: Tagged>(sim: &mut SimWorld, config: &JournalConfig) -> J<K> {
    let config = config.clone();
    run(sim, move |provider| async move {
        Journal::open(provider, DIR, JOURNAL, config).await
    })
    .await
    .expect("open")
    .expect("a journal is there")
    .0
}

async fn layout<K: Tagged>(sim: &mut SimWorld, journal: &mut J<K>, key: &K) -> Layout {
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

/// The two types of keys, by a number below 256: byte keys keep their places in
/// memory, and positions are in extents.
trait Tagged: Key {
    /// The key of `tag`, of `len` bytes if this type has a choice.
    fn of(tag: u64, len: usize) -> Self;

    fn tag(&self) -> u64;

    /// A clear of this key and of no other key of a journal, with the bytes of
    /// its bounds.
    fn clear_range(&self, draw: &mut Draw) -> RangeInclusive<Self>;
}

impl Tagged for Vec<u8> {
    fn of(tag: u64, len: usize) -> Self {
        let mut key: Self = (0..=250).cycle().take(len).collect();
        key[0] = u8::try_from(tag).expect("small");
        key
    }

    fn tag(&self) -> u64 {
        u64::from(self[0])
    }

    /// The bounds go up to the longest: a clear holds both, so it takes the
    /// most room of all writes.
    fn clear_range(&self, draw: &mut Draw) -> RangeInclusive<Self> {
        let (mut start, mut end) = (self.clone(), self.clone());
        let longest = draw.of(&[0, 100, MAX_KEY]);
        if longest > 0 && self[0] > 0 {
            start = vec![255; 1 + draw.index(longest)];
            start[0] = self[0] - 1;
        }
        end.resize(self.len().max(longest), 255);
        start..=end
    }
}

impl Tagged for u64 {
    fn of(tag: u64, _: usize) -> Self {
        tag
    }

    fn tag(&self) -> u64 {
        *self
    }

    fn clear_range(&self, _: &mut Draw) -> RangeInclusive<Self> {
        *self..=*self
    }
}

fn id<K: Tagged>(key: &K, version: u64) -> Id {
    let mut id = [0; ID_SIZE];
    id[0] = key.tag().to_le_bytes()[0];
    id[8..16].copy_from_slice(&version.to_le_bytes());
    id
}

fn payload<K: Tagged>(key: &K, version: u64, len: usize) -> Vec<u8> {
    let mut payload = vec![key.tag().to_le_bytes()[0]];
    payload.extend_from_slice(&version.to_le_bytes());
    payload.resize(payload.len() + len, 7);
    payload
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
struct Case<K: Tagged> {
    journal: J<K>,
    config: JournalConfig,
    live: BTreeMap<K, Vec<u8>>,
    writes: Vec<Written>,
}

/// Batches of one write or many, keys inside the hint record or in the key
/// area, clears and a floor, and an open at the end or none.
async fn build<K: Tagged>(sim: &mut SimWorld, draw: &mut Draw) -> Case<K> {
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
    let pool: Vec<K> = (0..KEYS).map(|tag| K::of(tag, draw.of(lens))).collect();
    let mut live = BTreeMap::new();
    let mut writes = Vec::new();
    let mut floor = K::min_key();
    for version in 1..=3 + draw.below(10) {
        let mut batch = Batch::new();
        let mut bounds = None;
        if draw.one_in(4) {
            let range = pool[draw.index(pool.len())].clear_range(draw);
            if *range.start() >= floor {
                batch.clear(range.clone(), version);
                live.retain(|key, _| !range.contains(key));
                bounds = Some([range.start().to_bytes(), range.end().to_bytes()].concat());
            }
        }
        if draw.one_in(12) {
            bounds = None;
            floor = K::of(20, 1);
            batch.truncate_prefix(floor.clone());
            live.retain(|key, _| *key >= floor);
        }
        let (count, first) = (draw.of(counts), draw.below(KEYS));
        let most = draw.of(&[0, 10, 10, 300, 5000]);
        let step = draw.of(&[1, 7]);
        let mut puts = Vec::new();
        for at in 0..count {
            let key = &pool[usize_of((first + at * step) % KEYS)];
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
            writes.push((key.to_bytes(), at));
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
fn damage(
    files: &Files,
    (writes, live_at): (&[Written], &BTreeMap<Vec<u8>, Layout>),
    spare: bool,
    draw: &mut Draw,
) -> Files {
    let mut now = files.clone();
    let is_live = |(key, at): &&Written| live_at.get(key) == Some(at);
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
            let hits_live = writes.iter().filter(is_live).any(|(_, at)| {
                hits(&at.record) || hits(&at.entry) || at.key.as_ref().is_some_and(hits)
            });
            if from.max(to) + BLOCK <= before.len() && !(spare && hits_live) {
                let bytes = now.get_mut(path).expect("the file");
                bytes[to..to + BLOCK].copy_from_slice(&before[from..from + BLOCK]);
            }
        }
    }
    let odds = draw.of(&[1, 2, 3, 10, 40]);
    let mut flip = |region: &Region, into: u64| {
        let bytes = now.get_mut(&region.path).expect("the file");
        bytes[usize_of(region.bytes.start + into)] ^= 0x10;
    };
    for write in writes {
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
fn judge<K: Tagged>(
    before: &Files,
    now: &Files,
    live_at: &BTreeMap<K, Layout>,
) -> (BTreeSet<K>, BTreeSet<K>) {
    let same = |region: &Region, len: Option<u64>| {
        let end = len.map_or(region.bytes.end, |len| region.bytes.start + len);
        let bytes = usize_of(region.bytes.start)..usize_of(end);
        before[&region.path][bytes.clone()] == now[&region.path][bytes]
    };
    let (mut lost, mut damaged) = (BTreeSet::new(), BTreeSet::new());
    for (key, at) in live_at {
        let area = at.key.as_ref().is_none_or(|area| same(area, None));
        let hint = area && same(&at.record, None);
        let entry = same(&at.entry, Some(ENTRY_HEADER + key.byte_len() as u64));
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

/// Whether a file holds `wanted`, which was at `from`, there or some whole
/// blocks further: the damage copies blocks.
fn held_apart(files: &Files, wanted: &[u8], from: usize) -> bool {
    files.values().any(|bytes| {
        let places = (from % BLOCK..bytes.len()).step_by(BLOCK);
        let mut parts = places.filter_map(|at| bytes.get(at..at + wanted.len()));
        parts.any(|part| part == wanted)
    })
}

/// Whether a wrong place still holds a copy of the hint record of the write
/// `key` at `at`, or of the header and key of its entry.
fn known_elsewhere(before: &Files, now: &Files, at: &Layout, key: &[u8]) -> bool {
    let part = |region: &Region, len: u64| {
        let from = usize_of(region.bytes.start);
        let bytes = &before[&region.path][from..from + usize_of(len)];
        held_apart(now, bytes, from)
    };
    let hint = part(&at.record, at.record.bytes.end - at.record.bytes.start)
        && (key.len() <= INLINE_KEY || held(now, key));
    hint || part(&at.entry, ENTRY_HEADER + key.len() as u64)
}

async fn read<K: Tagged>(sim: &mut SimWorld, mut journal: J<K>, key: K) -> (J<K>, Answer<K>) {
    run(sim, move |_| async move {
        let answer = journal.read(&key).await;
        (journal, answer)
    })
    .await
}

/// How many live writes the merges refused and reported.
#[derive(Default)]
struct Met {
    refused: u32,
    reported: u32,
    /// Reads that found both copies gone.
    unread: u32,
}

/// The live keys that no write healed yet.
struct Dead<K> {
    seed: u64,
    /// Those that lost both copies.
    lost: BTreeSet<K>,
    /// Those whose entry is damaged.
    damaged: BTreeSet<K>,
    /// Those that lost their entry, and a whole copy of it lies in a wrong
    /// place: the journal can answer with that one.
    stray: BTreeSet<K>,
    /// Those that a read or a commit named: the journal can know them as
    /// damaged since, and a commit can have healed them.
    told: BTreeSet<K>,
}

impl<K: Tagged> Dead<K> {
    fn new(
        seed: u64,
        (lost, damaged): (BTreeSet<K>, BTreeSet<K>),
        (before, now): (&Files, &Files),
        live_at: &BTreeMap<K, Layout>,
    ) -> Self {
        let stray = damaged.iter().filter(|key| {
            let entry = &live_at[*key].entry;
            let bytes = usize_of(entry.bytes.start)..usize_of(entry.bytes.end);
            held_apart(now, &before[&entry.path][bytes.clone()], bytes.start)
        });
        let stray = stray.cloned().collect();
        Self {
            seed,
            lost,
            damaged,
            stray,
            told: BTreeSet::new(),
        }
    }

    /// A read of `key`, whose live entry holds `bytes`, gave `answer`.
    fn judge_read(&mut self, key: &K, answer: Answer<K>, bytes: &[u8], met: &mut Met) {
        let seed = self.seed;
        match answer {
            Ok(entry) => {
                let whole = !self.damaged.contains(key) || self.stray.contains(key);
                assert!(whole, "seed {seed}: {key:?} is damaged");
                assert_eq!(entry.payload, bytes, "seed {seed}");
            }
            Err(ReadError::Damaged { id, .. }) => {
                assert!(self.damaged.contains(key), "seed {seed}: {key:?} is whole");
                assert_eq!(id[8..16], bytes[1..9], "seed {seed}: the id of {key:?}");
                self.told.insert(key.clone());
            }
            Err(ReadError::DoubleFault { .. }) => {
                assert!(self.lost.contains(key), "seed {seed}: {key:?} has a copy");
                met.unread += 1;
            }
            Err(error) => panic!("seed {seed}: {error}"),
        }
    }
}

/// Write `key` again. The commit can meet a lost key beside it: one batch then
/// writes both, because neither can go alone.
async fn write_again<K: Tagged>(
    sim: &mut SimWorld,
    mut journal: J<K>,
    key: K,
    (version, live, dead): (u64, &mut BTreeMap<K, Vec<u8>>, &mut Dead<K>),
    met: &mut Met,
) -> J<K> {
    let seed = dead.seed;
    let mut keys = vec![key];
    loop {
        let mut batch = Batch::new();
        for key in &keys {
            batch.put(
                key.clone(),
                version,
                id(key, version),
                payload(key, version, 3),
            );
        }
        let (back, committed) = run(sim, move |_| async move {
            let committed = journal.commit(batch).await;
            (journal, committed)
        })
        .await;
        journal = back;
        match committed {
            Ok(()) => break,
            Err(CommitError::DoubleFault { key }) => {
                assert!(dead.lost.contains(&key), "seed {seed}: {key:?} has a copy");
                assert!(!keys.contains(&key), "seed {seed}: {key:?} is in the batch");
                dead.told.insert(key.clone());
                keys.push(key);
            }
            Err(error) => panic!("seed {seed}: {error}"),
        }
    }
    for key in keys {
        dead.lost.remove(&key);
        met.reported += u32::from(dead.damaged.remove(&key));
        live.insert(key.clone(), payload(&key, version, 3));
    }
    journal
}

/// Where the live writes of `case` in its closed pairs are, and the bytes of
/// these pairs.
async fn whole<K: Tagged>(sim: &mut SimWorld, case: &mut Case<K>) -> (BTreeMap<K, Layout>, Files) {
    let mut live_at = BTreeMap::new();
    for key in case.live.keys() {
        let at = layout(sim, &mut case.journal, key).await;
        if case.writes.iter().any(|(_, write)| *write == at) {
            live_at.insert(key.clone(), at);
        }
    }
    let mut files = Files::new();
    for (_, at) in &case.writes {
        for path in [&at.record.path, &at.entry.path] {
            if !files.contains_key(path) {
                files.insert(path.clone(), file_bytes(sim, path).await);
            }
        }
    }
    (live_at, files)
}

/// Read some keys of the damaged journal, and write some again.
async fn probe<K: Tagged>(
    (sim, draw): (&mut SimWorld, &mut Draw),
    mut journal: J<K>,
    (version, live, dead): (&mut u64, &mut BTreeMap<K, Vec<u8>>, &mut Dead<K>),
    met: &mut Met,
) -> J<K> {
    // A read of a byte key tells the journal of the damage, and a merge then
    // reports what it would refuse. A write again takes the lost key away. So
    // some journals go to the merge as they are.
    let (reads, writes) = if K::follows() {
        let both = !draw.one_in(3);
        (both, both)
    } else {
        (draw.one_in(3), draw.one_in(2))
    };
    if reads {
        let wanted = |key: &&K| dead.damaged.contains(*key) || draw.one_in(4);
        let wanted: Vec<K> = live.keys().filter(wanted).cloned().collect();
        for key in wanted {
            let (back, answer) = read(sim, journal, key.clone()).await;
            journal = back;
            dead.judge_read(&key, answer, &live[&key], met);
        }
    }
    if writes {
        for _ in 0..draw.below(8).min(live.len() as u64) {
            let any = live.keys().nth(draw.index(live.len()));
            // Beside a lost key, if there is one: an extent can hold both.
            let lost = dead.lost.iter().nth(draw.index(dead.lost.len().max(1)));
            let beside = lost.and_then(|lost| live.range(..lost).next_back());
            let key = beside.map(|(key, _)| key).or(any).expect("a key").clone();
            *version += 1;
            journal = write_again(sim, journal, key, (*version, live, dead), met).await;
        }
    }
    journal
}

async fn one_case<K: Tagged>(seed: u64, met: &mut Met) {
    let mut draw = Draw::new(seed);
    let mut sim = SimWorld::new_with_seed(seed);
    sim.set_storage_config(StorageConfiguration::fast_local());
    let mut case = build::<K>(&mut sim, &mut draw).await;
    let (live_at, files) = whole(&mut sim, &mut case).await;
    if files.is_empty() {
        return;
    }
    if !draw.one_in(4) {
        // The layouts made the journal keep the last stretches. A new one
        // knows none, so it reads what the damage left.
        drop(case.journal);
        case.journal = open(&mut sim, &case.config).await;
    }
    let live_bytes = live_at.iter().map(|(key, at)| (key.to_bytes(), at.clone()));
    let spare = !draw.one_in(if K::follows() { 2 } else { 4 });
    let targets = (case.writes.as_slice(), &live_bytes.collect());
    let now = damage(&files, targets, spare, &mut draw);
    for (path, bytes) in &now {
        set_file(&mut sim, path, bytes.clone()).await;
    }
    let (lost, damaged) = judge(&files, &now, &live_at);

    let Case {
        mut journal,
        config,
        mut live,
        ..
    } = case;
    let mut dead = Dead::new(seed, (lost, damaged), (&files, &now), &live_at);
    // The first write again of a version is 1001.
    let mut version = 1000;
    journal = probe(
        (&mut sim, &mut draw),
        journal,
        (&mut version, &mut live, &mut dead),
        met,
    )
    .await;
    // Each write that a merge refuses or reports is written again, once.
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
                    dead.lost.contains(&key),
                    "seed {seed}: refused {key:?}, which has a copy"
                );
                met.refused += 1;
                let mut again = vec![key.clone()];
                if draw.one_in(2) {
                    // A caller that knows of the others does not wait for a
                    // merge to name each.
                    let others = dead.lost.iter().filter(|lost| **lost != key);
                    again.extend(others.cloned());
                }
                again
            }
            Err(error) => panic!("seed {seed}: {error}"),
        };
        for key in again {
            if dead.told.contains(&key) && !dead.damaged.contains(&key) {
                // Written again beside another one.
                continue;
            }
            assert!(dead.damaged.contains(&key), "seed {seed}: {key:?} is whole");
            if dead.lost.contains(&key) && !refused && !dead.told.contains(&key) {
                let known = known_elsewhere(&files, &now, &live_at[&key], &key.to_bytes());
                assert!(known, "seed {seed}: {key:?} is reported, not refused");
            }
            version += 1;
            journal =
                write_again(&mut sim, journal, key, (version, &mut live, &mut dead), met).await;
        }
        if done {
            break;
        }
    }
    assert!(done, "seed {seed}: the merges never end");
    dead.lost.retain(|key| !dead.stray.contains(key));
    assert!(
        dead.lost.is_empty(),
        "seed {seed}: not refused: {:?}",
        dead.lost
    );
    drop(journal);
    let mut journal = open::<K>(&mut sim, &config).await;
    assert!(journal.keys().map(|(key, _)| key).eq(live.keys().cloned()));
    for (key, bytes) in live {
        let (back, entry) = read(&mut sim, journal, key).await;
        journal = back;
        assert_eq!(entry.expect("whole").payload, bytes, "seed {seed}");
    }
}

/// How many tests share the seeds: one of them takes a few seconds in the
/// debug profile.
const SHARDS: usize = 16;

/// The seeds of the shard `first`.
fn cases<K: Tagged>(first: u64, seeds: u64) -> Met {
    let seeds = std::env::var("MERGE_DAMAGE_SEEDS").map_or(seeds, |seeds| {
        seeds.parse().expect("MERGE_DAMAGE_SEEDS is a number")
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let mut met = Met::default();
    for seed in (first..=seeds).step_by(SHARDS) {
        runtime.block_on(one_case::<K>(seed, &mut met));
    }
    assert!(
        met.refused > 0 && met.reported > met.refused,
        "the damage is too weak: {} refused, {} reported",
        met.refused,
        met.reported
    );
    eprintln!("MET {} {} {}", met.refused, met.reported, met.unread);
    met
}

/// Byte keys, each with its place in memory.
fn byte_keys(first: u64) {
    cases::<Vec<u8>>(first, 96);
}

/// Positions, whose places are in extents.
fn positions(first: u64) {
    let met = cases::<u64>(first, 256);
    assert!(met.unread > 0, "no read met a lost write");
}

macro_rules! shards {
    ($($name:ident: $cases:ident($first:literal),)*) => {$(
        #[test]
        fn $name() {
            $cases($first);
        }
    )*};
}

shards! {
    a_merge_refuses_only_live_writes_that_lost_both_copies_1: byte_keys(1),
    a_merge_refuses_only_live_writes_that_lost_both_copies_2: byte_keys(2),
    a_merge_refuses_only_live_writes_that_lost_both_copies_3: byte_keys(3),
    a_merge_refuses_only_live_writes_that_lost_both_copies_4: byte_keys(4),
    a_merge_refuses_only_live_writes_that_lost_both_copies_5: byte_keys(5),
    a_merge_refuses_only_live_writes_that_lost_both_copies_6: byte_keys(6),
    a_merge_refuses_only_live_writes_that_lost_both_copies_7: byte_keys(7),
    a_merge_refuses_only_live_writes_that_lost_both_copies_8: byte_keys(8),
    a_merge_refuses_only_live_writes_that_lost_both_copies_9: byte_keys(9),
    a_merge_refuses_only_live_writes_that_lost_both_copies_10: byte_keys(10),
    a_merge_refuses_only_live_writes_that_lost_both_copies_11: byte_keys(11),
    a_merge_refuses_only_live_writes_that_lost_both_copies_12: byte_keys(12),
    a_merge_refuses_only_live_writes_that_lost_both_copies_13: byte_keys(13),
    a_merge_refuses_only_live_writes_that_lost_both_copies_14: byte_keys(14),
    a_merge_refuses_only_live_writes_that_lost_both_copies_15: byte_keys(15),
    a_merge_refuses_only_live_writes_that_lost_both_copies_16: byte_keys(16),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_1: positions(1),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_2: positions(2),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_3: positions(3),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_4: positions(4),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_5: positions(5),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_6: positions(6),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_7: positions(7),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_8: positions(8),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_9: positions(9),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_10: positions(10),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_11: positions(11),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_12: positions(12),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_13: positions(13),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_14: positions(14),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_15: positions(15),
    a_journal_of_extents_refuses_only_live_writes_that_lost_both_copies_16: positions(16),
}

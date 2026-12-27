//! The index with extents against the exact one.
//!
//! The same work goes to two journals, one with
//! [`JournalConfig::exact_index`] and one without. Their files hold the same
//! bytes, so every answer must be the same: what memory knows must not change
//! what the journal says. The damage of these cases leaves one copy of what
//! each write is, and can take its value; `merge_damage.rs` takes both copies.

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::future::Future;

use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_journal::{
    Batch, CommitError, Entry, ID_SIZE, Journal, JournalConfig, JournalId, Layout, ReadError,
    Region, State,
};
use moonpool_sim::{SimStorageProvider, SimWorld, StorageConfiguration};

const JOURNAL: JournalId = JournalId(0x1DE7);
const DIRS: [&str; 2] = ["exact", "extents"];

/// Where the payload of an entry starts: after its header and its key.
const PAYLOAD: u64 = 72 + 8;

type J = Journal<SimStorageProvider>;

/// A small random generator, for the shape of a case.
struct Draw(u64);

impl Draw {
    /// The end of `splitmix64`.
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

    fn one_in(&mut self, odds: u64) -> bool {
        self.below(odds) == 0
    }

    fn of<T: Copy>(&mut self, choices: &[T]) -> T {
        choices[usize_of(self.below(choices.len() as u64))]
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

fn world(seed: u64) -> SimWorld {
    let mut sim = SimWorld::new_with_seed(seed);
    sim.set_storage_config(StorageConfiguration::fast_local());
    sim
}

/// Flip one bit of the file `path`.
async fn flip(sim: &mut SimWorld, path: String, at: u64) {
    run(sim, move |provider| async move {
        let file = provider.open(&path, OpenOptions::read_write()).await?;
        let mut byte = [0];
        file.read_at(at, &mut byte).await?;
        byte[0] ^= 0x10;
        file.write_at(at, &byte).await?;
        file.sync_all().await
    })
    .await
    .expect("flip a bit");
}

/// The two journals, the exact one first.
struct Twins {
    sim: SimWorld,
    seed: u64,
    config: JournalConfig,
    journals: Vec<J>,
}

impl Twins {
    async fn create(seed: u64, config: JournalConfig) -> Self {
        let mut twins = Self {
            sim: world(seed),
            seed,
            config,
            journals: Vec::new(),
        };
        for dir in DIRS {
            let config = twins.config_of(dir);
            let journal = run(&mut twins.sim, move |provider| async move {
                Journal::create(provider, dir, JOURNAL, config, b"").await
            });
            twins.journals.push(journal.await.expect("create"));
        }
        twins
    }

    fn config_of(&self, dir: &str) -> JournalConfig {
        JournalConfig {
            exact_index: dir == DIRS[0],
            ..self.config.clone()
        }
    }

    /// Run `f` on both: the answers are the same.
    async fn both<F, Fut, T>(&mut self, what: &str, f: F) -> T
    where
        F: Fn(J) -> Fut,
        Fut: Future<Output = (J, T)> + Send + 'static,
        T: Debug + Send + 'static,
    {
        let mut answers = Vec::new();
        for journal in std::mem::take(&mut self.journals) {
            let (journal, answer) = self.sim.drive(f(journal)).await;
            self.journals.push(journal);
            answers.push(answer);
        }
        let extents = answers.pop().expect("two answers");
        let exact = answers.pop().expect("two answers");
        let said = |answer: &T| format!("{answer:?}").replace(DIRS[0], DIRS[1]);
        let seed = self.seed;
        assert_eq!(said(&extents), said(&exact), "seed {seed}: {what}");
        self.compare(what);
        extents
    }

    /// What the journals say without a read.
    fn compare(&self, what: &str) {
        let seed = self.seed;
        let [exact, extents] = &self.journals[..] else {
            panic!("two journals");
        };
        assert!(extents.keys().eq(exact.keys()), "seed {seed}: {what}");
        for (key, state) in exact.keys() {
            assert_eq!(extents.state(key), state, "seed {seed}: {what}: {key}");
        }
        for key in (0..=70).chain([u64::MAX]) {
            assert_eq!(extents.state(key), exact.state(key), "seed {seed}: {what}");
        }
        let facts = |journal: &J| {
            (
                journal.damaged(),
                journal.live_bytes(),
                journal.written_bytes(),
                journal.pairs(),
                journal.needs_merge(),
                journal.last_batch(),
            )
        };
        assert_eq!(facts(extents), facts(exact), "seed {seed}: {what}");
    }

    async fn reopen(&mut self) {
        self.journals.clear();
        let mut found = Vec::new();
        for dir in DIRS {
            let config = self.config_of(dir);
            let opened = run(&mut self.sim, move |provider| async move {
                Journal::open(provider, dir, JOURNAL, config).await
            });
            let (journal, recovery) = opened.await.expect("open").expect("a journal");
            self.journals.push(journal);
            found.push(recovery);
        }
        assert_eq!(found[1], found[0], "seed {}: open", self.seed);
        self.compare("open");
    }

    async fn layout(&mut self, key: u64) -> Option<Layout> {
        let layout = self.both("layout", |mut journal| async move {
            let layout = journal.layout(key).await.expect("one copy is there");
            (journal, layout)
        });
        layout.await
    }

    /// Flip one bit in `region` in the files of both journals.
    async fn damage(&mut self, region: &Region, into: u64) {
        for dir in DIRS {
            let path = region.path.replace(DIRS[1], dir);
            flip(&mut self.sim, path, region.bytes.start + into).await;
        }
    }

    async fn commit(&mut self, batch: impl Fn() -> Batch) {
        let commit = |mut journal: J| {
            let batch = batch();
            async move {
                let committed = journal.commit(batch).await;
                (journal, committed)
            }
        };
        self.both("commit", commit).await.expect("commit");
    }
}

/// How often the random cases met what they are for.
#[derive(Debug, Default)]
struct Met {
    damaged: u32,
    hints: u32,
    values: u32,
    copied: u32,
    removed: u32,
    cut_replays: u32,
}

/// Damage the live entry under `key`: its hint record, its entry, or the
/// hint record and the payload, which leaves the header to say what the write
/// was.
async fn hurt_one(twins: &mut Twins, draw: &mut Draw, key: u64, met: &mut Met) {
    let at = twins.layout(key).await.expect("live");
    let len = at.entry.bytes.end - at.entry.bytes.start;
    let kind = draw.below(3);
    if kind != 1 {
        twins.damage(&at.record, draw.below(128)).await;
        met.hints += 1;
    }
    if kind == 1 {
        twins.damage(&at.entry, draw.below(len)).await;
    } else if kind == 2 && len > PAYLOAD {
        twins.damage(&at.entry, PAYLOAD).await;
        met.values += 1;
    }
}

/// A batch of puts, a clear before or after them, and a floor.
async fn write(
    twins: &mut Twins,
    draw: &mut Draw,
    version: u64,
    (base, floor, hurt): (u64, &mut u64, &mut BTreeSet<u64>),
) {
    let (first, count) = (draw.below(60), draw.of(&[1, 1, 2, 5, 33, 60]));
    let step = draw.of(&[1, 1, 2, 7]);
    let len = usize_of(draw.of(&[0, 20, 300, 3000]));
    let clear = draw.one_in(3).then(|| {
        let start = base + draw.below(60);
        start..=start.saturating_add(draw.below(20))
    });
    let clear_first = draw.one_in(2);
    let raise = draw.one_in(8).then(|| base + draw.below(30));
    let next_floor = raise.unwrap_or(*floor).max(*floor);
    let puts: BTreeSet<u64> = (0..count)
        .map(|at| base + (first + at * step) % 60)
        .filter(|key| *key >= next_floor)
        .collect();
    // Twice in one stretch, sometimes.
    let twice = puts.first().copied().filter(|_| draw.one_in(3));
    let batch = || {
        let mut batch = Batch::new();
        for part in [true, false] {
            if part == clear_first {
                if let Some(range) = clear.clone() {
                    batch.clear(range, version);
                }
                continue;
            }
            for key in puts.iter().copied().chain(twice) {
                let mut id = [0; ID_SIZE];
                id[..8].copy_from_slice(&version.to_le_bytes());
                batch.put(key, version, id, vec![key.to_le_bytes()[0]; len]);
            }
        }
        if next_floor > *floor {
            batch.truncate_prefix(next_floor);
        }
        batch
    };
    twins.commit(batch).await;
    *floor = next_floor;
    hurt.retain(|key| {
        let cleared = clear.as_ref().is_some_and(|range| range.contains(key));
        *key >= next_floor && !puts.contains(key) && !cleared
    });
}

async fn case(seed: u64, met: &mut Met) {
    let mut draw = Draw::new(seed);
    let config = JournalConfig {
        stretch: draw.of(&[1, 4 << 10, 10_000, 32 << 10]),
        max_file_size: draw.of(&[16 << 10, 64 << 10, 1 << 20]),
        ..JournalConfig::small()
    };
    // The last keys of all, or the first ones.
    let base = draw.of(&[0, 0, u64::MAX - 59]);
    let mut twins = Twins::create(seed, config).await;
    // The keys that `hurt_one` damaged: a second hit could take both copies.
    let mut hurt = BTreeSet::new();
    let mut floor = base;
    for version in 1..=30 + draw.below(40) {
        let any = |draw: &mut Draw| base + draw.below(60);
        match draw.below(12) {
            0..=5 => {
                write(
                    &mut twins,
                    &mut draw,
                    version,
                    (base, &mut floor, &mut hurt),
                )
                .await;
            }
            6 => {
                for _ in 0..6 {
                    let key = any(&mut draw);
                    let read = twins.both("read", |mut journal| async move {
                        let answer = journal.read(key).await;
                        (journal, answer)
                    });
                    met.damaged += u32::from(read.await.is_err_and(damaged));
                }
            }
            7 => {
                let start = any(&mut draw);
                let end = start.saturating_add(draw.below(60));
                let limit = draw.of(&[0, 500, 10_000, u64::MAX]);
                let replay = twins.both("replay", |mut journal| async move {
                    let replay = journal.replay(start..=end, limit).await.expect("replay");
                    (journal, replay)
                });
                let replay = replay.await;
                met.cut_replays += u32::from(replay.next.is_some());
                // The two journals share the code that cuts a replay.
                let all = twins.journals[1].keys().map(|(key, _)| key);
                let cut = |key: &u64| replay.next.is_none_or(|next| *key < next);
                let want = all.filter(|key| (start..=end).contains(key)).filter(cut);
                assert!(want.eq(replay.entries.iter().map(|(key, _)| *key)));
            }
            8 | 9 => {
                let budget = draw.of(&[0, 1000, 20_000, 1 << 20]);
                let merge = twins.both("merge", |mut journal| async move {
                    let merge = journal.merge(budget).await.expect("merge");
                    (journal, merge)
                });
                let merge = merge.await;
                met.copied += merge.copied;
                met.removed += merge.pairs_removed;
            }
            10 if draw.one_in(2) => twins.reopen().await,
            10 => {
                let scrub = twins.both("scrub", |mut journal| async move {
                    let scrub = journal.scrub(1 << 20).await.expect("scrub");
                    (journal, scrub)
                });
                met.damaged += u32::try_from(scrub.await.damaged.len()).expect("few");
            }
            _ => {
                let key = any(&mut draw);
                if twins.journals[1].state(key) == State::Live && hurt.insert(key) {
                    hurt_one(&mut twins, &mut draw, key, met).await;
                }
            }
        }
    }
    for _ in 0..4 {
        let key = base + draw.below(60);
        if twins.journals[1].state(key) == State::Live && hurt.insert(key) {
            hurt_one(&mut twins, &mut draw, key, met).await;
        }
    }
    for key in base..=base + 59 {
        let at = twins.layout(key).await;
        let read = twins.both("read", |mut journal| async move {
            let answer = journal.read(key).await;
            (journal, answer)
        });
        let read = read.await;
        assert_eq!(at.is_none(), matches!(read, Err(ReadError::Empty { .. })));
        met.damaged += u32::from(read.is_err_and(damaged));
    }
}

#[expect(clippy::needless_pass_by_value, reason = "for is_err_and")]
fn damaged(error: ReadError) -> bool {
    matches!(error, ReadError::Damaged { .. })
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime")
}

/// How many tests share the seeds: one of them takes a few seconds in the
/// debug profile.
const SHARDS: usize = 16;

/// Every seed of the shard `first`. `INDEX_SEEDS` asks for more of them.
fn cases(first: u64) {
    let seeds = std::env::var("INDEX_SEEDS")
        .map_or(160, |seeds| seeds.parse().expect("INDEX_SEEDS is a number"));
    let mut met = Met::default();
    for seed in (first..=seeds).step_by(SHARDS) {
        runtime().block_on(case(seed, &mut met));
    }
    let Met {
        damaged,
        hints,
        values,
        copied,
        removed,
        cut_replays,
    } = met;
    let least = [damaged, hints, values, copied, removed, cut_replays]
        .into_iter()
        .min();
    assert!(least >= Some(3), "too little happened: {met:?}");
}

macro_rules! shards {
    ($($name:ident: $first:literal,)*) => {$(
        #[test]
        fn $name() {
            cases($first);
        }
    )*};
}

shards! {
    extents_answer_as_an_exact_index_1: 1,
    extents_answer_as_an_exact_index_2: 2,
    extents_answer_as_an_exact_index_3: 3,
    extents_answer_as_an_exact_index_4: 4,
    extents_answer_as_an_exact_index_5: 5,
    extents_answer_as_an_exact_index_6: 6,
    extents_answer_as_an_exact_index_7: 7,
    extents_answer_as_an_exact_index_8: 8,
    extents_answer_as_an_exact_index_9: 9,
    extents_answer_as_an_exact_index_10: 10,
    extents_answer_as_an_exact_index_11: 11,
    extents_answer_as_an_exact_index_12: 12,
    extents_answer_as_an_exact_index_13: 13,
    extents_answer_as_an_exact_index_14: 14,
    extents_answer_as_an_exact_index_15: 15,
    extents_answer_as_an_exact_index_16: 16,
}

/// A scrub reports a live key whose value is lost, also when its hint record
/// is damaged too and only the header of the entry still says what the write
/// was. No later scrub reports it, so a caller that hears nothing goes on with
/// a value that it does not have.
#[test]
fn a_scrub_reports_a_lost_value_beside_a_damaged_hint() {
    runtime().block_on(async {
        for with_hint in [false, true] {
            let config = JournalConfig {
                stretch: 1,
                ..JournalConfig::small()
            };
            let mut twins = Twins::create(7, config).await;
            // Later batches close the stretch of the first one.
            for first in [1, 11, 21] {
                let keys: Vec<u64> = (first..first + 5).collect();
                twins.commit(|| put(&keys)).await;
            }
            let at = twins.layout(3).await.expect("live");
            if with_hint {
                twins.damage(&at.record, 20).await;
            }
            twins.damage(&at.entry, PAYLOAD).await;
            for found in [&[(3, [9; ID_SIZE])][..], &[]] {
                let scrub = twins.both("scrub", |mut journal| async move {
                    let scrub = journal.scrub(u64::MAX).await.expect("scrub");
                    (journal, scrub)
                });
                assert_eq!(scrub.await.damaged, found, "with the hint: {with_hint}");
            }
        }
    });
}

/// [`lost`] with the third key alone, and where its hint record is.
async fn one_lost() -> (SimWorld, J, Region) {
    let (sim, journal, mut records) = lost(&[3]).await;
    (sim, journal, records.remove(0))
}

/// Five keys in one closed stretch, and `keys` of them lost both copies. More
/// stretches come after it. Also where the hint records of `keys` are.
async fn lost(keys: &[u64]) -> (SimWorld, J, Vec<Region>) {
    let mut sim = world(7);
    let config = JournalConfig {
        stretch: 1,
        ..JournalConfig::small()
    };
    let mut journal = run(&mut sim, move |provider| async move {
        let mut journal = Journal::create(provider, "extents", JOURNAL, config, b"").await?;
        for first in [1, 11, 100, 101, 102, 103, 104, 105, 106, 107] {
            let mut batch = Batch::new();
            for key in first..first + if first < 100 { 5 } else { 1 } {
                batch.put(key, key, [0; ID_SIZE], vec![1; 50]);
            }
            journal.commit(batch).await.expect("commit");
        }
        Ok::<_, moonpool_journal::OpenError>(journal)
    })
    .await
    .expect("create");
    let mut records = Vec::new();
    for key in keys {
        let at = sim.drive(journal.layout(*key)).await;
        let at = at.expect("layout").expect("live");
        flip(&mut sim, at.record.path.clone(), at.record.bytes.start + 20).await;
        flip(&mut sim, at.entry.path, at.entry.bytes.start + 20).await;
        records.push(at.record);
    }
    // The layout made the journal keep that stretch: reads of others let it go.
    for key in 100..107 {
        sim.drive(journal.read(key)).await.expect("whole");
    }
    sim.drive(journal.read(11)).await.expect("whole");
    (sim, journal, records)
}

fn put(keys: &[u64]) -> Batch {
    let mut batch = Batch::new();
    for key in keys {
        batch.put(*key, 9, [9; ID_SIZE], vec![9; 10]);
    }
    batch
}

/// What a key that lost both copies does to the answers about it, and about
/// the keys beside it.
#[test]
fn a_lost_key_is_a_double_fault_for_all_that_need_it() {
    runtime().block_on(async {
        let (mut sim, mut journal, _) = one_lost().await;
        // Memory still says that it is there, and a read finds out.
        assert_eq!(journal.state(3), State::Live);
        let answer = sim.drive(journal.read(3)).await;
        assert!(
            matches!(answer, Err(ReadError::DoubleFault { key: 3 })),
            "{answer:?}"
        );
        let at = sim.drive(journal.layout(3)).await;
        assert!(
            matches!(at, Err(ReadError::DoubleFault { key: 3 })),
            "{at:?}"
        );
        // The others read as before, one by one and together.
        let entry: Entry = sim.drive(journal.read(4)).await.expect("whole");
        assert_eq!(entry.payload, [1; 50]);
        let replay = sim
            .drive(journal.replay(.., u64::MAX))
            .await
            .expect("replay");
        let lost: Vec<u64> = replay
            .entries
            .iter()
            .filter(|(_, answer)| answer.is_err())
            .map(|(key, _)| *key)
            .collect();
        assert_eq!((replay.entries.len(), lost), (18, vec![3]));
        // A write beside it needs the bytes of what stays live there.
        let live = journal.live_bytes();
        for keys in [&[2][..], &[2, 4]] {
            let refused = sim.drive(journal.commit(put(keys))).await;
            assert!(
                matches!(refused, Err(CommitError::DoubleFault { key: 3 })),
                "{keys:?}: {refused:?}"
            );
            assert_eq!((journal.last_batch(), journal.live_bytes()), (10, live));
        }
        // One that is not beside it does not, nor does one that takes it.
        sim.drive(journal.commit(put(&[20]))).await.expect("apart");
        sim.drive(journal.commit(put(&[2, 3])))
            .await
            .expect("healed");
        let entry = sim.drive(journal.read(3)).await.expect("written again");
        assert_eq!(entry.payload, [9; 10]);
        // The dead write that lost both copies is still there, and an open
        // cannot tell what it was.
        drop(journal);
        let journal = run(&mut sim, |provider| async move {
            Journal::<_, u64>::open(provider, "extents", JOURNAL, JournalConfig::small()).await
        })
        .await;
        let Err(error) = journal else {
            let (journal, _) = journal.expect("open").expect("a journal");
            panic!("both copies of a write are lost: {journal:?}");
        };
        assert!(error.is_evidence(), "{error}");
    });
}

/// A disk that reads wrong and then right again: a double fault is what the
/// last read saw, and not a mark that stays.
#[test]
fn a_double_fault_ends_when_a_copy_reads_right_again() {
    runtime().block_on(async {
        let (mut sim, mut journal, record) = one_lost().await;
        let answer = sim.drive(journal.read(3)).await;
        assert!(
            matches!(answer, Err(ReadError::DoubleFault { key: 3 })),
            "{answer:?}"
        );
        flip(&mut sim, record.path, record.bytes.start + 20).await;
        let answer = sim.drive(journal.read(3)).await;
        assert!(
            matches!(answer, Err(ReadError::Damaged { key: 3, .. })),
            "{answer:?}"
        );
    });
}

/// A floor over the whole extent with the lost key reads nothing and passes.
#[test]
fn a_floor_takes_a_lost_key_away() {
    runtime().block_on(async {
        let (mut sim, mut journal, _) = one_lost().await;
        let mut batch = Batch::new();
        batch.truncate_prefix(3);
        let refused = sim.drive(journal.commit(batch)).await;
        assert!(
            matches!(refused, Err(CommitError::DoubleFault { key: 3 })),
            "{refused:?}"
        );
        let mut batch = Batch::new();
        batch.truncate_prefix(6);
        sim.drive(journal.commit(batch)).await.expect("the whole");
        assert!(
            journal
                .keys()
                .map(|(key, _)| key)
                .eq((11..=15).chain(100..=107))
        );
    });
}

/// A batch heals a lost key that it clears or drops below the floor, as one
/// that it writes again, also when other keys of the run stay.
#[test]
fn a_clear_and_a_floor_over_a_part_take_a_lost_key_away() {
    runtime().block_on(async {
        for floor in [false, true] {
            let (mut sim, mut journal, _) = one_lost().await;
            let live = journal.live_bytes();
            let mut batch = Batch::new();
            if floor {
                batch.truncate_prefix(4);
            } else {
                batch.clear(3..=3, 9);
            }
            sim.drive(journal.commit(batch)).await.expect("healed");
            assert_eq!(journal.state(3), State::Empty);
            sim.drive(journal.read(4)).await.expect("whole");
            // Each of the five takes the same bytes.
            let gone = if floor { 3 } else { 1 };
            let one = live / 18;
            assert_eq!(journal.live_bytes(), live - gone * one, "floor {floor}");
        }
    });
}

/// Two lost keys leave the bytes of two runs unknown. When their hint records
/// read right again, the live bytes are exact again.
#[test]
fn live_bytes_are_exact_again_when_lost_keys_come_back() {
    runtime().block_on(async {
        let (mut sim, mut journal, records) = lost(&[2, 4]).await;
        let live = journal.live_bytes();
        let one = live / 18;
        // Key 3 gets its own entry: it reads as damaged from here.
        let at = sim.drive(journal.layout(3)).await;
        let at = at.expect("layout").expect("live");
        flip(&mut sim, at.entry.path, at.entry.bytes.end - 1).await;
        let answer = sim.drive(journal.read(3)).await;
        assert!(
            matches!(answer, Err(ReadError::Damaged { key: 3, .. })),
            "{answer:?}"
        );
        for record in records {
            flip(&mut sim, record.path, record.bytes.start + 20).await;
        }
        for (gone, key) in [(1, 1), (2, 4), (3, 3), (4, 2), (5, 5)] {
            let mut batch = Batch::new();
            batch.clear(key..=key, 9);
            sim.drive(journal.commit(batch)).await.expect("clear");
            assert_eq!(journal.live_bytes(), live - gone * one, "key {key}");
        }
    });
}

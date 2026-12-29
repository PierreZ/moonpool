//! Property tests: random batches on the tree in memory, against a model
//! that keeps every version of every key. After every batch: the checker,
//! then random gets and scans at random readable versions, equal to the
//! model.

use std::collections::BTreeMap;

use futures::executor::block_on;

use crate::config::{Config, Limits};
use crate::engine::Engine;
use crate::pages::MemPages;
use crate::tree::Tree;
use crate::{Batch, HorizonError, ReadError, Version};

/// A small deterministic generator (splitmix64): the tests need no entropy.
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number in `0..n`, `n > 0`.
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    pub(crate) fn below_usize(&mut self, n: usize) -> usize {
        usize::try_from(self.below(n as u64)).expect("below n fits")
    }

    /// True with probability `percent / 100`.
    pub(crate) fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// Every version of every key: `None` is a removal.
/// The values a key took, `(version, value)`, in version order.
type History = Vec<(Version, Option<Vec<u8>>)>;

#[derive(Default)]
pub(crate) struct Model {
    keys: BTreeMap<Vec<u8>, History>,
}

impl Model {
    pub(crate) fn apply(&mut self, version: Version, batch: &Batch) {
        for op in &batch.ops {
            match op {
                crate::batch::Op::Put(key, value) => {
                    self.set(key.clone(), version, Some(value.clone()));
                }
                crate::batch::Op::Clear(key) => self.set(key.clone(), version, None),
                crate::batch::Op::ClearRange(range) => {
                    let keys: Vec<Vec<u8>> = self
                        .keys
                        .keys()
                        .filter(|key| range.holds(key))
                        .cloned()
                        .collect();
                    for key in keys {
                        self.set(key, version, None);
                    }
                }
            }
        }
    }

    fn set(&mut self, key: Vec<u8>, version: Version, value: Option<Vec<u8>>) {
        let history = self.keys.entry(key).or_default();
        match history.last_mut() {
            Some(last) if last.0 == version => last.1 = value,
            _ => history.push((version, value)),
        }
    }

    pub(crate) fn get(&self, key: &[u8], version: Version) -> Option<Vec<u8>> {
        let history = self.keys.get(key)?;
        let at = history.partition_point(|(v, _)| *v <= version);
        history.get(at.checked_sub(1)?)?.1.clone()
    }

    pub(crate) fn state(&self, version: Version) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.keys
            .keys()
            .filter_map(|key| Some((key.clone(), self.get(key, version)?)))
            .collect()
    }
}

/// The two shapes the tests run: small pages for deep trees, and pages with
/// room for more.
pub(crate) fn small_config() -> Config {
    Config {
        page_size: 512,
        max_key: 12,
        max_value: 20,
        cache_bytes: 0,
    }
}

fn wide_config() -> Config {
    Config {
        page_size: 1024,
        max_key: 24,
        max_value: 60,
        cache_bytes: 0,
    }
}

pub(crate) fn engine(config: &Config) -> Engine<MemPages> {
    let limits = Limits::new(config).expect("a valid configuration");
    Engine::new(Tree::create(MemPages::default(), limits, 0))
}

/// A key from a small alphabet, so that keys are often prefixes of each
/// other; the empty key and keys at the size limit come up.
fn key(rng: &mut Rng, max: usize) -> Vec<u8> {
    let len = match rng.below(10) {
        0 => 0,
        1 => max,
        _ => 1 + rng.below_usize(4.min(max)),
    };
    (0..len)
        .map(|_| [0, 1, 2, 0xff][rng.below_usize(4)])
        .collect()
}

fn value(rng: &mut Rng, max: usize) -> Vec<u8> {
    let len = if rng.chance(10) {
        max
    } else {
        rng.below_usize(max + 1)
    };
    (0..len)
        .map(|_| u8::try_from(rng.below(256)).expect("a byte"))
        .collect()
}

pub(crate) fn batch(rng: &mut Rng, config: &Config) -> Batch {
    let mut batch = Batch::new();
    let ops = match rng.below(10) {
        0 => 0,
        1 => 100 + rng.below_usize(200),
        _ => 1 + rng.below_usize(12),
    };
    for _ in 0..ops {
        match rng.below(20) {
            0 => {
                let (a, b) = (key(rng, config.max_key), key(rng, config.max_key));
                let (a, b) = if a <= b { (a, b) } else { (b, a) };
                match rng.below(3) {
                    0 => batch.clear_range(a..b),
                    1 => batch.clear_range(a..=b),
                    _ => batch.clear_range(a..),
                };
            }
            1..=5 => {
                batch.clear(key(rng, config.max_key));
            }
            _ => {
                batch.put(key(rng, config.max_key), value(rng, config.max_value));
            }
        }
    }
    batch
}

/// Read everything at `version` in pages of `limit`.
fn scan_all(
    engine: &mut Engine<MemPages>,
    from: Vec<u8>,
    version: Version,
    limit: usize,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    let mut next = Some(from);
    while let Some(start) = next {
        let page = block_on(engine.scan(start.., version, limit)).expect("scan");
        assert!(page.entries.len() <= limit);
        out.extend(page.entries);
        next = page.next;
    }
    out
}

fn compare(engine: &mut Engine<MemPages>, model: &Model, rng: &mut Rng, config: &Config) {
    let (horizon, applied) = (engine.horizon(), engine.applied());
    for _ in 0..6 {
        let v = horizon + rng.below(applied - horizon + 1);
        let k = key(rng, config.max_key);
        assert_eq!(
            block_on(engine.get(&k, v)).expect("get"),
            model.get(&k, v),
            "get {k:?} at {v}"
        );
    }
    // The oldest version, the newest, and one in between: the edges are
    // where a purge or a collection that goes too far shows.
    for v in [horizon, applied, horizon + rng.below(applied - horizon + 1)] {
        let limit = 1 + rng.below_usize(20);
        let from = key(rng, config.max_key);
        let want: Vec<_> = model
            .state(v)
            .into_iter()
            .filter(|(k, _)| *k >= from)
            .collect();
        assert_eq!(scan_all(engine, from, v, limit), want, "scan at {v}");
    }
    // A bounded scan with an inclusive end.
    let v = horizon + rng.below(applied - horizon + 1);
    let (a, b) = (key(rng, config.max_key), key(rng, config.max_key));
    let page = block_on(engine.scan(a.clone()..=b.clone(), v, usize::MAX)).expect("scan");
    let want: Vec<_> = model
        .state(v)
        .into_iter()
        .filter(|(k, _)| *k >= a && *k <= b)
        .collect();
    assert_eq!(page.entries, want);
    assert_eq!(page.next, None);
    // Versions that cannot be answered are refused with the reason.
    if horizon > 0 {
        assert!(matches!(
            block_on(engine.get(b"", horizon - 1)),
            Err(ReadError::BelowHorizon { .. })
        ));
    }
    assert!(matches!(
        block_on(engine.get(b"", applied + 1)),
        Err(ReadError::NotApplied { .. })
    ));
}

/// One run of random batches. `window`: how far behind the last version the
/// horizon follows, `None` to keep every version.
fn run(seed: u64, config: &Config, batches: usize, window: Option<u64>) -> crate::tree::Stats {
    let mut rng = Rng::new(seed);
    let mut engine = engine(config);
    let mut model = Model::default();
    let mut version = 0;
    for _ in 0..batches {
        version += 1 + rng.below(3);
        let batch = batch(&mut rng, config);
        block_on(engine.apply(version, &batch)).expect("apply");
        model.apply(version, &batch);
        if let Some(window) = window
            && rng.chance(50)
        {
            let target = version.saturating_sub(window).max(engine.horizon());
            engine.set_horizon(target).expect("horizon");
        }
        if let Err(error) = block_on(engine.check_invariants()) {
            panic!("seed {seed}, version {version}: {error}");
        }
        compare(&mut engine, &model, &mut rng, config);
    }
    engine.tree.stats
}

/// Every kind of reorganization happened in a set of runs.
fn all_happened(stats: &[crate::tree::Stats], horizon: bool) {
    let sum = |f: fn(&crate::tree::Stats) -> u64| stats.iter().map(f).sum::<u64>();
    assert!(sum(|s| s.version_splits) > 0, "no version split");
    assert!(sum(|s| s.key_splits) > 0, "no key split");
    assert!(sum(|s| s.merges) > 0, "no merge");
    assert!(sum(|s| s.root_grows) > 0, "no root grew");
    assert!(sum(|s| s.root_shrinks) > 0, "no root shrank");
    assert!(
        sum(|s| s.freed_at_once) > 0,
        "no node freed inside its batch"
    );
    if horizon {
        assert!(sum(|s| s.purged) > 0, "no purge");
        assert!(sum(|s| s.collected) > 0, "no dead node collected");
    }
}

#[test]
fn random_batches_match_the_model_small_pages() {
    let stats: Vec<_> = (0..40)
        .map(|seed| run(seed, &small_config(), 60, None))
        .collect();
    all_happened(&stats, false);
}

#[test]
fn random_batches_match_the_model_wide_pages() {
    let stats: Vec<_> = (100..130)
        .map(|seed| run(seed, &wide_config(), 60, None))
        .collect();
    all_happened(&stats, false);
}

#[test]
fn random_batches_match_the_model_with_a_moving_horizon() {
    let stats: Vec<_> = (200..240)
        .map(|seed| run(seed, &small_config(), 80, Some(10)))
        .collect();
    all_happened(&stats, true);
}

#[test]
fn an_empty_batch_moves_the_version() {
    let mut engine = engine(&small_config());
    block_on(engine.apply(5, &Batch::new())).expect("apply");
    assert_eq!(engine.applied(), 5);
    assert_eq!(block_on(engine.get(b"a", 3)).expect("get"), None);
}

#[test]
fn versions_and_sizes_are_checked() {
    let config = small_config();
    let mut engine = engine(&config);
    let mut batch = Batch::new();
    batch.put(vec![0; config.max_key + 1], "v");
    assert!(matches!(
        block_on(engine.apply(1, &batch)),
        Err(crate::ApplyError::KeyTooLarge { .. })
    ));
    let mut batch = Batch::new();
    batch.put("k", vec![0; config.max_value + 1]);
    assert!(matches!(
        block_on(engine.apply(1, &batch)),
        Err(crate::ApplyError::ValueTooLarge { .. })
    ));
    block_on(engine.apply(2, &Batch::new())).expect("apply");
    assert!(matches!(
        block_on(engine.apply(2, &Batch::new())),
        Err(crate::ApplyError::NotIncreasing { .. })
    ));
    assert!(matches!(
        block_on(engine.apply(u64::MAX, &Batch::new())),
        Err(crate::ApplyError::ReservedVersion)
    ));
    assert_eq!(
        engine.set_horizon(3),
        Err(HorizonError::PastApplied {
            version: 3,
            applied: 2
        })
    );
    engine.set_horizon(2).expect("horizon");
    assert_eq!(
        engine.set_horizon(1),
        Err(HorizonError::Backward {
            version: 1,
            horizon: 2
        })
    );
}

/// Overwrite a fixed set of keys for a long time with the horizon a fixed
/// window behind: once the window is full, the pages in use stop growing.
#[test]
fn space_stops_growing_once_the_window_is_full() {
    let config = small_config();
    let mut engine = engine(&config);
    let mut rng = Rng::new(7);
    let keys: u64 = 400;
    let window: u64 = 50;
    let key_of = |k: u64| k.to_be_bytes()[5..].to_vec();
    // Load every key once.
    let mut batch = Batch::new();
    for k in 0..keys {
        batch.put(key_of(k), vec![1; 8]);
    }
    block_on(engine.apply(1, &batch)).expect("load");
    let mut peaks = Vec::new();
    let mut peak = 0;
    for version in 2..=1_200 {
        let mut batch = Batch::new();
        for _ in 0..20 {
            let value = vec![
                u8::try_from(version % 251).expect("a byte");
                rng.below_usize(config.max_value + 1)
            ];
            batch.put(key_of(rng.below(keys)), value);
        }
        block_on(engine.apply(version, &batch)).expect("apply");
        engine
            .set_horizon(version.saturating_sub(window).max(1))
            .expect("horizon");
        peak = peak.max(engine.tree.pages.in_use());
        if version % 200 == 0 {
            peaks.push(peak);
            peak = 0;
        }
    }
    block_on(engine.check_invariants()).expect("invariants");
    // Each window of 200 versions: the peak of the last ones is no higher
    // than the peak of the first full one, give or take a few pages.
    println!("peaks of pages in use, by 200 versions: {peaks:?}");
    let first = peaks[1];
    for (at, later) in peaks.iter().enumerate().skip(2) {
        assert!(
            *later <= first + first / 20,
            "peaks {peaks:?}: window {at} grew"
        );
    }
    // The dead queue holds only what the window still reads, and a little
    // debt: it does not grow either.
    let waiting = engine.tree.state.dead.len();
    assert!(
        waiting < first,
        "{waiting} dead nodes wait, {first} pages in use"
    );
}

/// A horizon that jumps far frees a backlog of dead nodes: each batch frees
/// more than it allocates until the backlog is paid, with no background task.
#[test]
fn a_backlog_of_dead_nodes_shrinks_with_every_batch() {
    let config = small_config();
    let mut engine = engine(&config);
    let mut rng = Rng::new(11);
    for version in 1..=300 {
        let mut batch = Batch::new();
        for _ in 0..10 {
            batch.put(
                key(&mut rng, config.max_key),
                value(&mut rng, config.max_value),
            );
        }
        block_on(engine.apply(version, &batch)).expect("apply");
    }
    let applied = engine.applied();
    engine.set_horizon(applied).expect("horizon");
    let eligible = |engine: &Engine<MemPages>| {
        let horizon = engine.horizon();
        engine
            .tree
            .state
            .dead
            .iter()
            .filter(|(death, _)| *death <= horizon)
            .count()
    };
    let mut before = eligible(&engine);
    assert!(before > 100, "a backlog to pay: {before}");
    let mut version = applied;
    while before > 0 {
        version += 1;
        let mut batch = Batch::new();
        for _ in 0..10 {
            batch.put(
                key(&mut rng, config.max_key),
                value(&mut rng, config.max_value),
            );
        }
        block_on(engine.apply(version, &batch)).expect("apply");
        let after = eligible(&engine);
        assert!(after < before, "the backlog went from {before} to {after}");
        before = after;
    }
    block_on(engine.check_invariants()).expect("invariants");
}

/// A node that fills with entries the horizon passed drops them before it
/// splits: with the horizon right behind, overwrites of one key never split
/// its leaf.
#[test]
fn a_full_node_drops_what_the_horizon_passed_before_it_splits() {
    let config = small_config();
    let mut engine = engine(&config);
    let mut batch = Batch::new();
    for k in 0..100_u8 {
        batch.put(vec![k], vec![0; 8]);
    }
    block_on(engine.apply(1, &batch)).expect("load");
    let before = engine.tree.stats;
    for version in 2..200 {
        let mut batch = Batch::new();
        batch.put(vec![50], vec![1; 8]);
        block_on(engine.apply(version, &batch)).expect("apply");
        engine.set_horizon(version).expect("horizon");
    }
    let after = engine.tree.stats;
    assert_eq!(
        after.version_splits, before.version_splits,
        "a split the purge should have avoided"
    );
    assert!(after.purged > before.purged);
    block_on(engine.check_invariants()).expect("invariants");
}

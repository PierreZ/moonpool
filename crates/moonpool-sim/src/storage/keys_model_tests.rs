//! The keys of a file image against a plain model that shares no code with
//! [`KeyMap`](super::keys::KeyMap): the content of the bytes.
//!
//! Every word (4 bytes) that the test writes holds the number of its write.
//! So the content of a byte says which write put it there, and the key that
//! byte must carry is the key that the write gave it. A random program
//! writes with and without keys, truncates, grows, syncs, fails writebacks,
//! drops the cache, and crashes with every crash outcome. After each step,
//! in the visible and in the durable image, every byte of a sector with no
//! damage mark must carry the key of the write whose content it holds. A
//! damaged sector holds torn or lost content: its bytes may carry the key
//! of any write that covered them, or none, and the engine counts the
//! damage against that key.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use super::faults::{CrashOutcome, SECTOR_SIZE};
use super::image::{FileImage, SyncPoint};
use super::keys::{Key, KeyMap};
use crate::sim::rng::{reset_sim_rng, set_sim_seed};
use crate::storage::StorageConfiguration;

/// The largest file the program makes.
const MAX_LEN: u64 = 6 * SECTOR_SIZE as u64;

/// The test's own draws, apart from the simulation's stream.
struct Draws(u64);

impl Draws {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound.max(1)
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    /// A word-aligned range inside `0..limit`, possibly empty.
    fn words(&mut self, limit: u64) -> Range<u64> {
        let a = self.below(limit / 4 + 1) * 4;
        let b = self.below(limit / 4 + 1) * 4;
        a.min(b)..a.max(b)
    }
}

/// What the model knows: the keys each write gave, and every key a byte
/// ever had (for damaged sectors).
#[derive(Default)]
struct Model {
    /// For each write number, its keyed ranges.
    writes: BTreeMap<u32, Vec<(Range<u64>, Key)>>,
    /// For each byte, the keys of every write that covered it.
    history: BTreeMap<u64, BTreeSet<Option<Key>>>,
    /// The bytes of every sector that a crash lost or tore. Such a byte
    /// holds fill or torn content and keeps the key of the write that the
    /// crash took, so the damage is charged to that write. A write to
    /// another part of the sector clears its damage mark, and a later crash
    /// can bring the torn content back, so the model checks these bytes
    /// like damaged ones from then on.
    torn: BTreeSet<u64>,
}

impl Model {
    /// The key a byte must carry when it holds the word `word` of a write.
    fn key_of(&self, word: u32, offset: u64) -> Result<Option<Key>, ()> {
        if word == 0 {
            // The zero fill: no write put it there.
            return Ok(None);
        }
        let keys = self.writes.get(&word).ok_or(())?;
        Ok(keys
            .iter()
            .find(|(range, _)| range.contains(&offset))
            .map(|(_, key)| *key))
    }

    fn check(&self, bytes: &[u8], keys: &KeyMap, image: &FileImage, what: &str, step: usize) {
        assert!(
            !keys.has_gap(0..0),
            "an empty range has no gap ({what}, step {step})"
        );
        if let Some((last, _)) = keys.runs().last() {
            assert!(
                last.end <= bytes.len() as u64,
                "{what}: a key past the end of the file at step {step}: {last:?} > {}",
                bytes.len()
            );
        }
        let mut per_byte = vec![None; bytes.len()];
        for (range, key) in keys.runs() {
            for at in range {
                if let Some(slot) = per_byte.get_mut(usize::try_from(at).expect("a small offset")) {
                    *slot = Some(key);
                }
            }
        }
        for (index, word) in bytes.chunks(4).enumerate() {
            let offset = index as u64 * 4;
            let sector = offset / SECTOR_SIZE as u64;
            let carried = &per_byte[index * 4..index * 4 + word.len()];
            let number =
                (word.len() == 4).then(|| u32::from_le_bytes([word[0], word[1], word[2], word[3]]));
            let expected = number.map(|number| self.key_of(number, offset));
            if image.damage_marked(sector) || self.torn.contains(&offset) {
                let allowed = self.history.get(&offset);
                for key in carried {
                    assert!(
                        key.is_none() || allowed.is_some_and(|keys| keys.contains(key)),
                        "{what}: damaged byte {offset} carries {key:?}, which no write gave it \
                         (step {step})"
                    );
                }
                continue;
            }
            let Some(Ok(expected)) = expected else {
                panic!(
                    "{what}: undamaged word at {offset} holds {word:?}, which no write put there \
                     (step {step})"
                );
            };
            for (at, key) in carried.iter().enumerate() {
                assert_eq!(
                    *key,
                    expected,
                    "{what}: byte {} of an undamaged sector carries the wrong key (step {step})",
                    offset + at as u64
                );
            }
        }
    }
}

fn crash_config(draws: &mut Draws) -> StorageConfiguration {
    let mut probability = |percent: u64| {
        f64::from(u32::try_from(draws.below(percent + 1)).expect("a percent")) / 100.0
    };
    StorageConfiguration {
        clean_crash_probability: probability(30),
        correlated_rollback_probability: probability(40),
        crash_lost_probability: probability(30),
        crash_latent_fault_probability: probability(20),
        shorn_write_probability: probability(30),
        length_survives_crash_probability: probability(100),
        barrier_violation_probability: 0.0,
        ..StorageConfiguration::fast_local()
    }
}

fn every_sector(_sector: u64) -> f64 {
    1.0
}

/// One write of a random range with a few random keys: the content of each
/// word is the write's number.
fn keyed_write(
    draws: &mut Draws,
    image: &mut FileImage,
    model: &mut Model,
    number: u32,
    next_key: &mut Key,
) {
    let range = draws.words(MAX_LEN);
    if range.is_empty() {
        return;
    }
    let mut keys = Vec::new();
    if draws.chance(70) {
        for _ in 0..=draws.below(2) {
            let inner = draws.words(range.end - range.start);
            let inner = range.start + inner.start..range.start + inner.end;
            let clash = keys
                .iter()
                .any(|(r, _): &(Range<u64>, Key)| r.start < inner.end && inner.start < r.end);
            if !inner.is_empty() && !clash {
                keys.push((inner, *next_key));
                *next_key += 1;
            }
        }
    }
    let data: Vec<u8> = (range.start..range.end)
        .step_by(4)
        .flat_map(|_| number.to_le_bytes())
        .collect();
    image.write(range.start, &data);
    image.rekey(range.clone(), &keys);
    for at in range {
        let key = keys
            .iter()
            .find(|(r, _)| r.contains(&at))
            .map(|(_, key)| *key);
        model.history.entry(at).or_default().insert(key);
    }
    model.writes.insert(number, keys);
}

fn run(seed: u64) {
    reset_sim_rng();
    set_sim_seed(seed);
    let mut draws = Draws(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut image = FileImage::new(0, seed, false);
    let mut model = Model::default();
    let mut next_write = 1_u32;
    let mut next_key: Key = 1;
    let mut syncs: Vec<SyncPoint> = Vec::new();
    for step in 0..400 {
        let op = draws.below(20);
        if std::env::var_os("KEYS_TRACE").is_some() {
            eprintln!(
                "seed {seed} step {step}: op {op} size {} durable {} keys {:?} durable keys {:?}",
                image.size(),
                image.durable_bytes().len(),
                image.keys().runs().collect::<Vec<_>>(),
                image.durable_keys().runs().collect::<Vec<_>>()
            );
        }
        match op {
            0..=8 => {
                let number = next_write;
                next_write += 1;
                keyed_write(&mut draws, &mut image, &mut model, number, &mut next_key);
            }
            9 => image.set_len(draws.below(MAX_LEN / 4 + 1) * 4),
            // A sync completes at once, or a few steps after it was issued.
            10 | 11 => syncs.push(image.sync_point(None)),
            12 => {
                let range = draws.words(image.size().max(4));
                let len = usize::try_from(range.end - range.start).expect("a small range");
                syncs.push(image.sync_point(Some((range.start, len))));
            }
            13 | 14 => {
                // The syncs in flight die with the machine.
                syncs.clear();
                let config = crash_config(&mut draws);
                let report = image.crash("model", &config, false, &every_sector);
                for resolution in &report.resolutions {
                    // A latent fault on a sector that held nothing durable is
                    // a torn write too: the crash drops its keys.
                    let torn = match resolution.outcome {
                        CrashOutcome::Lost | CrashOutcome::Shorn => true,
                        CrashOutcome::LatentFault => !resolution.held,
                        CrashOutcome::KeptOld | CrashOutcome::KeptNew => false,
                    };
                    if torn {
                        let start = resolution.sector * SECTOR_SIZE as u64;
                        model.torn.extend(start..start + SECTOR_SIZE as u64);
                    }
                }
            }
            15 => {
                syncs.clear();
                image.keep_cache("model", false);
            }
            16 => {
                image.fail_writeback(draws.chance(50), &|_| 1.0);
            }
            17 => {
                image.drop_cache(&|_| 1.0);
            }
            18 => image.allocate(draws.below(MAX_LEN / 4 + 1) * 4),
            _ => {
                // A sector rewritten with no key at all.
                let at = draws.below(image.size() / 4 + 1) * 4;
                let number = next_write;
                next_write += 1;
                image.write(at, &number.to_le_bytes());
                image.rekey(at..at + 4, &[]);
                for byte in at..at + 4 {
                    model.history.entry(byte).or_default().insert(None);
                }
                model.writes.insert(number, Vec::new());
            }
        }
        if !syncs.is_empty() && draws.chance(60) {
            let at = usize::try_from(draws.below(syncs.len() as u64)).expect("a small index");
            let point = syncs.remove(at);
            image.sync(&point, &StorageConfiguration::fast_local(), &every_sector);
        }
        model.check(
            &image.visible_bytes(),
            image.keys(),
            &image,
            "visible",
            step,
        );
        model.check(
            &image.durable_bytes(),
            image.durable_keys(),
            &image,
            "durable",
            step,
        );
    }
}

/// Sixteen tests of two seeds each, so they run side by side and each one
/// stays well inside the test time limit on a slow runner.
fn run_seeds(first: u64) {
    for seed in first..first + 2 {
        run(seed);
    }
}

#[test]
fn the_keys_follow_the_bytes_seeds_0_and_1() {
    run_seeds(0);
}

#[test]
fn the_keys_follow_the_bytes_seeds_2_and_3() {
    run_seeds(2);
}

#[test]
fn the_keys_follow_the_bytes_seeds_4_and_5() {
    run_seeds(4);
}

#[test]
fn the_keys_follow_the_bytes_seeds_6_and_7() {
    run_seeds(6);
}

#[test]
fn the_keys_follow_the_bytes_seeds_8_and_9() {
    run_seeds(8);
}

#[test]
fn the_keys_follow_the_bytes_seeds_10_and_11() {
    run_seeds(10);
}

#[test]
fn the_keys_follow_the_bytes_seeds_12_and_13() {
    run_seeds(12);
}

#[test]
fn the_keys_follow_the_bytes_seeds_14_and_15() {
    run_seeds(14);
}

#[test]
fn the_keys_follow_the_bytes_seeds_16_and_17() {
    run_seeds(16);
}

#[test]
fn the_keys_follow_the_bytes_seeds_18_and_19() {
    run_seeds(18);
}

#[test]
fn the_keys_follow_the_bytes_seeds_20_and_21() {
    run_seeds(20);
}

#[test]
fn the_keys_follow_the_bytes_seeds_22_and_23() {
    run_seeds(22);
}

#[test]
fn the_keys_follow_the_bytes_seeds_24_and_25() {
    run_seeds(24);
}

#[test]
fn the_keys_follow_the_bytes_seeds_26_and_27() {
    run_seeds(26);
}

#[test]
fn the_keys_follow_the_bytes_seeds_28_and_29() {
    run_seeds(28);
}

#[test]
fn the_keys_follow_the_bytes_seeds_30_and_31() {
    run_seeds(30);
}

//! The numbers of the website's pages (site rebuild, step 6): what each
//! fault surface changes, counted over a fixed range of seeds.
//!
//! Each page of the sections has a part "The numbers". Its figures come
//! from these tests, never from a hand. Each test runs the same seeds under
//! one set of chaos surfaces, with and without the planted bug of the
//! register, and writes one file of `website/site/src/runs/numbers/`. It
//! fails when what it wrote differs from what was there, so CI fails on a
//! stale file. Run the tests again locally to accept the new numbers, and
//! commit them. One test per row, so the rows run side by side.
//!
//! No figure here is a target: a test records what the seeds do. The one
//! thing asserted is what must hold for every seed: one seed gives one print.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use moonpool_wasm_demo::engine::HINT_STRUCK;
use moonpool_wasm_demo::register::CHECKS;
use moonpool_wasm_demo::{ChaosSet, RunConfig, run};
use serde::Serialize;

/// The first seed of the range.
const FIRST: u64 = 1;
/// How many seeds each row runs.
const SEEDS: u64 = 100;

/// One set of chaos surfaces, over the seeds of the range.
#[derive(Serialize)]
struct Row {
    /// The name the pages use to find the row.
    name: &'static str,
    /// The first seed.
    first: u64,
    /// How many seeds ran.
    seeds: u64,
    /// The chaos surfaces that are on.
    chaos: ChaosSet,
    /// `ChaosMode::Swarm` on the network and storage surfaces.
    swarm: bool,
    /// The faults the simulator injected, summed over the seeds.
    faults: usize,
    /// The seeds with one fault or more.
    seeds_with_faults: usize,
    /// With the planted bug: the seeds that broke the invariant.
    bug_found: usize,
    /// Without the bug: the seeds that failed.
    failed: usize,
    /// For each check of the register, the seeds that hit it (no bug).
    checks: Vec<(String, usize)>,
    /// The checks that one seed or more hit (no bug).
    checks_hit: usize,
    /// The different prints of the runs (no bug).
    prints: usize,
}

fn set(network: bool, storage: bool, reboots: bool) -> ChaosSet {
    ChaosSet {
        network,
        storage,
        reboots,
    }
}

fn config(seed: u64, chaos: ChaosSet, swarm: bool, bug: bool) -> RunConfig {
    RunConfig {
        seed,
        chaos,
        swarm,
        bug,
        ..RunConfig::default()
    }
}

fn row(name: &'static str, chaos: ChaosSet, swarm: bool) -> Row {
    let mut out = Row {
        name,
        first: FIRST,
        seeds: SEEDS,
        chaos,
        swarm,
        faults: 0,
        seeds_with_faults: 0,
        bug_found: 0,
        failed: 0,
        checks: CHECKS.iter().map(|c| ((*c).to_string(), 0)).collect(),
        checks_hit: 0,
        prints: 0,
    };
    let mut prints = BTreeSet::new();
    for seed in FIRST..FIRST + SEEDS {
        let clean =
            run(&config(seed, chaos, swarm, false)).expect("the configs of the site are valid");
        out.faults += clean.faults.len();
        out.seeds_with_faults += usize::from(!clean.faults.is_empty());
        out.failed += usize::from(!clean.report.passed);
        for (check, count) in &mut out.checks {
            let hit = clean
                .assertions
                .iter()
                .any(|a| a.msg == *check && a.passes > 0);
            *count += usize::from(hit);
        }
        prints.insert((clean.fingerprint.events, clean.fingerprint.draws));
        let buggy =
            run(&config(seed, chaos, swarm, true)).expect("the configs of the site are valid");
        out.bug_found += usize::from(!buggy.report.passed);
    }
    out.checks_hit = out.checks.iter().filter(|(_, n)| *n > 0).count();
    out.prints = prints.len();
    out
}

/// Write one file of the numbers; fail when it was stale.
fn record(name: &str, value: &impl Serialize) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../website/site/src/runs/numbers")
        .join(format!("{name}.json"));
    let fresh = serde_json::to_string(value).expect("the numbers serialize to JSON") + "\n";
    if fs::read_to_string(&path).unwrap_or_default() != fresh {
        fs::create_dir_all(path.parent().expect("the file is in a folder"))
            .expect("make the folder of the numbers");
        fs::write(&path, &fresh).expect("write the numbers of the site");
        panic!(
            "stale numbers, now written again (commit them): {}",
            path.display()
        );
    }
}

#[test]
fn numbers_with_no_chaos() {
    record("none", &row("none", set(false, false, false), false));
}

#[test]
fn numbers_with_network_faults() {
    record("network", &row("network", set(true, false, false), false));
}

#[test]
fn numbers_with_reboots() {
    record("reboots", &row("reboots", set(false, false, true), false));
}

#[test]
fn numbers_with_storage_faults_and_reboots() {
    record("storage", &row("storage", set(false, true, true), false));
}

#[test]
fn numbers_with_every_surface() {
    record("all", &row("all", set(true, true, true), false));
}

#[test]
fn numbers_with_swarm() {
    record("swarm", &row("swarm", set(true, true, true), true));
}

/// The same seeds, each one run two times: the two runs have one print.
#[derive(Serialize)]
struct Twice {
    first: u64,
    seeds: u64,
    /// The seeds whose two runs had the same print.
    same: usize,
    /// The different prints over the seeds.
    prints: usize,
    /// The events of all the first runs.
    events: usize,
}

#[test]
fn numbers_of_one_seed_run_two_times() {
    let mut out = Twice {
        first: FIRST,
        seeds: SEEDS,
        same: 0,
        prints: 0,
        events: 0,
    };
    let mut prints = BTreeSet::new();
    for seed in FIRST..FIRST + SEEDS {
        let chaos = set(true, true, true);
        let one = run(&config(seed, chaos, false, false)).expect("the config is valid");
        let two = run(&config(seed, chaos, false, false)).expect("the config is valid");
        assert_eq!(
            one.fingerprint, two.fingerprint,
            "seed {seed} gave two prints"
        );
        out.same += usize::from(one.events == two.events);
        out.events += one.events.len();
        prints.insert((one.fingerprint.events, one.fingerprint.draws));
    }
    out.prints = prints.len();
    record("determinism", &out);
}

/// The seeds that the planted bug turns red, each one run two times.
#[derive(Serialize)]
struct Replayed {
    first: u64,
    seeds: u64,
    /// The seeds that broke the invariant, with every surface on.
    red: usize,
    /// The red seeds whose second run broke it at the same event.
    red_again: usize,
}

#[test]
fn numbers_of_a_red_seed_run_two_times() {
    let mut out = Replayed {
        first: FIRST,
        seeds: SEEDS,
        red: 0,
        red_again: 0,
    };
    for seed in FIRST..FIRST + SEEDS {
        let chaos = set(true, true, true);
        let one = run(&config(seed, chaos, false, true)).expect("the config is valid");
        if one.report.passed {
            continue;
        }
        let two = run(&config(seed, chaos, false, true)).expect("the config is valid");
        assert_eq!(
            one.report.first_violation, two.report.first_violation,
            "seed {seed} broke the invariant at two places"
        );
        out.red += 1;
        out.red_again += usize::from(one.events == two.events);
    }
    record("replay", &out);
}

/// How often a reboot strikes at a `hint!` of the register.
#[derive(Serialize)]
struct Hints {
    first: u64,
    seeds: u64,
    /// For each hint label, the seeds where a reboot struck there.
    struck: Vec<(String, usize)>,
    /// The seeds with a strike at one hint or more.
    seeds_struck: usize,
    /// The same count with the reboots off: no injector, so no strike.
    seeds_struck_without_reboots: usize,
}

/// The labels of the hints where a reboot struck in one run.
fn strikes(config: &RunConfig) -> BTreeSet<String> {
    run(config)
        .expect("the config is valid")
        .events
        .iter()
        .filter(|e| e.name == HINT_STRUCK)
        .filter_map(|e| e.fields.get("label"))
        .filter_map(|l| l.as_str().map(str::to_string))
        .collect()
}

#[test]
fn numbers_of_the_hints() {
    let mut by_label: Vec<(String, usize)> = Vec::new();
    let mut out = Hints {
        first: FIRST,
        seeds: SEEDS,
        struck: Vec::new(),
        seeds_struck: 0,
        seeds_struck_without_reboots: 0,
    };
    for seed in FIRST..FIRST + SEEDS {
        let with = strikes(&config(seed, set(true, false, true), false, false));
        out.seeds_struck += usize::from(!with.is_empty());
        for label in with {
            match by_label.iter_mut().find(|(l, _)| *l == label) {
                Some((_, n)) => *n += 1,
                None => by_label.push((label, 1)),
            }
        }
        let without = strikes(&config(seed, set(true, false, false), false, false));
        out.seeds_struck_without_reboots += usize::from(!without.is_empty());
    }
    by_label.sort();
    out.struck = by_label;
    record("hints", &out);
}

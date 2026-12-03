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
//! thing asserted is what must hold for every seed: one seed gives one
//! print, and a seed that breaks the invariant breaks it at the same event
//! when it runs again.
//!
//! What a row counts:
//! - `fault_events`: every event that the simulator recorded for its chaos
//!   (`Run::faults`): a crash, a partition, and also the heal of the
//!   partition and the restart of the process. It is not a count of the
//!   faults that did damage.
//! - `reply_drops`: the `reply_dropped` events of the register. They come
//!   from the `buggify!` of the code under test, which stays on in every
//!   row, the row with no chaos surface too.
//! - `bug_found`: the seeds where the invariant of the register broke
//!   (`first_violation`). The count says that the seed found the bug; it
//!   does not say which fault, if any, caused it.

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
    /// The fault events of the simulator, summed over the seeds (no bug).
    fault_events: usize,
    /// The replies that the `buggify!` of the register dropped (no bug).
    reply_drops: usize,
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
        fault_events: 0,
        reply_drops: 0,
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
        out.fault_events += clean.faults.len();
        out.reply_drops += clean
            .events
            .iter()
            .filter(|e| e.name == "reply_dropped")
            .count();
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
        out.bug_found += usize::from(buggy.report.first_violation.is_some());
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
    let name = "storage-and-reboots";
    record(name, &row(name, set(false, true, true), false));
}

#[test]
fn numbers_with_every_surface() {
    record("all", &row("all", set(true, true, true), false));
}

#[test]
fn numbers_with_swarm() {
    record("swarm", &row("swarm", set(true, true, true), true));
}

/// The same seeds, each one run two times. The test fails when the two runs
/// of a seed differ, so the file holds only how much was compared.
#[derive(Serialize)]
struct Twice {
    first: u64,
    seeds: u64,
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
        assert_eq!(one.events, two.events, "seed {seed} gave two runs");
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
        if one.report.first_violation.is_none() {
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
    /// For each `hint!` of the register, the seeds where a reboot struck there.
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
    // Every `hint!` of the register has a row, a hint that no reboot struck too.
    let mut by_label: Vec<(String, usize)> = include_str!("../src/register.rs")
        .split("hint!(\"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .map(|label| (label.to_string(), 0))
        .collect();
    assert!(!by_label.is_empty(), "the register has hints");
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
            let row = by_label.iter_mut().find(|(l, _)| *l == label);
            let (_, n) = row.expect("a strike names a hint of the register");
            *n += 1;
        }
        let without = strikes(&config(seed, set(true, false, false), false, false));
        out.seeds_struck_without_reboots += usize::from(!without.is_empty());
    }
    by_label.sort();
    out.struck = by_label;
    record("hints", &out);
}

/// How many events of a run have this name.
fn named(run: &moonpool_wasm_demo::engine::Run, name: &str) -> usize {
    run.events.iter().filter(|e| e.name == name).count()
}

/// The simulated time of the seeds under one set of chaos surfaces.
#[derive(Serialize)]
struct Clock {
    /// The words of the page for the row.
    name: &'static str,
    /// The simulated time of the runs, each up to its last event, summed, in milliseconds.
    sim_ms: u64,
    /// The events of the runs.
    events: usize,
    /// The calls of the client that waited to the end of their timeout.
    timeouts: usize,
    /// The seeds with one such call or more.
    seeds_with_timeout: usize,
}

/// The simulated time of the same seeds, with no chaos surface and with each.
#[derive(Serialize)]
struct Clocks {
    first: u64,
    seeds: u64,
    rows: Vec<Clock>,
}

#[test]
fn numbers_of_the_clock() {
    let sets = [
        ("no chaos surface", set(false, false, false)),
        ("every surface", set(true, true, true)),
    ];
    let rows = sets.map(|(name, chaos)| {
        let mut row = Clock {
            name,
            sim_ms: 0,
            events: 0,
            timeouts: 0,
            seeds_with_timeout: 0,
        };
        for seed in FIRST..FIRST + SEEDS {
            let run = run(&config(seed, chaos, false, false)).expect("the config is valid");
            let timeouts = named(&run, "call_timed_out");
            row.sim_ms += run.report.sim_time_ms;
            row.events += run.events.len();
            row.timeouts += timeouts;
            row.seeds_with_timeout += usize::from(timeouts > 0);
        }
        row
    });
    record(
        "time",
        &Clocks {
            first: FIRST,
            seeds: SEEDS,
            rows: rows.into(),
        },
    );
}

/// The seeds where the `buggify!` of the register dropped a reply, or none.
#[derive(Serialize, Default)]
struct Site {
    /// Without the bug: the seeds of the group.
    seeds: usize,
    /// The replies that the site dropped in these seeds.
    drops: usize,
    /// The replies that the servers sent in these seeds.
    replies: usize,
    /// For each check of the register, the seeds of the group that hit it.
    checks: Vec<(String, usize)>,
    /// The checks that one seed or more of the group hit.
    checks_hit: usize,
    /// With the planted bug: the seeds of the group (by the drops of that run).
    seeds_with_bug: usize,
    /// With the planted bug: the seeds of the group that broke the invariant.
    bug_found: usize,
}

/// The one `buggify!` of the register, with no chaos surface: it is the only
/// fault of these runs that loses a message.
#[derive(Serialize)]
struct Buggify {
    first: u64,
    seeds: u64,
    /// The seeds where the site dropped one reply or more.
    dropped: Site,
    /// The seeds where it dropped none.
    quiet: Site,
}

#[test]
fn numbers_of_the_buggify_site() {
    let group = || Site {
        checks: CHECKS.iter().map(|c| ((*c).to_string(), 0)).collect(),
        ..Site::default()
    };
    let mut out = Buggify {
        first: FIRST,
        seeds: SEEDS,
        dropped: group(),
        quiet: group(),
    };
    let none = set(false, false, false);
    for seed in FIRST..FIRST + SEEDS {
        let clean = run(&config(seed, none, false, false)).expect("the config is valid");
        let drops = named(&clean, "reply_dropped");
        let site = if drops > 0 {
            &mut out.dropped
        } else {
            &mut out.quiet
        };
        site.seeds += 1;
        site.drops += drops;
        site.replies += clean
            .events
            .iter()
            .filter(|e| e.name == "msg_send" && e.fields.contains_key("to"))
            .filter(|e| {
                clean
                    .processes
                    .iter()
                    .any(|p| p.ip == e.source && p.role != "workload")
            })
            .count();
        for (check, count) in &mut site.checks {
            let hit = clean
                .assertions
                .iter()
                .any(|a| a.msg == *check && a.passes > 0);
            *count += usize::from(hit);
        }
        let buggy = run(&config(seed, none, false, true)).expect("the config is valid");
        let site = if named(&buggy, "reply_dropped") > 0 {
            &mut out.dropped
        } else {
            &mut out.quiet
        };
        site.seeds_with_bug += 1;
        site.bug_found += usize::from(buggy.report.first_violation.is_some());
    }
    for site in [&mut out.dropped, &mut out.quiet] {
        site.checks_hit = site.checks.iter().filter(|(_, n)| *n > 0).count();
    }
    record("buggify", &out);
}

/// What the invariant of the register saw, with the correct read or the bug.
#[derive(Serialize)]
struct Seen {
    /// The words of the page for the row.
    name: &'static str,
    /// The `write_committed` facts of the runs.
    writes: usize,
    /// The `read_returned` facts of the runs: each one is checked.
    reads: usize,
    /// The seeds where the invariant broke.
    broken: usize,
    /// The seeds that failed. A seed fails when its invariant breaks.
    failed: usize,
}

/// The invariant over the same seeds, every chaos surface on.
#[derive(Serialize)]
struct Invariants {
    first: u64,
    seeds: u64,
    rows: Vec<Seen>,
}

#[test]
fn numbers_of_the_invariant() {
    let rows = [("the correct read", false), ("the planted bug", true)].map(|(name, bug)| {
        let mut row = Seen {
            name,
            writes: 0,
            reads: 0,
            broken: 0,
            failed: 0,
        };
        for seed in FIRST..FIRST + SEEDS {
            let run =
                run(&config(seed, set(true, true, true), false, bug)).expect("the config is valid");
            row.writes += named(&run, "write_committed");
            row.reads += named(&run, "read_returned");
            row.broken += usize::from(run.report.first_violation.is_some());
            row.failed += usize::from(!run.report.passed);
        }
        row
    });
    record(
        "invariant",
        &Invariants {
            first: FIRST,
            seeds: SEEDS,
            rows: rows.into(),
        },
    );
}

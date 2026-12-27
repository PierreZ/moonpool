//! The recorded runs of the website's pages.
//!
//! A page with a live run shows its recorded runs first, so the page is
//! complete before the wasm engine loads and when it does not load. Then the
//! browser runs the same configs and gets the same runs. These files are
//! written by this test, never by hand: the test writes a file and fails
//! when what it wrote differs from what was there, so CI fails on a stale
//! file. Run the test again locally to accept the new runs, and commit them.
//!
//! No seed is written here. A page tells a story ("a reply is lost, and
//! Alice pays two times"), and the test takes the first seed, from 1, whose
//! run tells it. A change to the scenario moves the seed, not the story.

use std::fs;
use std::path::PathBuf;

use moonpool_wasm_demo::engine::Run;
use moonpool_wasm_demo::{ChaosSet, RunConfig, run};

/// No chaos surface: the `buggify!` of the bank is the only fault.
fn calm(seed: u64, bug: bool) -> RunConfig {
    RunConfig {
        seed,
        bug,
        chaos: ChaosSet {
            network: false,
            storage: false,
            reboots: false,
        },
        ..RunConfig::default()
    }
}

fn play(config: &RunConfig) -> Run {
    run(config).expect("the configs of the site are valid")
}

/// The index of the first event with this name.
fn first(run: &Run, name: &str) -> Option<usize> {
    run.events.iter().position(|e| e.name == name)
}

/// The story of the home page: the bank drops the reply of the first
/// transfer, the customer sends the transfer again and gets the second
/// reply, and with the bug Alice pays two times. Nothing else goes wrong
/// before that.
fn lost_reply_first(run: &Run) -> bool {
    let Some(done) = first(run, "transfer_done") else {
        return false;
    };
    let dropped = run.events[..done]
        .iter()
        .filter(|e| e.name == "reply_dropped")
        .count();
    dropped == 1 && !run.report.passed && first(run, "transfer_gave_up").is_none()
}

/// The runs of each page, by file name under `website/site/src/runs/`.
fn pages() -> Vec<(&'static str, Vec<RunConfig>)> {
    let seed = (1..1000)
        .find(|&s| lost_reply_first(&play(&calm(s, true))))
        .expect("in 1000 seeds, one loses the reply of the first transfer");
    vec![
        // The home page and the demo of the chapter "Simulation in the
        // Browser": the seed with the bug, then the same seed without it.
        ("home", vec![calm(seed, true), calm(seed, false)]),
    ]
}

fn page_json(configs: &[RunConfig]) -> String {
    let runs: Vec<String> = configs
        .iter()
        .map(|c| serde_json::to_string(&play(c)).expect("a run serializes to JSON"))
        .collect();
    // One run per line keeps a diff readable.
    format!("[\n{}\n]\n", runs.join(",\n"))
}

#[test]
fn page_runs_are_recorded() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../website/site/src/runs");
    let mut stale = Vec::new();
    for (name, configs) in pages() {
        let path = dir.join(format!("{name}.json"));
        let fresh = page_json(&configs);
        if fs::read_to_string(&path).unwrap_or_default() != fresh {
            fs::write(&path, &fresh).expect("write a recorded run of the site");
            stale.push(path.display().to_string());
        }
    }
    assert!(
        stale.is_empty(),
        "stale recorded runs, now written again (commit them): {stale:?}"
    );
}

#[test]
fn the_home_runs_tell_the_story_of_the_page() {
    let (_, configs) = pages().remove(0);
    let (bug, fixed) = (play(&configs[0]), play(&configs[1]));
    // With the bug the invariant breaks; the same seed without it passes,
    // and the bank reports the second copy of the transfer.
    assert!(!bug.report.passed && bug.report.first_violation.is_some());
    assert!(fixed.report.passed, "{:?}", fixed.report.violations);
    assert!(first(&fixed, "transfer_duplicate").is_some());
    assert!(bug.faults.is_empty() && fixed.faults.is_empty());
}

#[test]
fn one_config_records_the_same_bytes() {
    // The page compares a live run with the recorded one by its fingerprint:
    // that only holds if one config always gives the same bytes.
    for (_, configs) in pages() {
        assert_eq!(page_json(&configs), page_json(&configs));
    }
}

//! The exploration of the site's timeline exploration page (`/bugs/exploration/`).
//!
//! The explorer runs in process (`workers: 0`), the mode it has on wasm32,
//! so the tree here is the tree the browser draws. These tests check that
//! the tree and the journeys fit together for any seed, and write the
//! recorded exploration of the page in `website/site/src/runs/dungeon.json`,
//! with the replay of its farthest timeline in `dungeon-timeline.json`, and
//! the same number of runs with no explorer in `dungeon-seeds.json`.

use std::fs;
use std::path::PathBuf;

use moonpool_wasm_demo::dungeon::record::Journey;
use moonpool_wasm_demo::explore::{Exploration, ExploreConfig, explore, timeline};

/// A few seeds: every property below holds for any seed.
const SEEDS: [u64; 3] = [11, 2026, 77_777];

fn small(seed: u64) -> ExploreConfig {
    ExploreConfig {
        seed,
        runs: 150,
        ..ExploreConfig::default()
    }
}

/// The recipe of a node: the forks of its ancestors, then its own.
fn recipe(tree: &Exploration, mut i: usize) -> String {
    let mut forks = Vec::new();
    while let Some(fork) = &tree.nodes[i].fork {
        forks.push(fork.clone());
        i = tree.nodes[i]
            .parent
            .expect("a forked timeline has a parent");
    }
    forks.reverse();
    forks.join(" -> ")
}

fn marks_before(j: &Journey, draw: u64) -> Vec<(u64, &'static str, u32)> {
    j.marks
        .iter()
        .filter(|m| m.at <= draw)
        .map(|m| (m.at, m.what, m.floor))
        .collect()
}

#[test]
fn a_child_is_its_parent_up_to_the_fork() {
    for seed in SEEDS {
        let tree = explore(&small(seed)).expect("valid config");
        assert_eq!(tree.nodes.len(), 150, "seed {seed}: one node per timeline");
        assert!(tree.nodes[0].parent.is_none() && tree.nodes[0].fork.is_none());
        for (i, node) in tree.nodes.iter().enumerate().skip(1) {
            let p = node
                .parent
                .expect("every timeline but the root has a parent");
            assert!(p < i, "seed {seed}: a parent runs before its child");
            let parent = &tree.nodes[p];
            let fork = node.fork_at.expect("a child forks");
            assert!(
                fork >= parent.fork_at.unwrap_or(0) && fork <= parent.journey.end,
                "seed {seed}: node {i} forks inside its parent's own draws"
            );
            assert_eq!(
                marks_before(&node.journey, fork),
                marks_before(&parent.journey, fork),
                "seed {seed}: node {i} replays its parent up to draw {fork}"
            );
            for found in &node.found {
                assert!(found.0 > fork, "seed {seed}: node {i} finds after its fork");
            }
        }
    }
}

#[test]
fn a_timeline_replays_from_its_recipe() {
    for seed in SEEDS {
        let tree = explore(&small(seed)).expect("valid config");
        let deepest = (0..tree.nodes.len())
            .max_by_key(|&i| (tree.nodes[i].journey.floor, i))
            .expect("a tree has a root");
        for i in [0, tree.nodes.len() / 2, deepest] {
            let again = timeline(&ExploreConfig {
                recipe: Some(recipe(&tree, i)),
                ..small(seed)
            })
            .expect("a recipe of the tree replays");
            assert_eq!(
                again.journey, tree.nodes[i].journey,
                "seed {seed}: node {i}"
            );
            let floors = again.journey.marks.iter().filter(|m| m.what == "floor");
            assert_eq!(floors.count(), again.maps.len(), "one map per floor");
            for map in &again.maps {
                assert_eq!(map.rows.len(), 20, "the dungeon is 20 rows high");
                for step in map.path.windows(2) {
                    let (a, b) = (step[0], step[1]);
                    assert!(
                        a[0].abs_diff(b[0]) <= 1 && a[1].abs_diff(b[1]) <= 1,
                        "the player moves one tile at a time"
                    );
                }
            }
        }
    }
}

#[test]
fn without_forks_each_run_is_its_own_seed() {
    for seed in SEEDS {
        let plain = ExploreConfig {
            forks: false,
            ..small(seed)
        };
        let runs = explore(&plain).expect("valid config");
        assert_eq!(runs.nodes.len(), 150, "seed {seed}: one node per run");
        assert_eq!(runs.totals.expansions, 0, "seed {seed}: nothing forks");
        for (i, node) in runs.nodes.iter().enumerate() {
            assert!(node.parent.is_none() && node.fork.is_none() && node.fork_at.is_none());
            assert_eq!(node.seed, seed + i as u64, "seed {seed}: run {i}");
            assert_eq!(
                node.failed,
                node.journey.floor == runs.floors,
                "seed {seed}: run {i} fails when it reaches the treasure"
            );
        }
        // The first run is the root timeline of the exploration of that seed.
        let tree = explore(&small(seed)).expect("valid config");
        assert_eq!(runs.nodes[0].journey, tree.nodes[0].journey, "seed {seed}");
        assert!(tree.nodes.iter().all(|n| n.seed == seed));
        // A run replays from its own seed, with no recipe.
        let last = &runs.nodes[149];
        let again = timeline(&ExploreConfig {
            seed: last.seed,
            ..plain.clone()
        })
        .expect("a seed replays");
        assert_eq!(again.journey, last.journey, "seed {seed}: run 149");
    }
}

#[test]
fn a_bad_config_is_refused() {
    for runs in [0, 20_001] {
        let refused = explore(&ExploreConfig {
            runs,
            ..ExploreConfig::default()
        });
        assert!(refused.is_err(), "runs {runs} is refused");
    }
    let json = moonpool_wasm_demo::explore::explore_json(r#"{"seed": 1, "nope": 2}"#, None);
    assert!(
        json.contains("error"),
        "an unknown field is refused: {json}"
    );
}

/// The recorded exploration of the page: the page shows it before the wasm
/// loads. Its seed is the page's first seed; nothing here depends on what
/// that seed finds.
fn page() -> ExploreConfig {
    ExploreConfig {
        seed: 1,
        runs: 2000,
        ..ExploreConfig::default()
    }
}

/// The timeline the page selects first, as `dungeonFigures` of the site's
/// `run-model.js` picks it: the first that found the treasure, else the
/// first that reached the deepest floor.
fn farthest(tree: &Exploration) -> usize {
    tree.nodes.iter().position(|n| n.failed).unwrap_or_else(|| {
        let deepest = tree.nodes.iter().map(|n| n.journey.floor).max();
        tree.nodes
            .iter()
            .position(|n| Some(n.journey.floor) == deepest)
            .expect("a tree has a root")
    })
}

/// Write a recorded file of the site; true when it was stale.
fn record(name: &str, fresh: &str) -> bool {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../website/site/src/runs")
        .join(name);
    let stale = fs::read_to_string(&path).unwrap_or_default() != fresh;
    if stale {
        fs::write(&path, fresh).expect("write a recorded run of the site");
    }
    stale
}

#[test]
fn the_page_exploration_is_recorded() {
    let tree = explore(&page()).expect("valid config");
    let index = farthest(&tree);
    let replay = timeline(&ExploreConfig {
        recipe: Some(recipe(&tree, index)),
        ..page()
    })
    .expect("a recipe of the tree replays");
    assert_eq!(replay.journey, tree.nodes[index].journey);
    let fresh = serde_json::to_string(&tree).expect("a tree serializes") + "\n";
    let best = serde_json::json!({ "index": index, "timeline": replay }).to_string() + "\n";
    // The same number of runs with no explorer: the page compares the two.
    let plain = explore(&ExploreConfig {
        forks: false,
        ..page()
    })
    .expect("valid config");
    let seeds = serde_json::to_string(&plain).expect("the runs serialize") + "\n";
    // Every file, so one run of the test writes all that was stale.
    let stale = [
        record("dungeon.json", &fresh),
        record("dungeon-timeline.json", &best),
        record("dungeon-seeds.json", &seeds),
    ];
    assert!(
        !stale.contains(&true),
        "stale dungeon exploration, now written again (commit website/site/src/runs/dungeon*.json)"
    );
}

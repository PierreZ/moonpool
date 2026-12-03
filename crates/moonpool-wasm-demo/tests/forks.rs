//! The tree of timelines of the site's "Guide the search" page.
//!
//! The explorer runs in process (`workers: 0`), the mode it has on wasm32,
//! so the tree here is the tree the browser draws. These tests check the
//! tree for any seed, and write the recorded tree of the page in
//! `website/site/src/runs/forks.json`: the first seed whose first run passes
//! and whose tree holds the bug two forks deep.

use std::fs;
use std::path::PathBuf;

use moonpool_wasm_demo::forks::{Forks, ForksConfig, first_story, forks, forks_json};
use moonpool_wasm_demo::{RunConfig, run};

/// Every property below holds for any seed.
const SEEDS: std::ops::RangeInclusive<u64> = 1..=20;

fn tree(seed: u64) -> Forks {
    forks(&ForksConfig {
        seed,
        ..ForksConfig::default()
    })
    .expect("a valid config")
}

/// Run one line of a tree again with the engine of the site.
fn passed(tree: &Forks, line: usize) -> bool {
    let recipe = &tree.lines[line].recipe;
    run(&RunConfig {
        recipe: (!recipe.is_empty()).then(|| recipe.clone()),
        ..tree.run.clone()
    })
    .expect("a valid config")
    .report
    .passed
}

#[test]
fn a_child_forks_from_a_discovery_of_its_parent() {
    for seed in SEEDS {
        let tree = tree(seed);
        let root = &tree.lines[0];
        assert!(root.parent.is_none() && root.fork_at.is_none() && root.recipe.is_empty());
        assert_eq!(root.seed, seed.to_string());
        for (i, line) in tree.lines.iter().enumerate().skip(1) {
            let p = line.parent.expect("every line but the root has a parent");
            assert!(p < i, "seed {seed}: a parent runs before its child");
            let parent = &tree.lines[p];
            assert_eq!(line.depth, parent.depth + 1);
            let fork = line.fork_at.expect("a child forks");
            // The fork is at a discovery of the parent: the explorer starts a
            // new timeline nowhere else.
            let at: Vec<&_> = parent.found.iter().filter(|f| f.at == fork).collect();
            assert!(
                !at.is_empty(),
                "seed {seed}: line {i} forks at draw {fork}, where its parent found nothing"
            );
            // The cause is named only when one discovery is there.
            match at.as_slice() {
                [one] => assert_eq!(line.cause, one.what, "seed {seed}: line {i}"),
                _ => assert_eq!(line.cause, None, "seed {seed}: line {i}"),
            }
            assert!(
                line.recipe.starts_with(&parent.recipe) && line.recipe.ends_with(&line.seed),
                "seed {seed}: line {i} has the recipe of its parent, then its own seed"
            );
        }
    }
}

#[test]
fn the_engine_runs_each_line_again_from_its_recipe() {
    let mut bugs = 0;
    for seed in SEEDS {
        let tree = tree(seed);
        // Each line, the root included: the replay fails when the explorer
        // said that the line failed, and only then.
        for (i, line) in tree.lines.iter().enumerate() {
            assert_eq!(
                passed(&tree, i),
                !line.failed,
                "seed {seed}: line {i} ({})",
                line.recipe
            );
        }
        if let Some(bug) = tree.bug {
            bugs += 1;
            let line = &tree.lines[bug];
            let parent = line.parent.expect("the bug is in a fork");
            assert!(line.failed && !tree.lines[parent].failed);
        } else {
            assert!(
                tree.lines[0].failed || tree.lines.iter().all(|l| !l.failed),
                "seed {seed}: with no bug line, the root failed or no line did"
            );
        }
    }
    assert!(bugs > 0, "no seed of {SEEDS:?} has the bug in a fork");
}

#[test]
fn a_recipe_that_is_one_draw_off_is_another_timeline() {
    // The control of the replay: the recipe is what makes the bug come back.
    // With the last fork one draw sooner, the run is not the same run.
    let story = first_story(&ForksConfig::default(), 50)
        .expect("a valid config")
        .expect("a story");
    let recipe = &story.lines[story.bug.expect("a bug line")].recipe;
    let (head, last) = recipe.rsplit_once(" -> ").expect("two forks or more");
    let (count, seed) = last.split_once('@').expect("count@seed");
    let count: u64 = count.parse().expect("a count");
    let play = |recipe: String| {
        run(&RunConfig {
            recipe: Some(recipe),
            ..story.run.clone()
        })
        .expect("a valid config")
    };
    let same = play(recipe.clone());
    let moved = play(format!("{head} -> {}@{seed}", count - 1));
    assert!(!same.report.passed);
    assert_ne!(same.events, moved.events);
}

#[test]
fn one_seed_gives_one_tree_and_a_bad_config_is_refused() {
    assert_eq!(tree(3), tree(3));
    for bad in [
        r#"{"runs":0}"#,
        r#"{"runs":65}"#,
        r#"{"branching":5}"#,
        r#"{"depth":9}"#,
        r#"{"search":51}"#,
        r#"{"x":1}"#,
    ] {
        assert!(forks_json(bad).starts_with(r#"{"error""#), "{bad}");
    }
}

#[test]
fn a_search_gives_the_first_story_from_its_seed() {
    let story = first_story(&ForksConfig::default(), 50)
        .expect("a valid config")
        .expect("a story");
    let json = forks_json(r#"{"search":50}"#);
    assert_eq!(json, serde_json::to_string(&story).expect("a tree is JSON"));
    // The seeds before it are not stories: the search skipped them with cause.
    for seed in 1..story.config.seed {
        let tree = tree(seed);
        assert!(
            tree.bug.is_none_or(|b| tree.lines[b].depth < 2),
            "seed {seed}"
        );
    }
    // A search that ends with no story says so.
    assert!(forks_json(r#"{"search":1,"runs":1}"#).starts_with(r#"{"error""#));
}

#[test]
fn the_tree_of_the_page_is_recorded() {
    let story = first_story(&ForksConfig::default(), 50)
        .expect("a valid config")
        .expect("a seed of the first 50 has the bug two forks deep");
    let bug = story.bug.expect("the story has a bug line");
    assert!(!story.lines[0].failed && story.lines[bug].depth >= 2);
    let fresh = serde_json::to_string(&story).expect("a tree is JSON") + "\n";
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../website/site/src/runs/forks.json");
    let recorded = fs::read_to_string(&path).unwrap_or_default();
    if recorded != fresh {
        fs::write(&path, &fresh).expect("write the recorded tree of the site");
        panic!(
            "{} was stale: it is written again, commit it",
            path.display()
        );
    }
}

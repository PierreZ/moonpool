//! The exploration of the site's dungeon page: the frontier explorer of
//! `moonpool-explorer` on the [`dungeon`](crate::dungeon), in process.
//!
//! The explorer forks worker processes where it can. With `workers: 0` it
//! runs every timeline in the same process, one after the other, and that
//! is the mode it has on `wasm32`, where there is no fork. So the browser
//! runs the real explorer, not a copy of it.
//!
//! [`explore`] runs one seed and returns its tree: each timeline with its
//! recipe, its parent, the discoveries that made the explorer fork it, and
//! the [`Journey`] of the dungeon in it. [`timeline`] replays one timeline
//! from its recipe and returns the map of each floor with the path of the
//! player.
//!
//! With `forks: false`, [`explore`] runs the same number of runs as plain
//! seeds, with no explorer: the page compares the two.

use moonpool_sim::{ExplorationConfig, SimulationBuilder, WorkloadCount, format_timeline};
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::dungeon::record::{self, FloorMap, Journey};
use crate::dungeon::{DEFAULT_MAX_STEPS, DEFAULT_TARGET_LEVEL, DungeonWorkload};
use crate::engine::{ConfigError, parse_recipe};

/// The version of [`Exploration`] and [`Timeline`]. The page reads these
/// fields; a change to them bumps it.
pub const MODEL: u32 = 2;

/// The most timelines one exploration may run in a browser tab.
pub const MAX_RUNS: u64 = 20_000;

/// An exploration of the dungeon (JSON in from the page).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExploreConfig {
    /// The root seed.
    pub seed: u64,
    /// The timelines the explorer may run, the root included
    /// (`max_runs_per_seed`), 1 to [`MAX_RUNS`].
    pub runs: u64,
    /// The children of a productive timeline (`branching_factor`).
    pub branching: u32,
    /// The deepest recipe, in forks (`max_recipe_len`).
    pub depth: usize,
    /// `false` runs no explorer: `runs` seeds, one run each, from `seed` up.
    /// The page compares that with the exploration of the same size.
    pub forks: bool,
    /// For [`timeline`]: the recipe of the timeline to replay, as
    /// `format_timeline` writes it (`"count@seed -> count@seed"`). Empty is
    /// the root.
    pub recipe: Option<String>,
}

impl Default for ExploreConfig {
    fn default() -> Self {
        ExploreConfig {
            seed: 1,
            runs: 2000,
            branching: 4,
            depth: 64,
            forks: true,
            recipe: None,
        }
    }
}

/// One globally new discovery of a timeline: the explorer forks at one.
///
/// In JSON an array `[at, kind, assertion]`: a tree holds thousands, so the
/// names are indexes into [`Exploration::kinds`] and
/// [`Exploration::assertions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Found(
    /// The draw of the discovery (`rng_draws`).
    pub u64,
    /// The kind, as an index into [`Exploration::kinds`].
    pub usize,
    /// The assertion it is about, as an index into
    /// [`Exploration::assertions`], when it names one.
    pub Option<usize>,
);

/// One timeline of the tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Node {
    /// The index of its parent in [`Exploration::nodes`]; `None` for the root.
    pub parent: Option<usize>,
    /// The last segment of its recipe, `"count@seed"`: replay the parent up
    /// to that draw count, then go on with that seed. Its recipe is the
    /// forks of its ancestors and its own, joined by `" -> "`. `None` for the
    /// root.
    pub fork: Option<String>,
    /// The draw where it forked from its parent, on the axis of
    /// `moonpool_sim::rng_draws` (the recipe's count is relative to the
    /// parent's own fork).
    pub fork_at: Option<u64>,
    /// The seed of its root: [`timeline`] replays it from that seed and its
    /// recipe. Without forks, each node is a root with its own seed.
    pub seed: u64,
    /// It found the treasure: the planted bug.
    pub failed: bool,
    /// Its globally new discoveries, in order.
    pub found: Vec<Found>,
    /// What the dungeon did in it.
    pub journey: Journey,
}

/// The totals of the exploration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Totals {
    /// Timelines run, the root included.
    pub timelines: u64,
    /// Timelines that the explorer forked.
    pub expansions: u64,
    /// Globally new discoveries.
    pub discoveries: u64,
    /// Timelines that found the treasure.
    pub bugs: u64,
}

/// The tree of one exploration (JSON out to the page).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Exploration {
    /// [`MODEL`].
    pub model: u32,
    /// The config that made it.
    pub config: ExploreConfig,
    /// The floor of the treasure.
    pub floors: u32,
    /// The step limit of a run.
    pub max_steps: u64,
    /// The kinds of discovery, as the report names them (`sometimes_pass`,
    /// `bucket_first`, `watermark_improvement`, ...).
    pub kinds: Vec<String>,
    /// The assertions that the discoveries name.
    pub assertions: Vec<String>,
    /// The timelines in the order they ran. The root is the first.
    pub nodes: Vec<Node>,
    /// The totals.
    pub totals: Totals,
}

/// One timeline replayed from its recipe (JSON out to the page).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Timeline {
    /// [`MODEL`].
    pub model: u32,
    /// The recipe it replayed.
    pub recipe: String,
    /// What the dungeon did.
    pub journey: Journey,
    /// Each floor it reached, with the player's path.
    pub maps: Vec<FloorMap>,
}

fn check(config: &ExploreConfig) -> Result<(), ConfigError> {
    if !(1..=MAX_RUNS).contains(&config.runs) {
        return Err(ConfigError(format!("runs is 1 to {MAX_RUNS}")));
    }
    if !(1..=8).contains(&config.branching) {
        return Err(ConfigError("branching is 1 to 8".into()));
    }
    if !(1..=128).contains(&config.depth) {
        return Err(ConfigError("depth is 1 to 128".into()));
    }
    Ok(())
}

fn dungeon() -> SimulationBuilder {
    SimulationBuilder::new().workloads(WorkloadCount::Fixed(1), |_| {
        Box::new(DungeonWorkload::default())
    })
}

/// The explorer's settings for a config: in process, so the tree is the same
/// on each run and on each target.
#[must_use]
pub fn exploration(config: &ExploreConfig) -> ExplorationConfig {
    ExplorationConfig {
        workers: 0,
        max_runs_per_seed: config.runs,
        branching_factor: config.branching,
        max_frontier: 1024,
        max_recipe_len: config.depth,
    }
}

/// Explore one seed of the dungeon and return its tree.
///
/// # Errors
///
/// A config out of range, or a simulation that refuses it.
pub fn explore(config: &ExploreConfig) -> Result<Exploration, ConfigError> {
    explore_with(config, None)
}

/// [`explore`], with a call after each timeline: the timelines so far and
/// the journey of the last one (the page's progress line).
///
/// # Errors
///
/// A config out of range, or a simulation that refuses it.
pub fn explore_with(
    config: &ExploreConfig,
    progress: Option<record::Progress>,
) -> Result<Exploration, ConfigError> {
    check(config)?;
    if !config.forks {
        return seeds_only(config, progress);
    }
    record::journeys(progress);
    let report = dungeon()
        .set_iterations(1)
        .set_debug_seeds(vec![config.seed])
        .enable_exploration(exploration(config))
        .record_exploration_tree()
        .run();
    let journeys = record::take_journeys();
    let report = report.map_err(|e| ConfigError(format!("the simulation refused it: {e}")))?;
    let exp = report
        .exploration
        .ok_or_else(|| ConfigError("the exploration did not run".into()))?;
    // In process, the timelines run one after the other and the report keeps
    // them in that order: one journey each, in the same order.
    if journeys.len() != exp.timelines.len() {
        return Err(ConfigError(format!(
            "{} journeys for {} timelines",
            journeys.len(),
            exp.timelines.len()
        )));
    }
    let index: BTreeMap<&[(u64, u64)], usize> = exp
        .timelines
        .iter()
        .enumerate()
        .map(|(i, t)| (t.recipe.as_slice(), i))
        .collect();
    // A recipe's counts restart at each fork; the page draws every timeline
    // on one axis, so each fork is placed at its parent's fork plus its count.
    let mut start = vec![0_u64; exp.timelines.len()];
    for (i, t) in exp.timelines.iter().enumerate() {
        if let Some((&(count, _), up)) = t.recipe.split_last() {
            let parent_start = index.get(up).map_or(0, |&p| start[p]);
            start[i] = parent_start + count;
        }
    }
    let mut kinds = Names::default();
    let mut assertions = Names::default();
    let nodes = exp
        .timelines
        .iter()
        .zip(journeys)
        .enumerate()
        .map(|(i, (t, journey))| Node {
            parent: t
                .recipe
                .split_last()
                .and_then(|(_, up)| index.get(up).copied()),
            fork: t.recipe.last().map(|&last| format_timeline(&[last])),
            fork_at: (!t.recipe.is_empty()).then_some(start[i]),
            seed: config.seed,
            failed: t.failed,
            found: t
                .discoveries
                .iter()
                .map(|d| {
                    Found(
                        start[i] + d.call_count,
                        kinds.at(&d.kind),
                        d.assertion.as_deref().map(|a| assertions.at(a)),
                    )
                })
                .collect(),
            journey,
        })
        .collect();
    Ok(tree(
        config,
        (kinds.0, assertions.0),
        nodes,
        Totals {
            timelines: exp.total_timelines,
            expansions: exp.expansions,
            discoveries: exp.discoveries,
            bugs: exp.bugs_found,
        },
    ))
}

fn tree(
    config: &ExploreConfig,
    (kinds, assertions): (Vec<String>, Vec<String>),
    nodes: Vec<Node>,
    totals: Totals,
) -> Exploration {
    Exploration {
        model: MODEL,
        config: ExploreConfig {
            recipe: None,
            ..config.clone()
        },
        floors: DEFAULT_TARGET_LEVEL,
        max_steps: DEFAULT_MAX_STEPS,
        kinds,
        assertions,
        nodes,
        totals,
    }
}

/// The same number of runs with no explorer: seed `seed`, then `seed + 1`,
/// and so on, one run each. Each node is a root. A run that reaches the
/// treasure fails, as a timeline of the explorer does.
fn seeds_only(
    config: &ExploreConfig,
    progress: Option<record::Progress>,
) -> Result<Exploration, ConfigError> {
    record::journeys(progress);
    let seeds = (0..config.runs).map(|i| config.seed.wrapping_add(i));
    for seed in seeds.clone() {
        // A seed that finds the treasure is a failed seed of the report, not
        // an `Err`: an `Err` is a builder that cannot run.
        dungeon()
            .set_iterations(1)
            .set_debug_seeds(vec![seed])
            .run()
            .map_err(|e| ConfigError(format!("the simulation refused it: {e}")))?;
    }
    let journeys = record::take_journeys();
    if journeys.len() as u64 != config.runs {
        return Err(ConfigError(format!(
            "{} journeys for {} seeds",
            journeys.len(),
            config.runs
        )));
    }
    let nodes: Vec<Node> = seeds
        .zip(journeys)
        .map(|(seed, journey)| Node {
            parent: None,
            fork: None,
            fork_at: None,
            seed,
            failed: journey.marks.iter().any(|m| m.what == "treasure"),
            found: Vec::new(),
            journey,
        })
        .collect();
    let bugs = nodes.iter().filter(|n| n.failed).count() as u64;
    Ok(tree(
        config,
        (Vec::new(), Vec::new()),
        nodes,
        Totals {
            timelines: config.runs,
            expansions: 0,
            discoveries: 0,
            bugs,
        },
    ))
}

/// Replay one timeline of a seed from its recipe, with the maps.
///
/// # Errors
///
/// A recipe that does not parse, or a simulation that refuses it.
pub fn timeline(config: &ExploreConfig) -> Result<Timeline, ConfigError> {
    let recipe = parse_recipe(config.recipe.as_deref().unwrap_or(""))?;
    record::detail();
    let builder = dungeon();
    let builder = if recipe.is_empty() {
        builder.set_iterations(1).set_debug_seeds(vec![config.seed])
    } else {
        builder.replay_timeline(config.seed, recipe.clone())
    };
    let report = builder.run();
    let detail = record::take_detail();
    report.map_err(|e| ConfigError(format!("the simulation refused it: {e}")))?;
    let (journey, maps) = detail.ok_or_else(|| ConfigError("the dungeon did not run".into()))?;
    Ok(Timeline {
        model: MODEL,
        recipe: format_timeline(&recipe),
        journey,
        maps,
    })
}

/// A list of names, each kept once, in the order first seen.
#[derive(Default)]
struct Names(Vec<String>);

impl Names {
    fn at(&mut self, name: &str) -> usize {
        self.0.iter().position(|n| n == name).unwrap_or_else(|| {
            self.0.push(name.to_owned());
            self.0.len() - 1
        })
    }
}

fn to_json<T: Serialize>(result: Result<T, ConfigError>) -> String {
    match result
        .and_then(|v| serde_json::to_string(&v).map_err(|e| ConfigError(format!("no JSON: {e}"))))
    {
        Ok(json) => json,
        Err(e) => serde_json::json!({ "error": e.0 }).to_string(),
    }
}

fn parse(config: &str) -> Result<ExploreConfig, ConfigError> {
    serde_json::from_str(config).map_err(|e| ConfigError(format!("bad config: {e}")))
}

/// [`explore_with`], JSON in and JSON out: the browser surface.
#[must_use]
pub fn explore_json(config: &str, progress: Option<record::Progress>) -> String {
    to_json(parse(config).and_then(|c| explore_with(&c, progress)))
}

/// [`timeline`], JSON in and JSON out: the browser surface.
#[must_use]
pub fn timeline_json(config: &str) -> String {
    to_json(parse(config).and_then(|c| timeline(&c)))
}

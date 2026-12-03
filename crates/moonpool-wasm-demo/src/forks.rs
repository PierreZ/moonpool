//! The tree of timelines of the site's "Guide the search" page: the frontier
//! explorer of `moonpool-explorer` on the [transfer](crate::transfer), in
//! process, with the planted bug on.
//!
//! [`forks`] explores one seed and returns its tree: each timeline with its
//! recipe, its parent, the draw where it forked, and the discoveries that
//! name an assertion. [`Forks::bug`] is the first timeline that breaks the
//! invariant when its parent did not: paste its recipe in a
//! [`RunConfig`](crate::RunConfig) and the engine runs the bug again.
//!
//! [`first_story`] gives the first seed whose first run passes and whose
//! tree holds the bug two forks deep: the tree that the page records.

use moonpool_sim::{ExplorationConfig, format_timeline};
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::engine::{ConfigError, RunConfig, simulation};

/// The version of [`Forks`]. The page reads these fields; a change to them
/// bumps it.
pub const MODEL: u32 = 1;

/// The most seeds one search may explore in a browser tab.
pub const MAX_SEARCH: u64 = 50;

/// The most timelines one tree may hold: the page draws one row each.
pub const MAX_RUNS: u64 = 64;

/// An exploration of the transfer (JSON in from the page).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ForksConfig {
    /// The root seed.
    pub seed: u64,
    /// The timelines the explorer may run, the root included
    /// (`max_runs_per_seed`), 1 to [`MAX_RUNS`].
    pub runs: u64,
    /// The children of a productive timeline (`branching_factor`), 1 to 4.
    pub branching: u32,
    /// The deepest recipe, in forks (`max_recipe_len`), 1 to 8.
    pub depth: usize,
    /// For the browser surface. 0 explores `seed` and no other. A count
    /// explores up to that count of seeds, from `seed`, and stops at the
    /// first one that tells the story of the page ([`first_story`]); 1 to
    /// [`MAX_SEARCH`].
    pub search: u64,
}

impl Default for ForksConfig {
    fn default() -> Self {
        ForksConfig {
            seed: 1,
            runs: 16,
            branching: 2,
            depth: 4,
            search: 0,
        }
    }
}

/// One globally new discovery of a timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Found {
    /// The draw of the discovery, on one axis for the whole tree.
    pub at: u64,
    /// The message of the assertion, when the discovery names one.
    pub what: Option<String>,
}

/// One timeline of the tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Line {
    /// The index of its parent in [`Forks::lines`]; `None` for the root.
    pub parent: Option<usize>,
    /// Its recipe, as `format_timeline` writes it: empty for the root.
    pub recipe: String,
    /// The seed it takes at its fork (the seed of the last segment of its
    /// recipe), as text: it can be above 2^53. The root has the root seed.
    pub seed: String,
    /// The draw where it forked from its parent, on one axis for the whole
    /// tree (a recipe's count restarts at each fork). `None` for the root.
    pub fork_at: Option<u64>,
    /// The discovery of its parent at the draw of its fork, when the parent
    /// has one discovery there and no more, and it names an assertion. With
    /// two discoveries at one draw, the tree does not say which one the
    /// explorer took, so this is `None`.
    pub cause: Option<String>,
    /// The forks from the root to it: 0 for the root.
    pub depth: usize,
    /// It broke the invariant.
    pub failed: bool,
    /// Its globally new discoveries, in order.
    pub found: Vec<Found>,
}

/// The tree of one exploration (JSON out to the page).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Forks {
    /// [`MODEL`].
    pub model: u32,
    /// The config that made it: its seed is the seed of this tree, and its
    /// `search` is 0.
    pub config: ForksConfig,
    /// The config of [`run`](crate::run) that runs the root again. With the
    /// recipe of a line in `recipe`, it runs that line.
    pub run: RunConfig,
    /// The timelines in the order they ran. The root is the first.
    pub lines: Vec<Line>,
    /// The first line that failed when its parent did not: the fork found
    /// the bug. `None` when no line failed, or when the root failed.
    pub bug: Option<usize>,
}

fn check(config: &ForksConfig) -> Result<(), ConfigError> {
    if !(1..=MAX_RUNS).contains(&config.runs) {
        return Err(ConfigError(format!("runs is 1 to {MAX_RUNS}")));
    }
    if !(1..=4).contains(&config.branching) {
        return Err(ConfigError("branching is 1 to 4".into()));
    }
    if !(1..=8).contains(&config.depth) {
        return Err(ConfigError("depth is 1 to 8".into()));
    }
    if config.search > MAX_SEARCH {
        return Err(ConfigError(format!("search is 0 to {MAX_SEARCH}")));
    }
    Ok(())
}

/// The config of the engine for the root of a tree: the default chaos of the
/// site, with the planted bug.
#[must_use]
pub fn root(seed: u64) -> RunConfig {
    RunConfig {
        seed,
        bug: true,
        ..RunConfig::default()
    }
}

/// Explore one seed of the transfer and return its tree.
///
/// # Errors
///
/// A config out of range, or a simulation that refuses it.
pub fn forks(config: &ForksConfig) -> Result<Forks, ConfigError> {
    check(config)?;
    let run = root(config.seed);
    let report = simulation(&run)
        .set_iterations(1)
        .set_debug_seeds(vec![config.seed])
        .enable_exploration(ExplorationConfig {
            // In process: the same tree on each run and on each target.
            workers: 0,
            max_runs_per_seed: config.runs,
            branching_factor: config.branching,
            max_frontier: 1024,
            max_recipe_len: config.depth,
        })
        .record_exploration_tree()
        .run()
        .map_err(|e| ConfigError(format!("the simulation refused it: {e}")))?;
    let timelines = report
        .exploration
        .ok_or_else(|| ConfigError("the exploration did not run".into()))?
        .timelines;
    let index: BTreeMap<&[(u64, u64)], usize> = timelines
        .iter()
        .enumerate()
        .map(|(i, t)| (t.recipe.as_slice(), i))
        .collect();
    // A recipe's counts restart at each fork; the page draws every timeline
    // on one axis, so each fork is placed at its parent's fork plus its count.
    let mut start = vec![0_u64; timelines.len()];
    let mut lines: Vec<Line> = Vec::with_capacity(timelines.len());
    for (i, t) in timelines.iter().enumerate() {
        let parent = match t.recipe.split_last() {
            None => None,
            Some((&(count, _), up)) => {
                let p = *index.get(up).ok_or_else(|| {
                    ConfigError(format!(
                        "the timeline {} has no parent in the tree",
                        format_timeline(&t.recipe)
                    ))
                })?;
                start[i] = start[p] + count;
                Some(p)
            }
        };
        let cause = parent.and_then(|p: usize| {
            let mut here = lines[p].found.iter().filter(|f| f.at == start[i]);
            match (here.next(), here.next()) {
                (Some(one), None) => one.what.clone(),
                _ => None,
            }
        });
        lines.push(Line {
            parent,
            recipe: format_timeline(&t.recipe),
            seed: t
                .recipe
                .last()
                .map_or(config.seed, |&(_, seed)| seed)
                .to_string(),
            fork_at: (!t.recipe.is_empty()).then_some(start[i]),
            cause,
            depth: t.recipe.len(),
            failed: t.failed,
            found: t
                .discoveries
                .iter()
                .map(|d| Found {
                    at: start[i] + d.call_count,
                    what: d.assertion.clone(),
                })
                .collect(),
        });
    }
    let bug = lines
        .iter()
        .position(|l| l.failed && l.parent.is_some_and(|p| !lines[p].failed))
        .filter(|_| lines.first().is_some_and(|root| !root.failed));
    Ok(Forks {
        model: MODEL,
        config: ForksConfig {
            search: 0,
            ..config.clone()
        },
        run,
        lines,
        bug,
    })
}

/// The first seed, from `from`, whose first run passes and whose tree holds
/// the bug two forks deep or more, with its tree. `None` when none of
/// `max_seeds` seeds does.
///
/// # Errors
///
/// A config out of range, or a simulation that refuses it.
pub fn first_story(config: &ForksConfig, max_seeds: u64) -> Result<Option<Forks>, ConfigError> {
    for i in 0..max_seeds {
        let tree = forks(&ForksConfig {
            seed: config.seed.wrapping_add(i),
            ..config.clone()
        })?;
        if tree.bug.is_some_and(|b| tree.lines[b].depth >= 2) {
            return Ok(Some(tree));
        }
    }
    Ok(None)
}

/// [`forks`], JSON in and JSON out: the browser surface.
#[must_use]
pub fn forks_json(config: &str) -> String {
    let result = serde_json::from_str(config)
        .map_err(|e| ConfigError(format!("bad config: {e}")))
        .and_then(|c: ForksConfig| match c.search {
            0 => forks(&c),
            seeds => first_story(&c, seeds)?.ok_or_else(|| {
                ConfigError(format!(
                    "no seed of the {seeds} from {} has the bug two forks deep",
                    c.seed
                ))
            }),
        })
        .and_then(|v| serde_json::to_string(&v).map_err(|e| ConfigError(format!("no JSON: {e}"))));
    match result {
        Ok(json) => json,
        Err(e) => serde_json::json!({ "error": e.0 }).to_string(),
    }
}

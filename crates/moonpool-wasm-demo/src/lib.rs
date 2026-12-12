//! The run engine of the moonpool website: one moonpool simulation that runs
//! natively and as wasm in a browser tab, and returns what the run recorded.
//!
//! The scenario is a transfer of money ([`transfer`]): one bank `Process`
//! that keeps a ledger on disk, and one customer `Workload` that pays from
//! one account and sends a transfer again when no reply comes. It is ordinary
//! moonpool code against the providers, with `tracing` events, an
//! `Invariant`, `assert_sometimes!`, `hint!` and `buggify!`. A planted bug,
//! off by default, makes the bank forget the id of a transfer, so a transfer
//! that is sent again is paid again.
//!
//! [`run`] runs one seed of a [`RunConfig`] and returns a [`Run`](engine::Run),
//! the stable model that the site's player draws. [`run_json`] is the same
//! call, JSON in and JSON out, and it is the whole browser surface. The same
//! config gives the same bytes natively and in the browser. The crate is not
//! published.
//!
//! # Quick example
//!
//! ```rust
//! use moonpool_wasm_demo::{RunConfig, run, run_json};
//!
//! let run = run(&RunConfig { seed: 42, ..RunConfig::default() }).expect("valid config");
//! assert!(run.report.passed);
//! assert!(run.messages.iter().all(|m| m.received_ms.is_none_or(|r| r >= m.sent_ms)));
//!
//! // The browser receives this JSON; the same config gives the same bytes.
//! assert_eq!(run_json(r#"{"seed": 42}"#), run_json(r#"{"seed": 42}"#));
//! ```
//!
//! # Features
//!
//! - **Observation on top, not inside.** The scenario emits ordinary
//!   `tracing` events. The recorder of [`engine`] is an `Invariant` that reads
//!   them through `TraceQuery`, with the injected faults under
//!   `SIM_FAULT_EVENT_NAME`. The scenario holds no drawing code.
//! - **wasm entry point.** On `wasm32`, `run(config)` is exported through
//!   `wasm-bindgen` and installs `console_error_panic_hook`.
//!
//! The second scenario is the [`dungeon`] of the exploration example, and
//! [`explore`] runs the frontier explorer on it, in process: on `wasm32`
//! there is no fork, so every timeline runs in the tab, one after the other.
//!
//! The third scenario is the [`journal`] page: `moonpool-journal` on the
//! simulated disk, in four acts (bitcask, merge, a crash, rot and twins).
//!
//! # Feature flags
//!
//! None. The crate depends on `moonpool-sim` with `default-features =
//! false` and the `exploration` feature: no tokio providers, and an explorer
//! that runs in process where there is no fork. That configuration builds
//! for `wasm32-unknown-unknown`.

pub mod coverage;
pub mod dungeon;
pub mod engine;
pub mod explore;
pub mod forks;
pub mod journal;
pub mod transfer;

pub use engine::{ChaosSet, RunConfig, run, run_json};

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::wasm_bindgen;

/// JavaScript entry point exported as `run(config)` on wasm: a [`RunConfig`]
/// as JSON in, the [`engine::Run`] as JSON out.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(js_name = run)]
#[must_use]
pub fn run_wasm(config: &str) -> String {
    console_error_panic_hook::set_once();
    run_json(config)
}

/// JavaScript entry point exported as `coverage(config)` on wasm: a
/// [`coverage::CoverageConfig`] as JSON in, the [`coverage::Coverage`] as
/// JSON out.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(js_name = coverage)]
#[must_use]
pub fn coverage_wasm(config: &str) -> String {
    console_error_panic_hook::set_once();
    coverage::coverage_json(config)
}

/// JavaScript entry point exported as `forks(config)` on wasm: a
/// [`forks::ForksConfig`] as JSON in, the [`forks::Forks`] tree as JSON out.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(js_name = forks)]
#[must_use]
pub fn forks_wasm(config: &str) -> String {
    console_error_panic_hook::set_once();
    forks::forks_json(config)
}

/// JavaScript entry point exported as `journal(config)` on wasm: a
/// [`journal::JournalRunConfig`] as JSON in, the [`journal::JournalRun`] as
/// JSON out.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(js_name = journal)]
#[must_use]
pub fn journal_wasm(config: &str) -> String {
    console_error_panic_hook::set_once();
    journal::journal_json(config)
}

/// JavaScript entry point exported as `explore(config)` on wasm: an
/// [`explore::ExploreConfig`] as JSON in, the [`explore::Exploration`] tree
/// as JSON out.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(js_name = explore)]
#[must_use]
pub fn explore_wasm(config: &str) -> String {
    console_error_panic_hook::set_once();
    explore::explore_json(config, Some(progress))
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
extern "C" {
    /// `globalThis.dungeonProgress(runs, floor)`, set by the engine worker:
    /// it posts the progress of an exploration to the page.
    #[wasm_bindgen(js_namespace = globalThis, js_name = dungeonProgress)]
    fn dungeon_progress(runs: u32, floor: u32);
}

/// Tell the page every 25 timelines, and at each new floor.
#[cfg(target_arch = "wasm32")]
fn progress(runs: usize, journey: &dungeon::record::Journey) {
    use std::cell::Cell;
    thread_local! {
        static DEEPEST: Cell<u32> = const { Cell::new(0) };
    }
    let deepest = DEEPEST.with(|d| {
        if runs == 1 {
            d.set(0);
        }
        let new = journey.floor > d.get();
        d.set(d.get().max(journey.floor));
        new.then_some(d.get())
    });
    if runs.is_multiple_of(25) || deepest.is_some() {
        let floor = DEEPEST.with(Cell::get);
        dungeon_progress(u32::try_from(runs).unwrap_or(u32::MAX), floor);
    }
}

/// JavaScript entry point exported as `timeline(config)` on wasm: an
/// [`explore::ExploreConfig`] with a `recipe` as JSON in, the
/// [`explore::Timeline`] with its floor maps as JSON out.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(js_name = timeline)]
#[must_use]
pub fn timeline_wasm(config: &str) -> String {
    console_error_panic_hook::set_once();
    explore::timeline_json(config)
}

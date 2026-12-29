//! Example simulation workloads for moonpool.
//!
//! Each module is a self-contained example: a system under test (a
//! [`Process`](moonpool_sim::Process)), a test driver (a
//! [`Workload`](moonpool_sim::Workload)), and a `sim-*` binary that wires
//! them into a `SimulationBuilder` with chaos. `cargo xtask sim` discovers
//! and runs the binaries. The crate is not published.
//!
//! The examples live apart from `moonpool-sim` so that sancov instruments
//! only the application code (about 2 to 3 thousand edges), not the
//! simulation framework (about 21 thousand edges). Coverage then measures
//! the example, not the simulator.
//!
//! # Quick example
//!
//! The `sim-journal` binary, reduced: one node owns a `moonpool-journal`
//! journal on an honest disk, attrition crashes it, and every boot checks
//! that no acknowledged write was lost.
//!
//! ```rust,no_run
//! use std::time::Duration;
//!
//! use moonpool_sim::{
//!     Attrition, AttritionScope, Chaos, ChaosMode, SimulationBuilder,
//! };
//! use moonpool_sim_examples::journal::{Disk, JournalNode, JournalWorkload};
//!
//! let report = SimulationBuilder::new()
//!     .processes(1, || Box::new(JournalNode(Disk::Honest)))
//!     .workload(JournalWorkload)
//!     .enable_chaos([
//!         Chaos::Attrition {
//!             config: Attrition {
//!                 prob_graceful: 0.2,
//!                 prob_crash: 0.8,
//!                 // A wiped disk is data loss by definition: never wipe.
//!                 prob_wipe: 0.0,
//!                 recovery_delay_ms: None,
//!                 grace_period_ms: None,
//!                 interval_ms: None,
//!                 scope: AttritionScope::PerProcess,
//!             },
//!             mode: ChaosMode::Random,
//!         },
//!         Chaos::Storage(ChaosMode::Random),
//!     ])
//!     // The honest disk: only faults that never change bytes a sync
//!     // reported durable, so the oracle refuses any damage report.
//!     .storage_fault_mask(Disk::Honest.faults())
//!     .chaos_duration(Duration::from_secs(30))
//!     .set_debug_seeds(vec![42])
//!     .set_iterations(1)
//!     .run()
//!     .expect("simulation configuration is valid");
//! report.eprint();
//! assert_eq!(report.exit_code(), 0);
//! ```
//!
//! # Examples
//!
//! | Module | Binary | What it shows |
//! |---|---|---|
//! | [`maze`] | `sim-maze-explore` | Four locks behind nested probability gates: found only with frontier exploration |
//! | [`dungeon`] | `sim-dungeon-explore` | A 10-floor roguelike: exploration climbs floor by floor from each discovery |
//! | [`journal`], [`journal_chain`], [`journal_space`] | `sim-journal` | A `moonpool-journal` node under crash attrition and storage chaos, with a ledger of acknowledged writes, then a hash chain that a lost, repeated or moved block breaks; the disk fills up now and then |
//! | [`versioned`] | `sim-versioned` | A `moonpool-versioned` store with a `moonpool-journal` as its log, under crash attrition and storage chaos; every read at a random version of the window is judged against a ledger of every version, on a faulty and an honest disk |
//! | [`axum_web`] | `sim-axum-web` | An axum router served over simulated TCP through hyper. hyper is not deterministic: this is an example only |
//! | [`metrics_service`] | `sim-metrics-service` | A key/value service instrumented with `prometheus`, reported through `moonpool-prometheus` |
//! | [`topology`] | `sim-topology` | A 3 datacenter, 3 zone, 3 machine cluster under machine-scoped attrition |
//! | [`support`] | | Shared plumbing: error helpers, an attrition preset, the exploration report |
//!
//! Run one example, or every example:
//!
//! ```text
//! cargo xtask sim run journal
//! cargo xtask sim run-all
//! ```
//!
//! # Feature flags
//!
//! None.

#![deny(missing_docs)]
#![deny(clippy::unwrap_used)]

pub mod axum_web;
/// The dungeon lives in `moonpool-wasm-demo`, so the site explores the same
/// code in a browser.
pub use moonpool_wasm_demo::dungeon;
pub mod helix;
pub mod journal;
pub mod journal_chain;
pub mod journal_edges;
pub mod journal_space;
pub mod journal_store;
pub mod maze;
pub mod metrics_service;
pub mod operator;
pub mod shards;
pub mod support;
pub mod topology;
pub mod versioned;

//! Binary target for the versioned store simulation.
//!
//! One node owns a `moonpool-versioned` store and a `moonpool-journal` that
//! logs its batches, and is crashed over and over by attrition, on two disks
//! in turn (`Disk`):
//!
//! - a faulty disk: `Chaos::Storage(Random)` with every family but a failed
//!   disk, plus rot aimed at the store's file (`StoreStrike`). Every read
//!   equals the ledger or reports damage; after damage the node rebuilds the
//!   store from the ledger;
//! - an honest disk: only the families that never change bytes a sync
//!   reported durable. No damage may be reported, no open may fall back.
//!
//! After each run, the determinism canary: a few seeds run twice, and every
//! random draw of the second run must match the first.

use std::process::ExitCode;
use std::time::Duration;

use moonpool_sim::campaign::{self, Run};
use moonpool_sim::{Attrition, AttritionScope, Chaos, ChaosMode, Outage, SimulationBuilder};
use moonpool_sim_examples::versioned::{Disk, StoreStrike, VersionedNode, VersionedWorkload};

/// The node on `disk`, for `seeds` seeds.
fn simulation(disk: Disk, seeds: usize) -> SimulationBuilder {
    let builder = SimulationBuilder::new()
        .processes(1, move || Box::new(VersionedNode(disk)))
        .workload_factory(|| Box::new(VersionedWorkload))
        // Crash-heavy, and never a wipe: a wiped disk loses the journal,
        // which a lone node cannot recover from.
        .enable_chaos([
            Chaos::Attrition {
                config: Attrition {
                    prob_graceful: 0.2,
                    prob_crash: 0.8,
                    prob_wipe: 0.0,
                    recovery_delay_ms: None,
                    grace_period_ms: None,
                    interval_ms: None,
                    scope: AttritionScope::PerProcess,
                },
                mode: ChaosMode::Random,
            },
            Chaos::Storage(ChaosMode::Random),
            Chaos::BuggifyKnobs,
            Chaos::Outage {
                config: Outage::groups(["versioned_node"]),
                mode: ChaosMode::Swarm,
            },
        ])
        // Never a failed disk: one never answers again, so a lone node can
        // only stop.
        .storage_fault_mask(disk.faults())
        .chaos_duration(Duration::from_secs(30))
        .set_iterations(seeds);
    match disk {
        // Rot aimed at the store's file: the random families rarely land on
        // a page the store reads again.
        Disk::Faulty => builder.fault_factory(|| Box::new(StoreStrike)),
        Disk::Honest => builder,
    }
}

/// What every run must reach: each reorganization of the tree, the reuse of
/// pages, and each path of the node's recovery.
const MUST_REACH: [&str; 19] = [
    "versioned: a version split",
    "versioned: a key split",
    "versioned: a version split then a key split",
    "versioned: a node born in its batch split as in a plain B-tree",
    "versioned: a merge",
    "versioned: a merge then a key split",
    "versioned: the root grew",
    "versioned: the root shrank",
    "versioned: a full node dropped what the horizon passed",
    "versioned: a dead node was freed",
    "versioned: a freed node's page was reused",
    "versioned: a physical page was reused",
    "a crash or an error cut a commit of the store",
    "an open replayed batches from the journal",
    "a read below the horizon was refused",
    "a read past the last version was refused",
    "a scan was refused between two of its pages",
    "a scan read three pages or more",
    "the node applied an empty batch",
];

/// What the faulty run must reach: damage found, a fall back to the older
/// header, and a rebuild.
const FAULTY_MUST_REACH: [&str; 6] = [
    "a strike rotted a byte of the store",
    "a strike rotted both headers of the store",
    "the store found a page damaged",
    "an open fell back to the older header",
    "versioned: an open fell back to the older header",
    "the node rebuilt its store from the ledger",
];

fn run(name: &'static str, disk: Disk, seeds: usize) -> Run {
    Run::new(name, move || simulation(disk, seeds))
        .must_reach(MUST_REACH)
        .canary(8)
}

fn main() -> ExitCode {
    campaign::main([
        run("faulty", Disk::Faulty, 100).must_reach(FAULTY_MUST_REACH),
        run("honest", Disk::Honest, 100),
    ])
}

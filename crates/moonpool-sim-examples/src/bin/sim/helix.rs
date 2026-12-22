//! Binary target for the helical damage simulation (`helix`).
//!
//! Three nodes each hold a copy of one shard in a `moonpool-journal`, each
//! position a record of the shard. Rot aimed by the records, crashes and
//! wipes, and the storage faults that change bytes for good run for 30
//! seconds; the fault engine keeps a majority of each record. On some seeds
//! every node loses power at once, one node is slow or frozen, a poll costs
//! CPU time, or the clocks of the nodes disagree. The run must
//! reach the helix (every node holds a damaged record, half the records
//! damaged somewhere) on at least [`FLOOR_PERCENT`] of its seeds, see the
//! helix turn, never find a position damaged on two nodes at once, and heal
//! every node after the faults stop.
//!
//! `HELIX_SIM_SEEDS` sets another seed count (the nightly workflow raises
//! it). `HELIX_SIM_SEED` replays one seed.

use moonpool_sim::{
    Attrition, AttritionScope, Chaos, ChaosMode, GrayFailure, GroupFaults, Outage, Pause,
    SimulationBuilder, StorageFault, StorageFaultMask,
};
use moonpool_sim_examples::helix::{CHAOS, HelixNode, HelixStrike, HelixWorkload};
use moonpool_sim_examples::support::{
    env, finish_or_exit_on_divergence, finish_or_exit_on_failure, finish_or_exit_unless_reached,
    seed_count,
};

/// The least share of seeds, in percent, that must reach the helix.
/// Measured: 37% of 200 seeds (2026-12-14, a strike every 5 to 50 ms). On
/// the 100 seeds of a pull request, fewer than 15 reach it about once in
/// 500,000 runs.
const FLOOR_PERCENT: u64 = 15;

/// What the run must reach, unless it replays one seed.
const MUST_REACH: [&str; 4] = [
    "helical damage: a damaged record on every node, half damaged",
    "helix turns: a repaired record is damaged on another node",
    "helix: a node found a damaged position",
    "fault engine: scripted damage is refused",
];

/// The per-seed mark of the helix, counted for the floor.
const REACHED: &str = "helix: a seed reached the helical damage";

/// The helix campaign over `seeds` seeds.
fn campaign(seeds: usize) -> SimulationBuilder {
    SimulationBuilder::new()
        .processes(3, || Box::new(HelixNode))
        .faults(GroupFaults::Dynamic)
        .workload_factory(|| Box::new(HelixWorkload))
        .enable_chaos([
            Chaos::Attrition {
                config: Attrition {
                    prob_graceful: 0.2,
                    prob_crash: 0.6,
                    prob_wipe: 0.2,
                    recovery_delay_ms: None,
                    grace_period_ms: None,
                    interval_ms: None,
                    scope: AttritionScope::PerProcess,
                },
                mode: ChaosMode::Random,
            },
            Chaos::Storage(ChaosMode::Random),
            // Every node at once: the records come back from the disks alone.
            Chaos::Outage {
                config: Outage::groups(["helix_node"]),
                mode: ChaosMode::Swarm,
            },
            Chaos::Cpu(ChaosMode::Swarm),
            Chaos::GrayFailure {
                config: GrayFailure::new(1),
                mode: ChaosMode::Swarm,
            },
            Chaos::Pause {
                config: Pause::new(1),
                mode: ChaosMode::Swarm,
            },
            Chaos::Clocks(ChaosMode::Swarm),
        ])
        // Read corruption hands back wrong bytes and leaves the disk as it
        // was: a node would find a position damaged that no copy lost. The
        // rot here is the strike's, at rest. A failed disk never answers
        // again, and nothing replaces it.
        .storage_fault_mask(
            StorageFaultMask::all()
                .without(StorageFault::Corruption)
                .without(StorageFault::DiskFailure),
        )
        .fault_factory(|| Box::new(HelixStrike))
        .chaos_duration(CHAOS)
        .set_iterations(seeds)
}

fn main() {
    moonpool_sim::init_sim_tracing(tracing::Level::WARN);
    let seeds = seed_count("HELIX_SIM_SEEDS", 100);
    let builder = campaign(seeds);
    let builder = match env::<u64>("HELIX_SIM_SEED") {
        Some(seed) => builder.set_debug_seeds(vec![seed]).set_iterations(1),
        None => builder,
    };
    let report = builder.run().expect("simulation configuration is valid");
    finish_or_exit_on_failure(&report);
    if env::<u64>("HELIX_SIM_SEED").is_some() {
        return;
    }
    // A few seeds run twice: each draw of the second run must match the
    // first, over the fault engine, the shard book and `record!`.
    let canary = seed_count("HELIX_SIM_CANARY_SEEDS", 8);
    eprintln!("=== determinism canary ===");
    finish_or_exit_on_divergence(
        &campaign(canary)
            .check_determinism()
            .run()
            .expect("simulation configuration is valid"),
    );
    for msg in MUST_REACH {
        finish_or_exit_unless_reached(&report, msg);
    }
    let (reached, missed) = report
        .assertion_details
        .iter()
        .find(|detail| detail.msg == REACHED)
        .map_or((0, 0), |detail| (detail.pass_count, detail.fail_count));
    let share = reached * 100 / (reached + missed).max(1);
    eprintln!(
        "helix reached on {reached} of {} seeds ({share}%)",
        reached + missed
    );
    if share < FLOOR_PERCENT {
        eprintln!("ERROR: the helix was reached on {share}% of the seeds, under {FLOOR_PERCENT}%");
        std::process::exit(1);
    }
}

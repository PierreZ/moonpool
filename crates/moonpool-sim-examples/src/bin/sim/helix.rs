//! Binary target for the helical damage simulation (`helix`).
//!
//! Three nodes each hold a copy of one shard in a `moonpool-journal`, each
//! position a record of the shard. Rot aimed by the records, crashes and
//! wipes, and the storage faults that change bytes for good run for 30
//! seconds; the fault engine keeps a majority of each record. The run must
//! reach the helix (every node holds a damaged record, half the records
//! damaged somewhere) on at least [`FLOOR_PERCENT`] of its seeds, see the
//! helix turn, never find a position damaged on two nodes at once, and heal
//! every node after the faults stop.
//!
//! `HELIX_SIM_SEEDS` sets another seed count (the nightly workflow raises
//! it). `HELIX_SIM_SEED` replays one seed.

use moonpool_sim::{
    Attrition, AttritionScope, Chaos, ChaosMode, GroupFaults, SimulationBuilder, StorageFault,
    StorageFaultMask,
};
use moonpool_sim_examples::helix::{CHAOS, HelixNode, HelixStrike, HelixWorkload};
use moonpool_sim_examples::support::{finish_or_exit_on_failure, finish_or_exit_unless_reached};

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

fn env(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

fn main() {
    moonpool_sim::init_sim_tracing(tracing::Level::WARN);
    let seeds = env("HELIX_SIM_SEEDS").unwrap_or(100);
    let builder = SimulationBuilder::new()
        .processes(3, || Box::new(HelixNode))
        .faults(GroupFaults::Dynamic)
        .workload(HelixWorkload)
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
        .set_iterations(usize::try_from(seeds).expect("a seed count"));
    let builder = match env("HELIX_SIM_SEED") {
        Some(seed) => builder.set_debug_seeds(vec![seed]).set_iterations(1),
        None => builder,
    };
    let report = builder.run().expect("simulation configuration is valid");
    finish_or_exit_on_failure(&report);
    if env("HELIX_SIM_SEED").is_some() {
        return;
    }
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

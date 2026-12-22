//! Binary target for the self-test of the fault engine (`shards`).
//!
//! Six nodes each hold a copy of one shard in two files, with no storage
//! library and no network: a program small enough to be sure that it is
//! right. Rot aimed by the records, crashes and wipes, storage faults, power
//! loss, slow or frozen nodes and clocks that disagree run for 30 seconds. A
//! red seed is a fault of the fault engine or of the simulated disk.
//!
//! `SHARDS_SIM_SEEDS` sets another seed count. `SHARDS_SIM_SEED` replays one
//! seed.

use moonpool_sim::{
    Attrition, AttritionScope, Chaos, ChaosMode, GrayFailure, GroupFaults, Outage, Pause,
    SimulationBuilder, StorageFault, StorageFaultMask,
};
use moonpool_sim_examples::shards::{CHAOS, NODES, ShardNode, ShardStrike, ShardWorkload};
use moonpool_sim_examples::support::{
    env, finish_or_exit_on_divergence, finish_or_exit_on_failure, finish_or_exit_unless_reached,
    seed_count,
};

/// What the run must reach, unless it replays one seed.
const MUST_REACH: [&str; 6] = [
    "shards: a node found a damaged record",
    "shards: a member lost its copy and writes it again",
    "shards: a new copy is damaged before it joins",
    "shards: a node lives on after a disk error",
    "shards: a record at the limit of its rule",
    "fault engine: scripted damage is refused",
];

/// The campaign over `seeds` seeds.
fn campaign(seeds: usize) -> SimulationBuilder {
    SimulationBuilder::new()
        .processes(NODES, || Box::new(ShardNode))
        .faults(GroupFaults::Dynamic)
        .workload_factory(|| Box::new(ShardWorkload))
        .enable_chaos([
            Chaos::Attrition {
                config: Attrition {
                    prob_graceful: 0.2,
                    prob_crash: 0.5,
                    prob_wipe: 0.3,
                    recovery_delay_ms: None,
                    grace_period_ms: None,
                    interval_ms: None,
                    scope: AttritionScope::PerProcess,
                },
                mode: ChaosMode::Random,
            },
            Chaos::Storage(ChaosMode::Random),
            Chaos::Outage {
                config: Outage::groups(["shard_node"]),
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
        // was: a node would report a record that no copy lost. A failed disk
        // answers nothing until a reboot replaces it.
        .storage_fault_mask(
            StorageFaultMask::all()
                .without(StorageFault::Corruption)
                .without(StorageFault::DiskFailure),
        )
        .fault_factory(|| Box::new(ShardStrike))
        .chaos_duration(CHAOS)
        .set_iterations(seeds)
}

fn main() {
    moonpool_sim::init_sim_tracing(tracing::Level::WARN);
    let replay = env::<u64>("SHARDS_SIM_SEED");
    let builder = campaign(seed_count("SHARDS_SIM_SEEDS", 100));
    let builder = match replay {
        Some(seed) => builder.set_debug_seeds(vec![seed]).set_iterations(1),
        None => builder,
    };
    let report = builder.run().expect("simulation configuration is valid");
    finish_or_exit_on_failure(&report);
    if replay.is_some() {
        return;
    }
    eprintln!("=== determinism canary ===");
    finish_or_exit_on_divergence(
        &campaign(4)
            .check_determinism()
            .run()
            .expect("simulation configuration is valid"),
    );
    for msg in MUST_REACH {
        finish_or_exit_unless_reached(&report, msg);
    }
}

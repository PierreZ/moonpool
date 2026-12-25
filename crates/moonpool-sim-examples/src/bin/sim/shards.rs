//! Binary target for the self-test of the fault engine (`shards`).
//!
//! Six nodes hold the copies of up to three shards, each copy in two or three
//! files, with no storage library and no network: a program small enough to be
//! sure that it is right. The shards move, grow and shrink, their rules change,
//! some of them repair no damage, and a node goes on or crashes itself after a
//! disk error. Rot aimed by the records, crashes
//! and wipes, storage faults, power loss, slow or frozen nodes and clocks
//! that disagree run for 30 seconds, in some seeds twice with a quiet gap
//! between. A red seed is a fault of the fault engine or of the simulated disk.

use std::process::ExitCode;

use moonpool_sim::campaign::{self, Run};
use moonpool_sim::{
    Attrition, AttritionScope, Chaos, ChaosMode, GrayFailure, GroupFaults, Outage, Pause,
    SimulationBuilder, StorageFault, StorageFaultMask,
};
use moonpool_sim_examples::shards::{CHAOS, GAP, NODES, ShardNode, ShardStrike, ShardWorkload};

/// What the run must reach.
const MUST_REACH: [&str; 23] = [
    "shards: a node found a damaged record",
    "shards: a member lost its copy and writes it again",
    "shards: a new copy is damaged before it joins",
    "shards: a node refuses a copy that it cannot repair",
    "shards: a node reads around a damaged slot",
    "shards: a slot reads with an old version",
    "shards: a node found a damaged label",
    "shards: a node lives on after a disk error",
    "shards: a record at the limit of its rule",
    "shards: a move ends",
    "shards: a set grows",
    "shards: a move is called off while its spare writes",
    "shards: a new machine joins on its own read",
    "shards: a set shrinks",
    "shards: a node cuts a tail with no sync",
    "shards: a rule asks for more copies",
    "shards: a node crashes itself after a disk error",
    "fault engine: scripted damage is refused",
    "fault engine: a declaration cancels a wipe",
    "fault engine: a paid crash leaves out a shard that asks more",
    "fault engine: a guard pays for damage on its machine",
    "disk: a change after a decided kill never reaches the disk",
    "disk: bytes that read wrong for some boots read right again",
];

/// The simulation over `seeds` seeds.
fn simulation(seeds: usize) -> SimulationBuilder {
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
        .chaos_rounds(1..=2, GAP..=GAP)
        .set_iterations(seeds)
}

fn main() -> ExitCode {
    campaign::main([Run::new("shards", || simulation(100))
        .must_reach(MUST_REACH)
        .canary(4)])
}

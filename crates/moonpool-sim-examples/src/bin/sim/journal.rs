//! Binary target for the journal simulation.
//!
//! One node owns a `moonpool-journal` CLSTORE journal and is crashed over and
//! over by attrition, on three disks in turn (`Disk`):
//!
//! - a faulty disk: `Chaos::Storage(Random)` with every family but a failed
//!   disk, plus aimed double faults. Every boot checks that the journal
//!   returned each acknowledged write or reported it damaged, never forgot
//!   or changed it;
//! - an honest disk: only the families that never change bytes a sync
//!   reported durable. Every boot checks that the journal returned each
//!   acknowledged write, with no damage reported and no open refused.
//!
//! The node also merges and scrubs the journal now and then; each run must
//! see a merge delete a pair and a scrub finish a pass. Among its calls it
//! sends the edge inputs of `journal_edges` (refused batches, odd floors,
//! metainfo and positions, reads of nothing, odd budgets and opens), and
//! each run of the random writer must send every one of them.
//!
//! Then the same two disks again with the hash-chain writer
//! (`journal_chain::ChainNode`): blocks at sequential positions, each naming
//! the hash of the chain before it, judged on disk after every open.
//!
//! On half of the seeds of every run the disk fills up now and then
//! (`journal_space::SmallDisk`): the journal must stay usable and open.
//!
//! Each seed draws what the journal is keyed by: `u64` positions or byte
//! keys, one per position, of every length the format cares about
//! (`journal_store`). Every put carries a stamp drawn from its id, which
//! each read checks.
//!
//! Last, the determinism canary: a few seeds of each disk and writer run
//! twice, and every random draw of the second run must match the first
//! (`SimulationBuilder::check_determinism`). The storage engine, the shard
//! book, `record!` and the journal itself are under it.
//!
//! `JOURNAL_SIM_SEEDS` sets another seed count for each disk (the nightly
//! workflow raises it), and `JOURNAL_SIM_CANARY_SEEDS` the canary's.
//! `JOURNAL_SIM_SEED` replays one seed on every run. `JOURNAL_SIM_RUN`
//! (`faulty`, `honest`, `keyed`, `chain-faulty`, `chain-honest`, `canary`)
//! runs one of the six alone.

use std::time::Duration;

use moonpool_sim::{
    Attrition, AttritionScope, Chaos, ChaosMode, Outage, SimulationBuilder, SimulationReport,
    campaign,
};
use moonpool_sim_examples::journal::{
    Disk, JournalNode, JournalStrike, JournalWorkload, KeyStrike,
};
use moonpool_sim_examples::journal_chain::ChainNode;
use moonpool_sim_examples::journal_edges;
use moonpool_sim_examples::journal_space::SmallDisk;
use moonpool_sim_examples::support::{
    env, finish_or_exit_on_divergence, finish_or_exit_on_failure, finish_or_exit_unless_reached,
    seed_count,
};

/// A kill kept, in the page cache, sectors that a failed writeback left off
/// the device: the state in which a journal that reads the cache at its next
/// open takes a failed commit for a written one (fsyncgate).
const STRANDED_KEPT: &str = "disk: a kill kept sectors that a failed writeback stranded";

/// The seeds each disk runs: `JOURNAL_SIM_SEEDS`, or `default`.
fn seeds(default: usize) -> usize {
    seed_count("JOURNAL_SIM_SEEDS", default)
}

/// What the node writes.
#[derive(Clone, Copy)]
enum Writer {
    /// Random positions, overwrites and tombstones.
    Random,
    /// A hash chain.
    Chain,
}

/// The run of the node on `disk`, for `iterations` seeds, on every core;
/// under the determinism canary when `canary`, each seed twice.
fn run(disk: Disk, writer: Writer, iterations: usize, canary: bool) -> SimulationReport {
    campaign::run(campaign::cores(), || {
        simulation(disk, writer, iterations, canary)
    })
    .expect("simulation configuration is valid")
}

/// The simulation behind [`run`].
fn simulation(disk: Disk, writer: Writer, iterations: usize, canary: bool) -> SimulationBuilder {
    let builder = match writer {
        Writer::Random => {
            SimulationBuilder::new().processes(1, move || Box::new(JournalNode(disk)))
        }
        Writer::Chain => SimulationBuilder::new().processes(1, move || Box::new(ChainNode(disk))),
    };
    let builder = builder
        .workload_factory(|| Box::new(JournalWorkload))
        // Crash-heavy, and never a wipe: a wiped disk is data loss by
        // definition, not something a local journal can recover from.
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
            // Spikes the rare rates on some seeds, failed writebacks among
            // them: at the base rate one seed in thirty sees one.
            Chaos::BuggifyKnobs,
            // One power loss longer than a reboot of the attrition, which
            // may also land while the node shuts down.
            Chaos::Outage {
                config: Outage::groups([match writer {
                    Writer::Random => "journal_node",
                    Writer::Chain => "journal_chain_node",
                }]),
                mode: ChaosMode::Swarm,
            },
        ])
        // Never a failed disk: one never answers again, so a lone node can
        // only stop. See `Disk` for the rest.
        .storage_fault_mask(disk.faults())
        .fault_factory(|| Box::new(SmallDisk))
        .chaos_duration(Duration::from_secs(30))
        .set_iterations(iterations);
    let builder = match disk {
        // Rot, EIO, misdirected and phantom writes damage data the node has
        // no second copy of, and the strikes aim two faults at one batch:
        // the node checks that the journal reports that damage.
        Disk::Faulty => builder.fault_factory(|| Box::new(JournalStrike)),
        Disk::Honest => builder,
        // Damage aimed by the records the journal declared: the node holds
        // the journal to what the simulator counts.
        Disk::Keyed => builder.fault_factory(|| Box::new(KeyStrike)),
    };
    let builder = if canary {
        builder.check_determinism()
    } else {
        builder
    };
    match env::<u64>("JOURNAL_SIM_SEED") {
        Some(seed) => builder.set_debug_seeds(vec![seed]).set_iterations(1),
        None => builder,
    }
}

/// What every run must reach, unless it replays one seed.
const MUST_REACH: [&str; 4] = [
    "a merge deleted a pair",
    "a scrub finished a pass",
    "a merge refused a copy that changed in memory",
    "a commit found the disk full",
];

/// What the honest runs must reach, with their hundreds of seeds: each
/// thing the node does on a full disk.
const FULL_DISK_MUST_REACH: [&str; 4] = [
    "the node raised its floor on a full disk",
    "the node restarted on a full disk",
    "an open found less room than a new pair needs",
    "a merge found the disk full",
];

/// What the keyed run must reach: each kind of key strike, an open that
/// kept the copy past a lost record, and each rewrite of hint records that
/// declares them (the open's and the scrub's).
const KEYED_MUST_REACH: [&str; 7] = [
    "a key strike rotted a long key in its key area",
    "a key strike rotted one location of a record",
    "an open on the keyed disk kept the copy past a lost record",
    "a key strike rotted two locations of a record",
    "a key strike rotted a byte of a file",
    "recovery wrote back the hints of the last batch",
    "a scrub rewrote a hint record from its entry",
];

/// What every run must reach on the seeds that draw byte keys
/// (`journal_store::Keys`): the empty key, a key in the key area, a key
/// of the largest size.
const BYTE_KEYS_MUST_REACH: [&str; 3] = [
    "the node put the empty byte key",
    "the node put a byte key in the key area",
    "the node put a byte key of exactly MAX_KEY bytes",
];

/// Fail unless `report` reached each of [`MUST_REACH`], and, for the
/// random writer, each edge input of [`journal_edges::MUST_REACH`].
fn finish(report: &SimulationReport, writer: Writer) {
    finish_or_exit_on_failure(report);
    if env::<u64>("JOURNAL_SIM_SEED").is_none() {
        for msg in MUST_REACH.into_iter().chain(BYTE_KEYS_MUST_REACH) {
            finish_or_exit_unless_reached(report, msg);
        }
        if matches!(writer, Writer::Random) {
            for msg in journal_edges::MUST_REACH {
                finish_or_exit_unless_reached(report, msg);
            }
        }
    }
}

fn main() {
    moonpool_sim::init_sim_tracing(tracing::Level::WARN);

    let only = std::env::var("JOURNAL_SIM_RUN").ok();
    let wanted = |name: &str| only.as_deref().is_none_or(|only| only == name);

    if wanted("faulty") {
        eprintln!("=== journal on a faulty disk ===");
        finish(
            &run(Disk::Faulty, Writer::Random, seeds(50), false),
            Writer::Random,
        );
    }
    // More seeds: a seed is cheap, and the path this disk is for (a failed
    // writeback, then a restart that keeps the page cache, then a power
    // loss) needs three rare things in one seed.
    if wanted("honest") {
        eprintln!("=== journal on an honest disk ===");
        let honest = run(Disk::Honest, Writer::Random, seeds(500), false);
        finish(&honest, Writer::Random);
        if env::<u64>("JOURNAL_SIM_SEED").is_none() {
            for msg in FULL_DISK_MUST_REACH.into_iter().chain([STRANDED_KEPT]) {
                finish_or_exit_unless_reached(&honest, msg);
            }
        }
    }
    // Damage aimed by the journal's own declarations: the keys are true.
    if wanted("keyed") {
        eprintln!("=== journal on a keyed disk ===");
        let keyed = run(Disk::Keyed, Writer::Random, seeds(200), false);
        finish(&keyed, Writer::Random);
        if env::<u64>("JOURNAL_SIM_SEED").is_none() {
            for msg in KEYED_MUST_REACH {
                finish_or_exit_unless_reached(&keyed, msg);
            }
        }
    }
    if wanted("chain-faulty") {
        eprintln!("=== hash chain on a faulty disk ===");
        finish(
            &run(Disk::Faulty, Writer::Chain, seeds(50), false),
            Writer::Chain,
        );
    }
    if wanted("chain-honest") {
        eprintln!("=== hash chain on an honest disk ===");
        let honest = run(Disk::Honest, Writer::Chain, seeds(200), false);
        finish(&honest, Writer::Chain);
        if env::<u64>("JOURNAL_SIM_SEED").is_none() {
            for msg in FULL_DISK_MUST_REACH {
                finish_or_exit_unless_reached(&honest, msg);
            }
        }
    }
    // Every disk and writer, a few seeds each, run twice: each draw of the
    // second run must match the first.
    if wanted("canary") {
        let seeds = seed_count("JOURNAL_SIM_CANARY_SEEDS", 8);
        for (name, disk, writer) in [
            ("faulty", Disk::Faulty, Writer::Random),
            ("honest", Disk::Honest, Writer::Random),
            ("keyed", Disk::Keyed, Writer::Random),
            ("chain-faulty", Disk::Faulty, Writer::Chain),
            ("chain-honest", Disk::Honest, Writer::Chain),
        ] {
            eprintln!("=== determinism canary: {name} ===");
            finish_or_exit_on_divergence(&run(disk, writer, seeds, true));
        }
    }
}

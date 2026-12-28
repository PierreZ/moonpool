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
//! After each run, the determinism canary: a few seeds of its disk and writer
//! run twice, and every random draw of the second run must match the first
//! (`SimulationBuilder::check_determinism`). The storage engine, the shard
//! book, `record!` and the journal itself are under it.
//!
//! The nightly workflow gives each run more seeds.

use std::process::ExitCode;
use std::time::Duration;

use moonpool_sim::campaign::{self, Run};
use moonpool_sim::{Attrition, AttritionScope, Chaos, ChaosMode, Outage, SimulationBuilder};
use moonpool_sim_examples::journal::{
    Disk, JournalNode, JournalStrike, JournalWorkload, KeyStrike,
};
use moonpool_sim_examples::journal_chain::ChainNode;
use moonpool_sim_examples::journal_edges;
use moonpool_sim_examples::journal_space::SmallDisk;

/// A kill kept, in the page cache, sectors that a failed writeback left off
/// the device: the state in which a journal that reads the cache at its next
/// open takes a failed commit for a written one (fsyncgate).
const STRANDED_KEPT: &str = "disk: a kill kept sectors that a failed writeback stranded";

/// What the node writes.
#[derive(Clone, Copy)]
enum Writer {
    /// Random positions, overwrites and tombstones.
    Random,
    /// A hash chain.
    Chain,
}

/// The node on `disk`, for `seeds` seeds.
fn simulation(disk: Disk, writer: Writer, seeds: usize) -> SimulationBuilder {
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
        .set_iterations(seeds);
    match disk {
        // Rot, EIO, misdirected and phantom writes damage data the node has
        // no second copy of, and the strikes aim two faults at one batch:
        // the node checks that the journal reports that damage.
        Disk::Faulty => builder.fault_factory(|| Box::new(JournalStrike)),
        Disk::Honest => builder,
        // Damage aimed by the records the journal declared: the node holds
        // the journal to what the simulator counts.
        Disk::Keyed => builder.fault_factory(|| Box::new(KeyStrike)),
    }
}

/// What every run must reach.
const MUST_REACH: [&str; 6] = [
    "a replay stopped at its limit",
    "a merge deleted a pair",
    "merges ended the need for a merge",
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
/// kept the copy past a lost record, each rewrite of hint records that
/// declares them (the open's and the scrub's), the cut of damage past the last
/// batch, and damage on both copies of
/// a write that no open meets first.
const KEYED_MUST_REACH: [&str; 16] = [
    "a key strike rotted a long key in its key area",
    "a key strike rotted one location of a record",
    "an open on the keyed disk kept the copy past a lost record",
    "a key strike rotted two locations of a record",
    "a key strike rotted a byte of a file",
    "recovery wrote back the hints of the last batch",
    "a scrub rewrote a hint record from its entry",
    "a scrub cut damage past the last batch",
    "both copies of a live write rotted while the store ran",
    "both copies of a dead write rotted while the store ran",
    "a merge refused a live write whose two copies are damaged",
    "a merge passed a dead write whose two copies are damaged",
    "a replay named a live write whose two copies are damaged",
    "a commit refused a live write beside its own that is lost",
    "journal: an expand read a hint record wrong once, then right",
    "journal: an expand rebuilt a hint record from its entry",
];

/// What the runs of a random writer must reach: each way to cut a run of
/// positions that the index keeps as one.
const RUNS_MUST_REACH: [&str; 4] = [
    "a write took a position in the middle of a run",
    "a late write filled a hole between two positions",
    "a clear took a position in the middle of a run",
    "a floor cut a run in two",
];

/// What the index must meet in the runs of a random writer
/// (`moonpool_assertions::reachable!` in the journal).
const INDEX_MUST_REACH: [&str; 7] = [
    "journal: a put of a key that is an extent alone",
    "journal: a floor took one extent of a stretch and left another",
    "journal: a merge stopped in the middle of a stretch",
    "journal: a stretch holds a put, a clear and a put of one key",
    "journal: a stretch holds two puts of one key",
    "journal: a stretch that memory keeps answered again",
    "journal: an expand met a read error in a hint file",
];

/// What every run must reach on the seeds that draw byte keys
/// (`journal_store::Keys`): the empty key, a key in the key area, a key
/// of the largest size.
const BYTE_KEYS_MUST_REACH: [&str; 3] = [
    "the node put the empty byte key",
    "the node put a byte key in the key area",
    "the node put a byte key of exactly MAX_KEY bytes",
];

/// The run `name` of the node on `disk`, and what it must reach. The canary
/// runs a few of its seeds twice: each draw of the second run must match the
/// first.
fn run(name: &'static str, disk: Disk, writer: Writer, seeds: usize) -> Run {
    let run = Run::new(name, move || simulation(disk, writer, seeds))
        .must_reach(MUST_REACH)
        .must_reach(BYTE_KEYS_MUST_REACH)
        .canary(8);
    match writer {
        Writer::Random => run
            .must_reach(journal_edges::MUST_REACH)
            .must_reach(RUNS_MUST_REACH)
            .must_reach(INDEX_MUST_REACH),
        Writer::Chain => run,
    }
}

fn main() -> ExitCode {
    campaign::main([
        // A refused merge copy comes about 10 times in 50 seeds, but in a few of
        // them only: a run of 50 can miss it.
        run("faulty", Disk::Faulty, Writer::Random, 100),
        // More seeds: a seed is cheap, and the path this disk is for (a failed
        // writeback, then a restart that keeps the page cache, then a power
        // loss) needs three rare things in one seed.
        run("honest", Disk::Honest, Writer::Random, 500)
            .must_reach(FULL_DISK_MUST_REACH)
            .must_reach([STRANDED_KEPT]),
        // Damage aimed by the journal's own declarations: the keys are true.
        run("keyed", Disk::Keyed, Writer::Random, 200).must_reach(KEYED_MUST_REACH),
        run("chain-faulty", Disk::Faulty, Writer::Chain, 100),
        run("chain-honest", Disk::Honest, Writer::Chain, 200).must_reach(FULL_DISK_MUST_REACH),
    ])
}

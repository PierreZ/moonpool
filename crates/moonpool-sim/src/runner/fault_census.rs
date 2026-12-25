//! The census of the faults a campaign struck.
//!
//! A green campaign must also say whether its faults fired. The runner reads
//! each root seed's fault timeline ([`SIM_FAULT_EVENT_NAME`] events) and
//! counts, per fault kind, the seeds it struck in and its total. It also
//! counts, per fault family, the seeds that had it on: a family on in some
//! seed that never struck is flagged in the report, since a low-rate family
//! can stay silent for a whole campaign.

use std::collections::BTreeMap;

use crate::chaos::fault_events::SIM_FAULT_EVENT_NAME;
use crate::observability::{TraceEvent, TraceQuery};

/// How often one fault kind struck in a campaign.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FaultTally {
    /// The root seed runs it struck in at least once (a seed run twice,
    /// such as a repeated debug seed, counts twice).
    pub seeds: u64,
    /// How many times it struck, over every root seed.
    pub total: u64,
}

/// The families that shape every message or clock tick rather than strike
/// a moment: they have no fault event, and the census never flags them.
pub const SHAPING_FAMILIES: [&str; 3] = [
    "network: clock_drift",
    "network: buggified_delay",
    "network: pair_latency",
];

/// The census key of one fault: its kind, with the sub-kind of a storage
/// read or write fault (`storage_write_fault(eio)`);
/// `storage_crash_sectors(damage)` for a crash that lost, tore or left
/// latent a sector, and `storage_crash_sectors(rollback)` for one that only
/// put sectors back to their durable bytes. A fault a harness asked for is
/// `scripted <key>`, a strike of no family. `None` for what is not a fault:
/// the seed's setup (`chaos_families`, `chaos_regimes`), a repair
/// ([`is_repair`]) and a crash that kept every write.
pub(crate) fn census_key(event: &TraceEvent) -> Option<String> {
    let key = strike_key(event)?;
    // A harness's injection is no strike of a random family.
    if event.bool("scripted") == Some(true) {
        return Some(format!("scripted {key}"));
    }
    Some(key)
}

/// Whether `event` ends a fault: a restart, a healed partition, a machine
/// healthy again, a corrected wall clock. The census does not count it; the
/// story of a red seed shows it.
pub(crate) fn is_repair(event: &TraceEvent) -> bool {
    match event.str("kind") {
        Some(
            "process_restart"
            | "partition_healed"
            | "send_partition_healed"
            | "recv_partition_healed",
        ) => true,
        Some("slowness_changed") => ["cpu", "disk", "network"]
            .iter()
            .all(|factor| event.u64(factor) == Some(1)),
        Some("wall_clock_step") => event.bool("correction") == Some(true),
        _ => false,
    }
}

/// [`census_key`] before the scripted mark.
fn strike_key(event: &TraceEvent) -> Option<String> {
    let kind = event.str("kind")?;
    if is_repair(event) {
        return None;
    }
    match kind {
        "chaos_families" | "chaos_regimes" | "process_exit" => None,
        "storage_read_fault" => Some(format!("{kind}({})", event.str("read_kind").unwrap_or("?"))),
        "storage_write_fault" => Some(format!(
            "{kind}({})",
            event.str("write_kind").unwrap_or("?")
        )),
        "storage_crash_sectors" => {
            let touched = |fields: &[&str]| {
                fields
                    .iter()
                    .any(|field| event.str(field).is_some_and(|list| !list.is_empty()))
            };
            // Lost, latent and shorn sectors are the crash-damage family.
            // A sector kept old is the barrier model itself (and a
            // correlated rollback), and a lost synced write the
            // barrier-violation knob: neither is that family.
            if touched(&["lost", "latent", "shorn"]) {
                Some(format!("{kind}(damage)"))
            } else if touched(&["kept_old", "lost_synced"]) {
                Some(format!("{kind}(rollback)"))
            } else {
                None
            }
        }
        _ => Some(kind.to_owned()),
    }
}

/// The families (`network: x`, `storage: x`, as
/// [`ChaosFamilies`](crate::SimFaultEvent::ChaosFamilies) names them) that a
/// fault of census key `key` is a strike of. A fault no family draws (a
/// reboot, a `scripted` fault, a full disk, a crash rollback) has none.
#[must_use]
pub fn families_of(key: &str) -> &'static [&'static str] {
    match key {
        "interface_clogged" => &["network: clog"],
        "partition_created" | "send_partition_created" | "recv_partition_created" => {
            &["network: partition"]
        }
        "bit_flip" | "datagram_corrupted" => &["network: bit_flip"],
        "random_close" => &["network: random_close"],
        "connect_failed" | "connect_hang" => &["network: connect_failure"],
        "black_hole" => &["network: black_hole"],
        "datagram_lost" => &["network: datagram_loss"],
        "datagram_duplicated" => &["network: datagram_duplication"],
        "datagram_reordered" => &["network: datagram_reordering"],
        "storage_read_fault(eio)" => &["storage: read_eio"],
        "storage_read_fault(corruption)" | "storage_write_fault(corruption)" => {
            &["storage: corruption"]
        }
        "storage_read_fault(misdirected)" | "storage_write_fault(misdirected)" => {
            &["storage: misdirect"]
        }
        "storage_read_fault(corruption+misdirected)"
        | "storage_write_fault(corruption+misdirected)" => {
            &["storage: corruption", "storage: misdirect"]
        }
        "storage_read_fault(wrong_for_boots)" => &["storage: wrong_reads"],
        "storage_write_fault(eio)" => &["storage: write_eio"],
        "storage_write_fault(phantom)" => &["storage: phantom_write"],
        "storage_write_fault(writeback)" => &["storage: writeback_error"],
        "storage_sync_fault" => &["storage: sync_failure"],
        "storage_short_transfer" => &["storage: short_transfer"],
        "storage_dir_entry_lost" => &["storage: dir_entry_loss"],
        "storage_crash_sectors(damage)" => &["storage: crash_damage"],
        "disk_stall" | "disk_throttle" => &["storage: degradation"],
        "storage_disk_failure" => &["storage: disk_failure"],
        "storage_mutation_discarded" => &["storage: dropped_mutation_discard"],
        _ => &[],
    }
}

/// The faults of one seed's run.
#[derive(Debug, Clone, Default)]
pub(crate) struct SeedCensus {
    /// How many times each fault kind struck, by [`census_key`].
    pub(crate) counts: BTreeMap<String, u64>,
    /// The families the seed had on, as `network: x` and `storage: x`.
    pub(crate) families_on: Vec<String>,
}

/// Count the faults of the seed whose fault timeline is `timeline`.
pub(crate) fn seed_census(timeline: &dyn TraceQuery) -> SeedCensus {
    let mut census = SeedCensus::default();
    for event in timeline.snapshot(SIM_FAULT_EVENT_NAME) {
        if event.str("kind") == Some("chaos_families") {
            for side in ["network", "storage"] {
                let list = event.str(side).unwrap_or_default();
                census.families_on.extend(
                    list.split(',')
                        .filter(|name| !name.is_empty())
                        .map(|name| format!("{side}: {name}")),
                );
            }
        }
        if let Some(key) = census_key(&event) {
            *census.counts.entry(key).or_insert(0) += 1;
        }
    }
    census
}

/// The campaign census, folded one root seed at a time.
#[derive(Debug, Clone, Default)]
pub(crate) struct CampaignCensus {
    tallies: BTreeMap<String, FaultTally>,
    /// Per family, the seeds that had it on.
    families_on: BTreeMap<String, u64>,
}

impl CampaignCensus {
    /// Fold one root seed's faults in.
    pub(crate) fn add(&mut self, seed: &SeedCensus) {
        for (key, count) in &seed.counts {
            let tally = self.tallies.entry(key.clone()).or_default();
            tally.seeds += 1;
            tally.total += count;
        }
        for family in &seed.families_on {
            *self.families_on.entry(family.clone()).or_insert(0) += 1;
        }
    }

    /// The tally of each fault kind that struck.
    pub(crate) fn tallies(&self) -> BTreeMap<String, FaultTally> {
        self.tallies.clone()
    }

    /// The families that were on in some seed and never struck, each with
    /// the number of seeds that had it on. Shaping families are left out.
    pub(crate) fn never_struck(&self) -> BTreeMap<String, u64> {
        let struck: Vec<&str> = self
            .tallies
            .keys()
            .flat_map(|key| families_of(key).iter().copied())
            .collect();
        self.families_on
            .iter()
            .filter(|(family, _)| {
                !SHAPING_FAMILIES.contains(&family.as_str()) && !struck.contains(&family.as_str())
            })
            .map(|(family, seeds)| (family.clone(), *seeds))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{CampaignCensus, families_of, seed_census};
    use crate::chaos::SimFaultEvent;
    use crate::network::NetworkFault;
    use crate::observability::SimulationLayer;
    use crate::storage::StorageFault;

    /// Every family that strikes a moment maps from some census key, and
    /// only the shaping families have none.
    #[test]
    fn every_striking_family_has_a_census_key() {
        let keys = [
            "interface_clogged",
            "partition_created",
            "bit_flip",
            "random_close",
            "connect_failed",
            "black_hole",
            "datagram_lost",
            "datagram_duplicated",
            "datagram_reordered",
            "storage_read_fault(eio)",
            "storage_read_fault(corruption)",
            "storage_read_fault(misdirected)",
            "storage_read_fault(wrong_for_boots)",
            "storage_write_fault(eio)",
            "storage_write_fault(phantom)",
            "storage_write_fault(writeback)",
            "storage_sync_fault",
            "storage_short_transfer",
            "storage_dir_entry_lost",
            "storage_crash_sectors(damage)",
            "storage_write_fault(corruption+misdirected)",
            "disk_stall",
            "storage_disk_failure",
            "storage_mutation_discarded",
        ];
        let mapped: Vec<&str> = keys
            .iter()
            .flat_map(|key| families_of(key).iter().copied())
            .collect();
        let families = NetworkFault::ALL
            .iter()
            .map(|fault| format!("network: {}", fault.name()))
            .chain(
                StorageFault::ALL
                    .iter()
                    .map(|fault| format!("storage: {}", fault.name())),
            );
        for family in families {
            let shaping = super::SHAPING_FAMILIES.contains(&family.as_str());
            assert_eq!(
                mapped.contains(&family.as_str()),
                !shaping,
                "{family}: a striking family needs a census key"
            );
        }
    }

    /// A family that was on and struck is not flagged; one that was on and
    /// stayed silent is, with the seeds that had it on.
    #[test]
    fn a_silent_family_is_flagged() {
        let (handle, _guard) = SimulationLayer::new().install();
        handle.record_sim_fault(
            0,
            &SimFaultEvent::ChaosFamilies {
                network: "partition,clock_drift".to_owned(),
                storage: "phantom_write".to_owned(),
            },
        );
        handle.record_sim_fault(
            5,
            &SimFaultEvent::PartitionCreated {
                from: "10.0.1.1".to_owned(),
                to: "10.0.1.2".to_owned(),
            },
        );
        let seed = seed_census(&handle);
        assert_eq!(seed.counts.get("partition_created"), Some(&1));
        assert_eq!(seed.counts.len(), 1, "setup events are not faults");

        let mut campaign = CampaignCensus::default();
        campaign.add(&seed);
        campaign.add(&seed);
        let tally = campaign.tallies()["partition_created"];
        assert_eq!((tally.seeds, tally.total), (2, 2));
        let silent = campaign.never_struck();
        assert_eq!(
            silent.into_iter().collect::<Vec<_>>(),
            [("storage: phantom_write".to_owned(), 2)]
        );
    }

    fn crash(kept_old: &str, lost: &str) -> SimFaultEvent {
        SimFaultEvent::StorageCrashSectors {
            ip: "10.0.1.1".to_owned(),
            path: "f".to_owned(),
            kept_old: kept_old.to_owned(),
            kept_new: String::new(),
            clean: false,
            lost: lost.to_owned(),
            latent: String::new(),
            shorn: String::new(),
            lost_synced: String::new(),
            length_reverted: false,
        }
    }

    /// A crash that only put sectors back to their durable bytes is no
    /// strike of crash damage; one that lost a sector is.
    #[test]
    fn a_rollback_is_no_crash_damage() {
        let (handle, _guard) = SimulationLayer::new().install();
        handle.record_sim_fault(1, &crash("3,4", ""));
        let seed = seed_census(&handle);
        assert_eq!(
            seed.counts.keys().collect::<Vec<_>>(),
            ["storage_crash_sectors(rollback)"]
        );
        assert_eq!(families_of("storage_crash_sectors(rollback)"), [""; 0]);

        handle.record_sim_fault(2, &crash("", "7"));
        let seed = seed_census(&handle);
        assert_eq!(seed.counts.get("storage_crash_sectors(damage)"), Some(&1));
    }

    /// The end of a fault is no fault: a restart, a healed partition, a
    /// machine healthy again, a wall clock stepped back to its offset.
    #[test]
    fn a_repair_is_not_counted() {
        let ip = || "10.0.1.1".to_owned();
        let slowness = |disk| SimFaultEvent::SlownessChanged {
            ip: ip(),
            cpu: 1,
            disk,
            network: 1,
        };
        let step = |correction| SimFaultEvent::WallClockStep {
            ip: ip(),
            delta_ms: 5,
            correction,
        };
        let (handle, _guard) = SimulationLayer::new().install();
        for event in [
            slowness(7),
            slowness(1),
            step(false),
            step(true),
            SimFaultEvent::ProcessRestart { ip: ip() },
            SimFaultEvent::SendPartitionHealed { ip: ip() },
        ] {
            handle.record_sim_fault(1, &event);
        }
        let counts = seed_census(&handle).counts;
        assert_eq!(
            counts
                .iter()
                .map(|(k, n)| (k.as_str(), *n))
                .collect::<Vec<_>>(),
            [("slowness_changed", 1), ("wall_clock_step", 1)]
        );
    }

    /// A harness's injection is counted apart, and strikes no family.
    #[test]
    fn a_scripted_fault_strikes_no_family() {
        let (handle, _guard) = SimulationLayer::new().install();
        handle.record_sim_fault_as(
            1,
            &SimFaultEvent::PartitionCreated {
                from: "10.0.1.1".to_owned(),
                to: "10.0.1.2".to_owned(),
            },
            true,
        );
        let seed = seed_census(&handle);
        assert_eq!(
            seed.counts.keys().collect::<Vec<_>>(),
            ["scripted partition_created"]
        );
        assert_eq!(families_of("scripted partition_created"), [""; 0]);
    }
}

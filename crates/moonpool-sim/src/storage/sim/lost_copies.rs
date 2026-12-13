//! The fault engine read by the storage engine: a wiped process whose
//! rebuilt copy no `shard!` call lists yet counts as a lost copy in its
//! replicated group.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::time::Duration;

use moonpool_buggify::shard::{Declaration, Keep, replicas};
use moonpool_core::{LayoutRegion, OpenOptions, StorageFile, StorageProvider};

use crate::engine::Fault;
use crate::runner::shard::{GroupConfig, GroupFaults, ShardBook};
use crate::{
    CrashOutcome, DomainLevel, LocalityInfo, ReplicatedFaults, SECTOR_SIZE, SimWorld,
    StorageConfiguration,
};

const SECTOR: u64 = SECTOR_SIZE as u64;
const STRIPES: u64 = 12;

/// Three replicas, one per zone.
fn topology() -> BTreeMap<IpAddr, LocalityInfo> {
    ["a", "b", "c"]
        .into_iter()
        .enumerate()
        .map(|(at, zone)| (ip(at + 1), LocalityInfo::new("dc", zone, format!("m{at}"))))
        .collect()
}

fn ip(last: usize) -> IpAddr {
    format!("10.0.1.{last}").parse().expect("test IP")
}

/// One record per sector, the same stripe at the same offset everywhere.
fn layout() -> Vec<LayoutRegion> {
    (0..STRIPES)
        .map(|stripe| LayoutRegion {
            path: "replica".to_string(),
            bytes: stripe * SECTOR..(stripe + 1) * SECTOR,
            kind: "record",
            stripe: Some(stripe),
            shard: None,
        })
        .collect()
}

/// A world whose crashes lose every unsynced sector the pattern allows,
/// with a shard book that holds one shard on the three replicas.
fn world(seed: u64) -> (SimWorld, ShardBook) {
    let mut sim = SimWorld::new_with_seed(seed);
    sim.set_storage_config(StorageConfiguration {
        clean_crash_probability: 0.0,
        correlated_rollback_probability: 0.0,
        crash_lost_probability: 1.0,
        crash_latent_fault_probability: 0.0,
        shorn_write_probability: 0.0,
        length_survives_crash_probability: 1.0,
        ..StorageConfiguration::fast_local()
    });
    let book = ShardBook::new();
    book.add_group(
        "replicas",
        &[ip(1), ip(2), ip(3)],
        &GroupConfig {
            faults: GroupFaults::Dynamic,
            only: None,
        },
    );
    declare(&book, Some(Keep::Majority));
    sim.set_shard_book(Some(book.clone()));
    let _pattern =
        sim.draw_replicated_faults(ReplicatedFaults::new(DomainLevel::Zone), &topology());
    (sim, book)
}

/// The code lists the three replicas as whole copies of shard `s`.
fn declare(book: &ShardBook, keep: Option<Keep>) {
    book.declare(
        Some(ip(1)),
        Duration::ZERO,
        Declaration {
            name: "s".to_string(),
            keep,
            members: Some(replicas(["10.0.1.1", "10.0.1.2", "10.0.1.3"])),
            next: None,
            site: "lost_copies.rs",
        },
    );
}

/// Zone b's replica is wiped: the wipe lands and the process restarts
/// with an empty disk.
fn wipe_zone_b(book: &ShardBook) {
    book.admit(&Fault::Wipe(ip(2)))
        .expect("one wipe keeps a majority");
    book.crash_landed(ip(2));
    book.restarted(ip(2));
}

/// `owner` writes every record unsynced, then crashes: returns how many
/// sectors the crash lost.
fn lost_in_a_crash(sim: &mut SimWorld, owner: IpAddr) -> usize {
    sim.publish_layout(owner, &layout());
    let provider = sim.storage_provider(owner);
    crate::executor::Executor::new(0).block_on(sim.drive(async move {
        let file = provider
            .open("replica", OpenOptions::create_write())
            .await
            .expect("open");
        let len = usize::try_from(STRIPES).expect("small") * SECTOR_SIZE;
        file.write_at(0, &vec![0x5A; len])
            .await
            .expect("unsynced write");
    }));
    sim.simulate_crash_for_process(owner, true);
    sim.take_storage_crash_reports()
        .into_iter()
        .flat_map(|report| report.resolutions)
        .filter(|resolution| resolution.outcome == CrashOutcome::Lost)
        .count()
}

#[test]
fn a_wiped_replica_not_yet_declared_keeps_damage_out_of_the_other_zones() {
    let mut damaged_elsewhere_before = false;
    for seed in 0..20 {
        let (mut sim, book) = world(seed);
        // Zone b's replica was wiped and no declaration lists it again.
        wipe_zone_b(&book);
        assert_eq!(
            sim.lost_in_replicated_groups(),
            BTreeSet::from([ip(2)]),
            "seed {seed}"
        );
        for other in [ip(1), ip(3)] {
            assert_eq!(
                lost_in_a_crash(&mut sim, other),
                0,
                "seed {seed}: {other} took damage while zone b holds no copy"
            );
        }
        // The code lists the rebuilt copy: the pattern damages the other
        // zones again.
        declare(&book, None);
        assert!(sim.lost_in_replicated_groups().is_empty());
        damaged_elsewhere_before |= [ip(1), ip(3)]
            .into_iter()
            .any(|other| lost_in_a_crash(&mut sim, other) > 0);
    }
    assert!(
        damaged_elsewhere_before,
        "once declared again, some seed damages zone a or c"
    );
}

#[test]
fn a_wipe_counts_as_lost_from_its_decision() {
    let (sim, book) = world(1);
    book.admit(&Fault::Wipe(ip(2)))
        .expect("one wipe keeps a majority");
    assert_eq!(
        sim.lost_in_replicated_groups(),
        BTreeSet::from([ip(2)]),
        "a decided wipe holds no copy before it lands"
    );
}

#[test]
fn a_wipe_after_damage_in_another_zone_would_pass_the_tolerance() {
    let (mut sim, _book) = world(3);
    assert!(sim.wipe_keeps_tolerance(ip(2)), "no damage yet");
    let provider = sim.storage_provider(ip(1));
    sim.publish_layout(ip(1), &layout());
    crate::executor::Executor::new(0).block_on(sim.drive(async move {
        let file = provider
            .open("replica", OpenOptions::create_write())
            .await
            .expect("open");
        file.write_at(0, &[1; SECTOR_SIZE]).await.expect("write");
        file.sync_all().await.expect("sync");
        provider.sync_dir(".").await.expect("sync dir");
    }));
    sim.corrupt_process_file_bytes(ip(1), "replica", 0..SECTOR)
        .expect("corrupt");
    assert!(
        !sim.wipe_keeps_tolerance(ip(2)),
        "zone a holds damage: a wipe of zone b would leave stripe 0 no clean copy"
    );
    assert!(
        sim.wipe_keeps_tolerance(ip(1)),
        "wiping the damaged replica itself loses nothing more"
    );
}

#[test]
fn a_wiped_machine_of_a_random_group_counts_as_lost() {
    let mut sim = SimWorld::new_with_seed(1);
    sim.set_storage_config(StorageConfiguration::fast_local());
    let book = ShardBook::new();
    book.add_group(
        "replicas",
        &[ip(1), ip(2), ip(3)],
        &GroupConfig {
            faults: GroupFaults::Random,
            only: None,
        },
    );
    sim.set_shard_book(Some(book.clone()));
    let _pattern =
        sim.draw_replicated_faults(ReplicatedFaults::new(DomainLevel::Zone), &topology());
    book.admit(&Fault::Wipe(ip(2))).expect("nothing to protect");
    book.crash_landed(ip(2));
    book.restarted(ip(2));
    assert_eq!(
        sim.lost_in_replicated_groups(),
        BTreeSet::from([ip(2)]),
        "no declaration lists the machine again: its disk holds nothing"
    );
}

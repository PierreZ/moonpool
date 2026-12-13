//! Storage faults on the copies of a declared shard: each random family
//! that damages bytes asks the fault engine first, at the grain of a whole
//! copy, and lands only while the shard keeps what its rule says.

use std::net::IpAddr;

use crate::{local_runtime, run_as};
use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::engine::Kind;
use moonpool_sim::{Keep, LayoutRegion, SECTOR_SIZE, SimWorld, StorageConfiguration};

const SECTOR: u64 = SECTOR_SIZE as u64;

fn ips(count: u8) -> Vec<IpAddr> {
    (1..=count)
        .map(|at| format!("10.0.1.{at}").parse().expect("ip"))
        .collect()
}

/// One region over the first four sectors of `path`: a whole copy of
/// `shard`.
fn whole_layout(path: &str, shard: &str) -> Vec<LayoutRegion> {
    vec![LayoutRegion {
        path: path.to_string(),
        bytes: 0..4 * SECTOR,
        kind: "copy",
        stripe: None,
        shard: Some(shard.to_string()),
    }]
}

/// On `ip`: publish `path` as a whole copy of `shard`, write it and sync
/// it, name included. Returns how many fault records the writes left.
fn write_copy(sim: &mut SimWorld, ip: IpAddr, path: &'static str, shard: &'static str) -> usize {
    let regions = whole_layout(path, shard);
    local_runtime().block_on(async {
        run_as(sim, ip, move |provider| async move {
            provider.publish_layout(&regions).expect("publish");
            let file = provider
                .open(path, OpenOptions::create_write().read(true))
                .await
                .expect("open");
            for sector in 0..4u64 {
                // A failed write is a fault the program sees; the copy then
                // holds what it holds.
                let _ = file
                    .write_at(sector * SECTOR, &vec![0x5A; SECTOR_SIZE])
                    .await;
            }
            let _ = file.sync_all().await;
            let _ = provider.sync_dir(".").await;
        })
        .await;
    });
    sim.take_storage_fault_records()
        .into_iter()
        .filter(|record| record.path == path)
        .count()
}

/// Three replicas of `s` under `config`; each writes its copy in turn.
/// Returns how many replicas the family damaged.
fn damaged_replicas(seed: u64, keep: Keep, config: &StorageConfiguration) -> usize {
    let nodes = ips(3);
    let mut sim = SimWorld::new_with_seed(seed);
    let _shards = sim.install_shard_book(&nodes);
    moonpool_sim::shard!(
        "s",
        keep = keep,
        members = nodes.iter().map(ToString::to_string)
    );
    sim.set_storage_config(config.clone());
    let damaged = nodes
        .iter()
        .filter(|ip| write_copy(&mut sim, **ip, "copy", "s") > 0)
        .count();
    moonpool_sim::shard::clear_sink();
    damaged
}

/// Write corruption and phantom writes, each on at every write: a
/// majority shard of three loses at most one copy, a shard that may lose
/// two loses two, and a shard that must keep all loses none.
#[test]
fn random_damage_lands_only_where_the_shard_can_lose_the_copy() {
    let families = [
        StorageConfiguration {
            write_corruption_probability: 1.0,
            ..StorageConfiguration::fast_local()
        },
        StorageConfiguration {
            phantom_write_probability: 1.0,
            ..StorageConfiguration::fast_local()
        },
    ];
    for config in &families {
        for seed in 0..4 {
            assert_eq!(
                damaged_replicas(seed, Keep::Majority, config),
                1,
                "seed {seed}: {config:?}"
            );
            assert_eq!(
                damaged_replicas(seed, Keep::AllBut(2), config),
                2,
                "seed {seed}: {config:?}"
            );
            assert_eq!(
                damaged_replicas(seed, Keep::All, config),
                0,
                "seed {seed}: {config:?}"
            );
        }
    }
}

/// Two shards on one machine are judged apart: the damage the loose one
/// takes costs the strict one nothing.
#[test]
fn two_shards_on_one_machine_take_independent_damage() {
    let nodes = ips(3);
    let mut sim = SimWorld::new_with_seed(5);
    let _shards = sim.install_shard_book(&nodes);
    let members = || nodes.iter().map(ToString::to_string);
    moonpool_sim::shard!("strict", keep = Keep::All, members = members());
    moonpool_sim::shard!("loose", keep = Keep::AtLeast(1), members = members());
    sim.set_storage_config(StorageConfiguration {
        write_corruption_probability: 1.0,
        ..StorageConfiguration::fast_local()
    });
    let mut loose = 0;
    for ip in &nodes {
        assert_eq!(write_copy(&mut sim, *ip, "strict", "strict"), 0, "{ip}");
        if write_copy(&mut sim, *ip, "loose", "loose") > 0 {
            loose += 1;
        }
    }
    assert_eq!(loose, 2, "the loose shard keeps one copy");
    moonpool_sim::shard::clear_sink();
}

/// Write and sync three whole copies of `s`, damage the second out of band
/// when `damage_one`, then write the first copy again with every
/// background writeback failing and reverting the cache. Returns whether
/// that sync reported the failure, and the damage the engine refused.
fn fail_a_whole_copys_writeback(damage_one: bool) -> (bool, u64) {
    let nodes = ips(3);
    let mut sim = SimWorld::new_with_seed(7);
    sim.set_storage_config(StorageConfiguration::fast_local());
    let shards = sim.install_shard_book(&nodes);
    moonpool_sim::shard!(
        "s",
        keep = Keep::Majority,
        members = nodes.iter().map(ToString::to_string)
    );
    for ip in &nodes {
        write_copy(&mut sim, *ip, "registry", "s");
    }
    if damage_one {
        sim.corrupt_process_file_bytes(nodes[1], "registry", 0..SECTOR)
            .expect("corrupt");
    }
    sim.set_process_storage_config(
        nodes[0],
        StorageConfiguration {
            writeback_error_probability: 1.0,
            writeback_error_revert_probability: 1.0,
            ..StorageConfiguration::fast_local()
        },
    );
    let failed = local_runtime().block_on(async {
        run_as(&mut sim, nodes[0], move |provider| async move {
            let file = provider
                .open("registry", OpenOptions::read_write())
                .await
                .expect("open");
            file.write_at(0, &vec![0xA5; SECTOR_SIZE])
                .await
                .expect("write");
            file.sync_all().await.is_err()
        })
        .await
    });
    let refused = shards.counts().refused_of(Kind::Damage);
    moonpool_sim::shard::clear_sink();
    (failed, refused)
}

/// A failed writeback drops a whole copy's unsynced bytes as a crash
/// tears them: it lands only while the shard keeps a majority without
/// that copy (paros #851 (cell plan journals grow), seed
/// 2754680571775703918).
#[test]
fn a_failed_writeback_lands_only_where_the_shard_can_lose_the_copy() {
    let (failed, _) = fail_a_whole_copys_writeback(false);
    assert!(failed, "two other clean copies: the writeback fails");
    let (failed, refused) = fail_a_whole_copys_writeback(true);
    assert!(
        !failed,
        "the last copy the shard needs: the writeback lands"
    );
    assert!(refused > 0, "the engine refused the failure");
}

/// Write and sync three whole copies of `s` in a file whose directory
/// entry is never synced, damage the second out of band when `damage_one`,
/// then crash the first with every unsynced entry lost. Returns whether
/// its file still exists, and the damage the engine refused.
fn lose_a_whole_copys_entry(damage_one: bool) -> (bool, u64) {
    let nodes = ips(3);
    let mut sim = SimWorld::new_with_seed(7);
    sim.set_storage_config(StorageConfiguration::fast_local());
    let shards = sim.install_shard_book(&nodes);
    moonpool_sim::shard!(
        "s",
        keep = Keep::Majority,
        members = nodes.iter().map(ToString::to_string)
    );
    for ip in &nodes {
        let regions = whole_layout("registry", "s");
        local_runtime().block_on(async {
            run_as(&mut sim, *ip, move |provider| async move {
                provider.publish_layout(&regions).expect("publish");
                let file = provider
                    .open("registry", OpenOptions::create_write().read(true))
                    .await
                    .expect("open");
                file.write_at(0, &vec![0x5A; 4 * SECTOR_SIZE])
                    .await
                    .expect("write");
                // The bytes are durable; the name is not (no `sync_dir`).
                file.sync_all().await.expect("sync");
            })
            .await;
        });
    }
    if damage_one {
        sim.corrupt_process_file_bytes(nodes[1], "registry", 0..SECTOR)
            .expect("corrupt");
    }
    sim.set_process_storage_config(
        nodes[0],
        StorageConfiguration {
            unsynced_dir_entry_loss_probability: 1.0,
            ..StorageConfiguration::fast_local()
        },
    );
    sim.simulate_crash_for_process(nodes[0], true);
    let exists = local_runtime().block_on(async {
        run_as(&mut sim, nodes[0], move |provider| async move {
            provider.exists("registry").await.expect("exists")
        })
        .await
    });
    let refused = shards.counts().refused_of(Kind::Damage);
    moonpool_sim::shard::clear_sink();
    (exists, refused)
}

/// A crash that loses an unsynced directory entry loses the copy its file
/// holds: it lands only while the shard keeps a majority without that
/// copy.
#[test]
fn a_lost_directory_entry_lands_only_where_the_shard_can_lose_the_copy() {
    assert_eq!(
        lose_a_whole_copys_entry(false),
        (false, 0),
        "two other clean copies: the crash loses the entry"
    );
    let (exists, refused) = lose_a_whole_copys_entry(true);
    assert!(exists, "the last copy the shard needs: the entry stays");
    assert!(refused > 0, "the engine refused the loss");
}

/// A latent read error costs the reads of its whole 4 KiB page: the page
/// cache and a direct read move whole pages. A read of a page's first
/// sector, which no region names, takes the copy in its sixth sector with
/// it: the engine weighs the whole page before it lets the error land.
#[test]
fn a_latent_read_error_costs_its_whole_page() {
    let nodes = ips(3);
    let mut sim = SimWorld::new_with_seed(7);
    let _shards = sim.install_shard_book(&nodes);
    moonpool_sim::shard!(
        "s",
        keep = Keep::Majority,
        members = nodes.iter().map(ToString::to_string)
    );
    let regions = vec![LayoutRegion {
        path: "registry".to_string(),
        bytes: 5 * SECTOR..6 * SECTOR,
        kind: "registry",
        stripe: None,
        shard: Some("s".to_string()),
    }];
    for ip in &nodes {
        let regions = regions.clone();
        local_runtime().block_on(async {
            run_as(&mut sim, *ip, move |provider| async move {
                provider.publish_layout(&regions).expect("publish");
                let file = provider
                    .open("registry", OpenOptions::create_write().read(true))
                    .await
                    .expect("open");
                file.write_at(0, &vec![0x5A; 16 * SECTOR_SIZE])
                    .await
                    .expect("write");
                file.sync_all().await.expect("sync");
            })
            .await;
        });
    }
    let read = |sim: &mut SimWorld, ip: IpAddr, sector: u64| {
        local_runtime().block_on(async {
            run_as(sim, ip, move |provider| async move {
                let file = provider
                    .open("registry", OpenOptions::read_only())
                    .await
                    .expect("open");
                let mut buf = vec![0; SECTOR_SIZE];
                file.read_at(sector * SECTOR, &mut buf).await.is_ok()
            })
            .await
        })
    };
    sim.set_storage_config(StorageConfiguration {
        read_eio_probability: 1.0,
        ..StorageConfiguration::fast_local()
    });
    assert!(!read(&mut sim, nodes[0], 0), "the first copy may be lost");
    assert!(
        read(&mut sim, nodes[1], 0),
        "the second copy cannot be lost: its page is weighed whole"
    );
    sim.set_storage_config(StorageConfiguration::fast_local());
    assert!(!read(&mut sim, nodes[0], 5), "the page stays unreadable");
    assert!(read(&mut sim, nodes[0], 8), "the next page reads");
    moonpool_sim::shard::clear_sink();
}

/// A machine whose group takes no damage gets no storage fault of any
/// family, while the others keep theirs.
#[test]
fn an_immune_machine_takes_no_storage_fault() {
    let nodes = ips(2);
    let mut sim = SimWorld::new_with_seed(3);
    sim.set_storage_immune(std::iter::once(nodes[0]).collect());
    sim.set_storage_config(StorageConfiguration {
        write_corruption_probability: 1.0,
        phantom_write_probability: 1.0,
        write_eio_probability: 1.0,
        ..StorageConfiguration::fast_local()
    });
    assert!(sim.is_storage_immune(nodes[0]));
    assert_eq!(write_copy(&mut sim, nodes[0], "copy", "s"), 0, "immune");
    assert!(
        write_copy(&mut sim, nodes[1], "copy", "s") > 0,
        "not immune"
    );
}

//! Storage faults on the copies of a declared shard: each random family
//! that damages bytes asks the fault engine first. The machine's whole disk
//! is its copy of every shard it holds, so a fault lands
//! only while every shard of the machine keeps what its rule says.

use std::{io::ErrorKind, net::IpAddr};

use crate::{local_runtime, run_as};
use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::engine::Kind;
use moonpool_sim::{DiskCapacity, Keep, SECTOR_SIZE, SimWorld, StorageConfiguration};

const SECTOR: u64 = SECTOR_SIZE as u64;

fn ips(count: u8) -> Vec<IpAddr> {
    (1..=count)
        .map(|at| format!("10.0.1.{at}").parse().expect("ip"))
        .collect()
}

/// On `ip`: write `path` and sync it, name included. Returns how many
/// fault records the writes left.
fn write_copy(sim: &mut SimWorld, ip: IpAddr, path: &'static str) -> usize {
    local_runtime().block_on(async {
        run_as(sim, ip, move |provider| async move {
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
        .filter(|ip| write_copy(&mut sim, **ip, "copy") > 0)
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

/// Two shards on one machine: its disk is its copy of both, so the strict shard, which must keep every copy, refuses the
/// damage the loose one could pay.
#[test]
fn damage_costs_every_shard_of_the_machine() {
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
    for ip in &nodes {
        assert_eq!(write_copy(&mut sim, *ip, "strict"), 0, "{ip}");
        assert_eq!(write_copy(&mut sim, *ip, "loose"), 0, "{ip}");
    }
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
        write_copy(&mut sim, *ip, "registry");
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

/// Write and sync three whole copies of `s`, damage the second out of band
/// when `damage_one`, then overwrite the first copy's synced bytes and sync
/// them with every sync failing. Returns whether that sync failed, and the
/// reboots the engine refused. A failed sync is an error the program may
/// answer with a crash of its own, and the overwrite is not durable yet: the
/// engine judges the crash the error may cause (moonpool #672).
fn fail_a_dirty_copys_sync(damage_one: bool, directory: bool) -> (bool, u64) {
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
        write_copy(&mut sim, *ip, "registry");
    }
    if damage_one {
        sim.corrupt_process_file_bytes(nodes[1], "registry", 0..SECTOR)
            .expect("corrupt");
    }
    sim.set_process_storage_config(
        nodes[0],
        StorageConfiguration {
            sync_failure_probability: 1.0,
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
            if directory {
                provider.sync_dir(".").await.is_err()
            } else {
                file.sync_all().await.is_err()
            }
        })
        .await
    });
    let refused = shards.counts().refused_of(Kind::Reboot);
    moonpool_sim::shard::clear_sink();
    (failed, refused)
}

/// A failed sync and a failed directory sync land only where the crash
/// they may cause keeps the shard within its rule.
#[test]
fn a_failed_sync_lands_only_where_its_crash_may() {
    for directory in [false, true] {
        let (failed, _) = fail_a_dirty_copys_sync(false, directory);
        assert!(
            failed,
            "two other clean copies: the sync fails ({directory})"
        );
        let (failed, refused) = fail_a_dirty_copys_sync(true, directory);
        assert!(
            !failed,
            "the last copy the shard needs: the sync succeeds ({directory})"
        );
        assert!(refused > 0, "the engine refused the crash ({directory})");
    }
}

/// Write and sync three whole copies of `s`, damage the second out of band
/// when `damage_one`, then fill the first machine's disk and grow its copy:
/// a write past the end, or an `allocate` when `allocate`. Returns whether
/// that growth met `ENOSPC`, and the reboots the engine allowed and
/// refused. A full disk is an error the program may answer with a crash of
/// its own: the engine judges that crash.
fn fill_a_copys_disk(damage_one: bool, allocate: bool) -> (bool, u64, u64) {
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
        write_copy(&mut sim, *ip, "registry");
    }
    if damage_one {
        sim.corrupt_process_file_bytes(nodes[1], "registry", 0..SECTOR)
            .expect("corrupt");
    }
    sim.set_disk_capacity(nodes[0], Some(DiskCapacity::new(4 * SECTOR)));
    let full = local_runtime().block_on(async {
        run_as(&mut sim, nodes[0], move |provider| async move {
            let file = provider
                .open("registry", OpenOptions::read_write())
                .await
                .expect("open");
            let grown = if allocate {
                file.allocate(5 * SECTOR).await
            } else {
                file.write_at(4 * SECTOR, &vec![0xA5; SECTOR_SIZE])
                    .await
                    .map(drop)
            };
            match grown {
                Ok(()) => false,
                Err(error) => {
                    assert_eq!(error.kind(), ErrorKind::StorageFull, "only a full disk");
                    true
                }
            }
        })
        .await
    });
    let counts = shards.counts();
    moonpool_sim::shard::clear_sink();
    (
        full,
        counts.allowed_of(Kind::Reboot),
        counts.refused_of(Kind::Reboot),
    )
}

/// A full disk refuses a write or an `allocate` only where the crash it may
/// cause keeps the shard within its rule; elsewhere the growth fits.
#[test]
fn a_full_disk_refuses_growth_only_where_its_crash_may() {
    for allocate in [false, true] {
        let (full, allowed, _) = fill_a_copys_disk(false, allocate);
        assert!(
            full,
            "two other clean copies: the disk is full ({allocate})"
        );
        assert!(allowed > 0, "the engine admitted the crash ({allocate})");
        let (full, _, refused) = fill_a_copys_disk(true, allocate);
        assert!(
            !full,
            "the last copy the shard needs: the growth fits ({allocate})"
        );
        assert!(refused > 0, "the engine refused the crash ({allocate})");
    }
}

/// A growth that fits because the engine refused its crash, or because its
/// future was dropped, leaves a disk that is full, not more than full: a
/// sector given back makes room for a sector.
#[test]
fn a_disk_is_never_more_than_full() {
    for dropped in [false, true] {
        let nodes = ips(3);
        let mut sim = SimWorld::new_with_seed(7);
        sim.set_storage_config(StorageConfiguration::fast_local());
        let _shards = sim.install_shard_book(&nodes);
        moonpool_sim::shard!(
            "s",
            keep = Keep::Majority,
            members = nodes.iter().map(ToString::to_string)
        );
        for ip in &nodes {
            write_copy(&mut sim, *ip, "registry");
        }
        // The last copy the shard needs: the engine refuses each crash.
        sim.corrupt_process_file_bytes(nodes[1], "registry", 0..SECTOR)
            .expect("corrupt");
        sim.set_disk_capacity(nodes[0], Some(DiskCapacity::new(4 * SECTOR)));
        local_runtime().block_on(async {
            run_as(&mut sim, nodes[0], move |provider| async move {
                let file = provider
                    .open("registry", OpenOptions::read_write())
                    .await
                    .expect("open");
                let data = vec![0xA5; 3 * SECTOR_SIZE];
                if dropped {
                    let mut write = Box::pin(file.write_at(4 * SECTOR, &data));
                    assert!(futures::poll!(write.as_mut()).is_pending());
                    drop(write);
                    // The sync lands after the write it covers.
                    file.sync_all().await.expect("sync");
                } else {
                    file.write_at(4 * SECTOR, &data).await.expect("it fits");
                }
            })
            .await;
        });
        let space = sim.disk_space(nodes[0]).expect("a size");
        assert_eq!((space.total_bytes, space.free_bytes), (7 * SECTOR, 0));
        local_runtime().block_on(async {
            run_as(&mut sim, nodes[0], move |provider| async move {
                let file = provider
                    .open("registry", OpenOptions::read_write())
                    .await
                    .expect("open");
                file.set_len(6 * SECTOR).await.expect("shrink");
            })
            .await;
        });
        let space = sim.disk_space(nodes[0]).expect("a size");
        assert_eq!(space.free_bytes, SECTOR, "dropped: {dropped}");
        moonpool_sim::shard::clear_sink();
    }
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
        local_runtime().block_on(async {
            run_as(&mut sim, *ip, move |provider| async move {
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
/// cache and a direct read move whole pages. The engine lets it land on
/// one copy of a majority shard and refuses it on a second.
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
    for ip in &nodes {
        local_runtime().block_on(async {
            run_as(&mut sim, *ip, move |provider| async move {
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
        "the second copy cannot be lost"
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
    assert_eq!(write_copy(&mut sim, nodes[0], "copy"), 0, "immune");
    assert!(write_copy(&mut sim, nodes[1], "copy") > 0, "not immune");
}

/// Each node writes three records of `s` (ids 0, 1 and 2), one sector
/// each, declared with `record!` just before the write, then a fourth
/// sector that no record names.
fn write_records(sim: &mut SimWorld, ip: IpAddr) {
    local_runtime().block_on(async {
        run_as(sim, ip, move |provider| async move {
            provider.create_dir_all("d").await.expect("dir");
            let file = provider
                .open("d/data", OpenOptions::create_write().read(true))
                .await
                .expect("open");
            for id in 0..3u64 {
                let at = id * SECTOR;
                moonpool_sim::record!("s", id, [("d/data", at..at + SECTOR)]);
                file.write_at(at, &vec![0x5A; SECTOR_SIZE])
                    .await
                    .expect("write");
            }
            file.write_at(3 * SECTOR, &vec![0xA5; SECTOR_SIZE])
                .await
                .expect("write");
            file.sync_all().await.expect("sync");
            provider.sync_dir("d").await.expect("sync dir");
        })
        .await;
    });
}

/// Helical damage, as the simulator of `TigerBeetle` does it: every record is
/// damaged, each on a different machine, and every record still has a
/// clean majority. A second damage of one record, or damage that no record
/// names, is refused.
#[test]
fn every_record_may_rot_each_on_a_different_machine() {
    let nodes = ips(3);
    let mut sim = SimWorld::new_with_seed(11);
    sim.set_storage_config(StorageConfiguration::fast_local());
    let shards = sim.install_shard_book(&nodes);
    moonpool_sim::shard!(
        "s",
        keep = Keep::Majority,
        members = nodes.iter().map(ToString::to_string)
    );
    for ip in &nodes {
        write_records(&mut sim, *ip);
    }
    let rot = |sim: &mut SimWorld, node: usize, bytes: std::ops::Range<u64>| {
        sim.corrupt_process_file_bytes_gated(nodes[node], "d/data", bytes)
            .expect("corrupt")
    };
    for (node, id) in [(0, 0u64), (1, 1), (2, 2)] {
        assert!(
            rot(&mut sim, node, id * SECTOR..id * SECTOR + 8),
            "record {id} may rot on node {node}"
        );
    }
    assert!(
        !rot(&mut sim, 1, 0..8),
        "record 0 is already damaged on node 0"
    );
    assert!(
        !rot(&mut sim, 0, 3 * SECTOR..3 * SECTOR + 8),
        "bytes no record names cost node 0's whole copy"
    );
    assert!(
        rot(&mut sim, 0, 8..16),
        "record 0 is lost on node 0 already: more damage costs nothing"
    );
    let counts = shards.counts();
    assert_eq!(counts.refused_of(Kind::Damage), 2, "{counts:?}");
    moonpool_sim::shard::clear_sink();
}

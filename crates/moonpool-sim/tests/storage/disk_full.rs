//! A disk with a capacity fills up.
//!
//! A write past the end of a file, or a `set_len` that grows one, fails with
//! `ENOSPC` (`io::ErrorKind::StorageFull`) when its growth does not fit, and
//! none of its bytes land, or a write moves the part that fits. A write inside a file's length needs no space.
//! Deleting or shrinking a file frees space at once, also before the
//! directory sync that makes a delete durable. Recovery mode lifts
//! every capacity. Only the coin of a short write draws from the random
//! stream.

use std::{future::Future, io::ErrorKind, net::IpAddr, pin::pin, task::Poll};

use moonpool_core::{DiskSpace, OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::{DiskCapacity, SimFaultEvent, SimWorld, StorageConfiguration, rng_call_count};

fn ip(last_octet: u8) -> IpAddr {
    format!("10.0.1.{last_octet}")
        .parse()
        .expect("valid test IP")
}

fn settle<F: Future>(sim: &mut SimWorld, future: F) -> F::Output {
    match sim.settle(pin!(future)) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("a disk-full future parked"),
    }
}

fn world() -> SimWorld {
    let mut sim = SimWorld::new_with_seed(20_261_018);
    sim.set_storage_config(StorageConfiguration::fast_local());
    sim
}

fn open(sim: &mut SimWorld, owner: IpAddr, path: &str) -> moonpool_sim::storage::SimStorageFile {
    let provider = sim.storage_provider(owner);
    settle(
        sim,
        provider.open(path, OpenOptions::create_write().read(true)),
    )
    .expect("open")
}

fn full_faults(sim: &SimWorld) -> usize {
    sim.take_faults()
        .iter()
        .filter(|record| {
            matches!(&record.event, SimFaultEvent::StorageWriteFault { write_kind, .. } if write_kind == "full")
        })
        .count()
}

#[test]
fn a_write_that_does_not_fit_fails_with_enospc_and_lands_nothing() {
    let mut sim = world();
    sim.set_disk_capacity(ip(1), Some(DiskCapacity::new(1_000)));
    let file = open(&mut sim, ip(1), "data.bin");

    settle(&mut sim, file.write_at(0, &[7; 600])).expect("600 bytes fit");
    let refused = settle(&mut sim, file.write_at(600, &[8; 401])).expect_err("401 more do not");
    assert_eq!(refused.kind(), ErrorKind::StorageFull);
    assert_eq!(settle(&mut sim, file.size()).expect("size"), 600);
    assert_eq!(full_faults(&sim), 1, "the refusal is one fault event");
    assert_eq!(
        sim.disk_space(ip(1)),
        Some(DiskSpace {
            total_bytes: 1_000,
            free_bytes: 400
        })
    );

    // Exactly what is left still fits, and a rewrite inside the file needs
    // no space at all on the full disk.
    settle(&mut sim, file.write_at(600, &[8; 400])).expect("400 bytes fit");
    assert_eq!(sim.disk_space(ip(1)).map(|space| space.free_bytes), Some(0));
    settle(&mut sim, file.write_at(0, &[9; 1_000])).expect("a rewrite needs no space");
    let mut back = vec![0; 1_000];
    settle(&mut sim, file.read_at(0, &mut back)).expect("read");
    assert_eq!(back, vec![9; 1_000]);
}

#[test]
fn deleting_or_shrinking_a_file_frees_its_space() {
    let mut sim = world();
    sim.set_disk_capacity(ip(1), Some(DiskCapacity::new(1_000)));
    let provider = sim.storage_provider(ip(1));
    let old = open(&mut sim, ip(1), "old.bin");
    let new = open(&mut sim, ip(1), "new.bin");
    settle(&mut sim, old.write_at(0, &[1; 900])).expect("fits");

    // A grown `set_len` is a hole, as `ftruncate` on Linux: it needs no
    // space, and the write into the hole is what fails.
    settle(&mut sim, new.set_len(200)).expect("a hole needs no space");
    assert_eq!(
        sim.disk_space(ip(1)).map(|space| space.free_bytes),
        Some(100)
    );
    let refused = settle(&mut sim, new.write_at(0, &[2; 200]))
        .expect_err("a write into the hole does not fit");
    assert_eq!(refused.kind(), ErrorKind::StorageFull);

    settle(&mut sim, old.set_len(700)).expect("a shrink always fits");
    settle(&mut sim, new.write_at(0, &[2; 200])).expect("the shrink freed 200 bytes");

    drop(old);
    settle(&mut sim, provider.delete("old.bin")).expect("delete");
    settle(&mut sim, new.write_at(200, &[2; 800])).expect("the delete freed the rest");
    assert_eq!(sim.disk_space(ip(1)).map(|space| space.free_bytes), Some(0));
}

#[test]
fn an_amplified_disk_fills_faster_and_other_disks_are_unaffected() {
    let mut sim = world();
    sim.set_disk_capacity(ip(1), Some(DiskCapacity::new(1_000).amplified(4)));
    let small = open(&mut sim, ip(1), "data.bin");
    let roomy = open(&mut sim, ip(2), "data.bin");

    settle(&mut sim, small.write_at(0, &[1; 250])).expect("250 bytes count 1,000");
    let refused =
        settle(&mut sim, small.write_at(250, &[1])).expect_err("one more byte does not fit");
    assert_eq!(refused.kind(), ErrorKind::StorageFull);
    settle(&mut sim, roomy.write_at(0, &[1; 10_000])).expect("a disk with no capacity has room");
    assert_eq!(sim.disk_space(ip(2)), None);
}

#[test]
fn a_capacity_holds_across_a_crash() {
    let mut sim = world();
    sim.set_disk_capacity(ip(1), Some(DiskCapacity::new(100)));
    let file = open(&mut sim, ip(1), "data.bin");
    settle(&mut sim, file.write_at(0, &[1; 100])).expect("fits");
    settle(&mut sim, file.sync_all()).expect("sync");
    drop(file);
    sim.simulate_crash_for_process(ip(1), true);

    let file = open(&mut sim, ip(1), "data.bin");
    let refused = settle(&mut sim, file.write_at(100, &[1])).expect_err("still full after a crash");
    assert_eq!(refused.kind(), ErrorKind::StorageFull);
}

#[test]
fn recovery_mode_lifts_every_capacity_and_refuses_new_ones() {
    let mut sim = world();
    sim.set_disk_capacity(ip(1), Some(DiskCapacity::new(10)));
    let file = open(&mut sim, ip(1), "data.bin");
    assert_eq!(
        settle(&mut sim, file.write_at(0, &[1; 11]))
            .expect_err("full")
            .kind(),
        ErrorKind::StorageFull
    );

    sim.enter_recovery_mode();
    assert_eq!(sim.disk_capacity(ip(1)), None);
    settle(&mut sim, file.write_at(0, &[1; 11])).expect("the tail has room");
    sim.set_disk_capacity(ip(1), Some(DiskCapacity::new(10)));
    assert_eq!(
        sim.disk_capacity(ip(1)),
        None,
        "recovery mode ignores a new capacity"
    );
}

#[test]
fn a_capacity_draws_nothing_from_the_random_stream() {
    let draws = |capacity: Option<DiskCapacity>| {
        let mut sim = world();
        sim.set_disk_capacity(ip(1), capacity);
        let file = open(&mut sim, ip(1), "data.bin");
        let before = rng_call_count();
        settle(&mut sim, file.write_at(0, &[1; 64])).expect("fits");
        settle(&mut sim, file.sync_all()).expect("sync");
        rng_call_count() - before
    };
    assert_eq!(draws(None), draws(Some(DiskCapacity::new(1 << 20))));
}

#[test]
fn allocate_reserves_space_and_a_set_len_hole_does_not() {
    let mut sim = world();
    sim.set_disk_capacity(ip(1), Some(DiskCapacity::new(1_000)));
    let reserved = open(&mut sim, ip(1), "reserved.bin");
    let other = open(&mut sim, ip(1), "other.bin");

    let refused = settle(&mut sim, reserved.allocate(1_001)).expect_err("too large to reserve");
    assert_eq!(refused.raw_os_error(), Some(28), "ENOSPC");
    assert_eq!(
        settle(&mut sim, reserved.size()).expect("size"),
        0,
        "nothing changed"
    );

    settle(&mut sim, reserved.allocate(800)).expect("fits");
    assert_eq!(settle(&mut sim, reserved.size()).expect("size"), 800);
    assert_eq!(
        sim.disk_space(ip(1)).map(|space| space.free_bytes),
        Some(200)
    );
    let mut zeros = vec![1; 800];
    settle(&mut sim, reserved.read_at(0, &mut zeros)).expect("read");
    assert_eq!(zeros, vec![0; 800], "an allocated range reads as zeros");

    settle(&mut sim, other.write_at(0, &[3; 200])).expect("the rest fits");
    settle(&mut sim, reserved.write_at(0, &[4; 800])).expect("a reserved range needs no space");
    assert_eq!(sim.disk_space(ip(1)).map(|space| space.free_bytes), Some(0));
}

/// A deleted file frees its space at once, also when its name was durable
/// (the directory was synced before the delete). A crash before the next
/// directory sync brings the file back, with its space.
#[test]
fn deleting_a_file_with_a_durable_name_frees_its_space() {
    let mut sim = world();
    sim.set_disk_capacity(ip(1), Some(DiskCapacity::new(8_192)));
    let provider = sim.storage_provider(ip(1));
    let old = open(&mut sim, ip(1), "a");
    settle(&mut sim, old.write_at(0, &[1; 8_192])).expect("fits");
    settle(&mut sim, old.sync_all()).expect("sync");
    settle(&mut sim, provider.sync_dir(".")).expect("durable name");
    drop(old);
    assert_eq!(sim.disk_space(ip(1)).map(|space| space.free_bytes), Some(0));

    settle(&mut sim, provider.delete("a")).expect("delete");
    assert_eq!(
        sim.disk_space(ip(1)).map(|space| space.free_bytes),
        Some(8_192),
        "the delete frees the space before the directory sync"
    );
    let new = open(&mut sim, ip(1), "b");
    settle(&mut sim, new.write_at(0, &[2; 4_096])).expect("the freed space is usable");

    settle(&mut sim, provider.sync_dir(".")).expect("sync the delete");
    assert_eq!(
        sim.disk_space(ip(1)).map(|space| space.free_bytes),
        Some(4_096),
        "the directory sync keeps the space free"
    );
    settle(&mut sim, new.write_at(4_096, &[2; 4_096])).expect("the rest fits");
}

/// Before the directory sync, a crash may bring a deleted file back: its
/// space is used again.
#[test]
fn a_crash_that_brings_a_deleted_file_back_uses_its_space_again() {
    let mut sim = world();
    sim.set_disk_capacity(ip(1), Some(DiskCapacity::new(8_192)));
    let provider = sim.storage_provider(ip(1));
    let old = open(&mut sim, ip(1), "a");
    settle(&mut sim, old.write_at(0, &[1; 4_096])).expect("fits");
    settle(&mut sim, old.sync_all()).expect("sync");
    settle(&mut sim, provider.sync_dir(".")).expect("durable name");
    drop(old);
    settle(&mut sim, provider.delete("a")).expect("delete");
    assert_eq!(
        sim.disk_space(ip(1)).map(|space| space.free_bytes),
        Some(8_192)
    );

    sim.simulate_crash_for_process(ip(1), true);
    let provider = sim.storage_provider(ip(1));
    if settle(&mut sim, provider.exists("a")).expect("exists") {
        assert_eq!(
            sim.disk_space(ip(1)).map(|space| space.free_bytes),
            Some(4_096),
            "the file came back with its space"
        );
    } else {
        assert_eq!(
            sim.disk_space(ip(1)).map(|space| space.free_bytes),
            Some(8_192)
        );
    }
}

/// A crash that undoes a truncation, whose space another file took, leaves
/// a disk that is full, not more than full: what the program frees next is
/// there for its next write.
#[test]
fn a_crash_never_leaves_a_disk_more_than_full() {
    let mut came_back = 0;
    for seed in 0..20 {
        let mut sim = SimWorld::new_with_seed(seed);
        sim.set_storage_config(StorageConfiguration::fast_local());
        sim.set_disk_capacity(ip(1), Some(DiskCapacity::new(8_192)));
        let provider = sim.storage_provider(ip(1));
        let old = open(&mut sim, ip(1), "old");
        let new = open(&mut sim, ip(1), "new");
        settle(&mut sim, old.write_at(0, &[1; 8_192])).expect("fits");
        settle(&mut sim, old.sync_all()).expect("sync");
        settle(&mut sim, provider.sync_dir(".")).expect("durable names");
        settle(&mut sim, old.set_len(4_096)).expect("shrink");
        settle(&mut sim, new.write_at(0, &[2; 4_096])).expect("takes the space");
        settle(&mut sim, new.sync_all()).expect("sync");
        drop((old, new));

        sim.simulate_crash_for_process(ip(1), true);
        let provider = sim.storage_provider(ip(1));
        let old = settle(&mut sim, provider.open("old", OpenOptions::read_write())).expect("open");
        if settle(&mut sim, old.size()).expect("size") == 4_096 {
            continue;
        }
        came_back += 1;
        assert_eq!(
            sim.disk_space(ip(1)),
            Some(DiskSpace {
                total_bytes: 12_288,
                free_bytes: 0
            })
        );
        settle(&mut sim, old.set_len(4_096)).expect("shrink");
        let new = settle(&mut sim, provider.open("new", OpenOptions::read_write())).expect("open");
        settle(&mut sim, new.write_at(4_096, &[2; 4_096])).expect("the freed space is there");
    }
    assert!(came_back > 0, "no crash undid the truncation");
}

/// Where a part of a write fits, the disk moves that part and returns its
/// length, or refuses the write whole. The next write is refused.
#[test]
fn a_write_may_take_the_last_space_and_come_back_short() {
    let (mut short, mut whole) = (0, 0);
    for seed in 0..40 {
        let mut sim = SimWorld::new_with_seed(seed);
        sim.set_storage_config(StorageConfiguration::fast_local());
        sim.set_disk_capacity(ip(1), Some(DiskCapacity::new(2_000)));
        let file = open(&mut sim, ip(1), "data.bin");
        settle(&mut sim, file.write_at(0, &[1; 512])).expect("fits");
        // 1,488 bytes are free: two sectors and a part of one.
        let written = match settle(&mut sim, file.write_at(512, &[2; 4_096])) {
            Ok(written) => {
                short += 1;
                written
            }
            Err(error) => {
                assert_eq!(error.kind(), ErrorKind::StorageFull);
                whole += 1;
                0
            }
        };
        assert!(written == 0 || written == 1_024, "{written} bytes");
        let end = 512 + written as u64;
        assert_eq!(settle(&mut sim, file.size()).expect("size"), end);
        if written > 0 {
            let refused = settle(&mut sim, file.write_at(end, &[2; 3_072])).expect_err("full");
            assert_eq!(refused.kind(), ErrorKind::StorageFull);
            let mut back = vec![0; written];
            settle(&mut sim, file.read_at(512, &mut back)).expect("read");
            assert_eq!(back, vec![2; written]);
        }
    }
    assert!(short > 0 && whole > 0, "{short} short, {whole} whole");
}

/// A size above the limit of a simulated file, such as a damaged length,
/// fails with `EFBIG` in place of an allocation in the host's memory.
#[test]
fn a_file_above_the_size_limit_is_refused() {
    let mut sim = world();
    let file = open(&mut sim, ip(1), "data.bin");
    for (call, refused) in [
        ("set_len", settle(&mut sim, file.set_len(1 << 60))),
        ("allocate", settle(&mut sim, file.allocate(1 << 60))),
        (
            "write_at",
            settle(&mut sim, file.write_at(u64::MAX - 1, &[1; 8])).map(drop),
        ),
    ] {
        let error = refused.expect_err(call);
        assert_eq!(error.kind(), ErrorKind::FileTooLarge, "{call}: {error}");
    }
    assert_eq!(settle(&mut sim, file.size()).expect("size"), 0);
}

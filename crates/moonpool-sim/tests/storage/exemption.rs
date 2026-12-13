//! The storage exemption: a file whose path the harness exempts takes no
//! storage fault of any family, while every other file keeps them, and the
//! random stream is the same with or without the exemption.
//!
//! Each family is switched on alone, at probability 1, and one workload runs
//! on a file. Without the exemption the family must show (so each check can
//! fail); with it the file must come out as from an honest disk. A file the
//! exemption does not name sees the same faults after the same draws.

use std::{future::Future, net::IpAddr, pin::pin, sync::Arc, task::Poll};

use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::{
    CrashOutcome, SECTOR_SIZE, SimWorld, StorageConfiguration, StorageFaultRecord, rng_call_count,
    storage::SimStorageFile,
};

const EXEMPT: &str = "mm-store";
const PLAIN: &str = "node-store";
const BLOCK: usize = 4096;

fn ip() -> IpAddr {
    "10.0.1.1".parse().expect("valid test IP")
}

/// A fault-free disk whose crashes keep only old or new bytes and whose
/// never-written sectors read zeros.
fn honest() -> StorageConfiguration {
    StorageConfiguration {
        garbage_fill_probability: 0.0,
        ..StorageConfiguration::fast_local()
    }
}

fn world(seed: u64, config: StorageConfiguration, exemption: bool) -> SimWorld {
    let mut sim = SimWorld::new_with_seed(seed);
    sim.set_storage_config(config);
    if exemption {
        sim.set_storage_exemption(Some(Arc::new(|path: &str| path.starts_with("mm-"))));
    }
    sim
}

/// Drive `future` to its end, or `None` when it parks for good.
fn try_settle<F: Future>(sim: &mut SimWorld, future: F) -> Option<F::Output> {
    match sim.settle(pin!(future)) {
        Poll::Ready(output) => Some(output),
        Poll::Pending => None,
    }
}

fn settle<F: Future>(sim: &mut SimWorld, future: F) -> F::Output {
    try_settle(sim, future).expect("future parked with an empty world")
}

fn open(sim: &mut SimWorld, path: &str) -> SimStorageFile {
    let provider = sim.storage_provider(ip());
    settle(
        sim,
        provider.open(path, OpenOptions::read_write().create(true)),
    )
    .expect("open")
}

/// What one run of [`workload`] saw of its file.
#[derive(Debug, PartialEq)]
struct Seen {
    /// Some byte of the never-written grown file was not zero.
    garbage: bool,
    /// Bytes the first write reported, or `None` on an error.
    written: Option<usize>,
    /// The first sync succeeded.
    synced: bool,
    /// The bytes read back after the sync, or `None` on an error.
    read: Option<Vec<u8>>,
    /// The file after a crash, read through a fresh handle.
    after_crash: Option<Vec<u8>>,
    /// The crash damaged a sector or lost a synced one.
    crash_damage: bool,
    /// Fault records the engine kept for the file.
    records: Vec<StorageFaultRecord>,
    /// Random draws the whole run made.
    draws: u64,
}

impl Seen {
    /// Where the file did not come out as from an honest disk; empty when
    /// it did.
    fn faults(&self) -> Vec<&'static str> {
        let written = vec![0xAB; BLOCK];
        let mut faults = Vec::new();
        if self.garbage {
            faults.push("never-written bytes did not read as zeros");
        }
        if self.written != Some(BLOCK) {
            faults.push("the write was not whole");
        }
        if !self.synced {
            faults.push("the sync failed");
        }
        if self.read.as_deref() != Some(written.as_slice()) {
            faults.push("the read did not return the synced bytes");
        }
        match self.after_crash.as_deref() {
            None => faults.push("the file was unreadable after the crash"),
            Some(after) => {
                if &after[..BLOCK] != written.as_slice() {
                    faults.push("synced bytes did not survive the crash");
                }
                // An unsynced growth that survives reads zeros.
                if after
                    .get(2 * BLOCK..)
                    .is_some_and(|grown| grown.iter().any(|b| *b != 0))
                {
                    faults.push("an unsynced growth did not read as zeros");
                }
                // Each unsynced sector comes back old or new.
                if !after[BLOCK..2 * BLOCK].chunks(SECTOR_SIZE).all(|sector| {
                    sector.iter().all(|byte| *byte == 0) || sector.iter().all(|byte| *byte == 0xCD)
                }) {
                    faults.push("an unsynced sector came back neither old nor new");
                }
            }
        }
        if self.crash_damage {
            faults.push("the crash damaged a sector");
        }
        if !self.records.is_empty() {
            faults.push("the engine recorded a fault");
        }
        faults
    }
}

/// Grow a fresh file, read it, write and sync one block, read it back,
/// write a second block unsynced, crash, and read the file again.
fn workload(sim: &mut SimWorld, path: &str) -> Seen {
    let draws = rng_call_count();
    let file = open(sim, path);
    settle(sim, file.set_len(2 * BLOCK as u64)).expect("set_len");
    let mut grown = vec![0; 2 * BLOCK];
    let garbage =
        settle(sim, file.read_at(0, &mut grown)).is_ok_and(|_| grown.iter().any(|b| *b != 0));
    let written = settle(sim, file.write_at(0, &[0xAB; BLOCK])).ok();
    let synced = settle(sim, file.sync_all()).is_ok();
    let mut buf = vec![0; BLOCK];
    let read = settle(sim, file.read_at(0, &mut buf)).ok().map(|len| {
        buf.truncate(len);
        buf
    });
    let _ = settle(sim, file.write_at(BLOCK as u64, &[0xCD; BLOCK]));
    let _ = settle(sim, file.set_len(3 * BLOCK as u64));
    drop(file);
    sim.simulate_crash_for_process(ip(), true);
    let crash_damage = sim
        .take_storage_crash_reports()
        .iter()
        .filter(|report| report.path == path)
        .any(|report| {
            !report.lost_synced.is_empty()
                || report.resolutions.iter().any(|resolution| {
                    matches!(
                        resolution.outcome,
                        CrashOutcome::Lost | CrashOutcome::LatentFault | CrashOutcome::Shorn
                    )
                })
        });
    let file = open(sim, path);
    let mut whole = vec![0; 3 * BLOCK];
    let after_crash = settle(sim, file.read_at(0, &mut whole))
        .ok()
        .filter(|len| (2 * BLOCK..=3 * BLOCK).contains(len))
        .map(|len| {
            whole.truncate(len);
            whole
        });
    drop(file);
    let records = sim
        .take_storage_fault_records()
        .into_iter()
        .filter(|record| record.path == path)
        .collect();
    Seen {
        garbage,
        written,
        synced,
        read,
        after_crash,
        crash_damage,
        records,
        draws: rng_call_count() - draws,
    }
}

/// An honest disk with `change` applied.
fn honest_but(change: impl FnOnce(&mut StorageConfiguration)) -> StorageConfiguration {
    let mut config = honest();
    change(&mut config);
    config
}

/// An honest disk whose crashes resolve every unsynced sector one way.
fn crashing(change: impl FnOnce(&mut StorageConfiguration)) -> StorageConfiguration {
    honest_but(|config| {
        config.clean_crash_probability = 0.0;
        config.correlated_rollback_probability = 0.0;
        change(config);
    })
}

/// Every family the workload can show, each alone at probability 1.
fn families() -> Vec<(&'static str, StorageConfiguration)> {
    vec![
        (
            "read corruption",
            honest_but(|c| c.read_corruption_probability = 1.0),
        ),
        (
            "write corruption",
            honest_but(|c| c.write_corruption_probability = 1.0),
        ),
        ("read eio", honest_but(|c| c.read_eio_probability = 1.0)),
        ("write eio", honest_but(|c| c.write_eio_probability = 1.0)),
        (
            "misdirected write",
            honest_but(|c| c.misdirect_write_probability = 1.0),
        ),
        (
            "misdirected read",
            honest_but(|c| c.misdirect_read_probability = 1.0),
        ),
        (
            "phantom write",
            honest_but(|c| c.phantom_write_probability = 1.0),
        ),
        (
            "sync failure",
            honest_but(|c| c.sync_failure_probability = 1.0),
        ),
        (
            "sync lie",
            honest_but(|c| c.barrier_violation_probability = 1.0),
        ),
        (
            "writeback error",
            honest_but(|c| {
                c.writeback_error_probability = 1.0;
                c.writeback_error_revert_probability = 1.0;
            }),
        ),
        (
            "short transfer",
            honest_but(|c| c.short_transfer_probability = 1.0),
        ),
        (
            "garbage fill",
            honest_but(|c| c.garbage_fill_probability = 1.0),
        ),
        ("crash lost", crashing(|c| c.crash_lost_probability = 1.0)),
        (
            "crash latent",
            crashing(|c| c.crash_latent_fault_probability = 1.0),
        ),
        ("crash shorn", crashing(|c| c.shorn_write_probability = 1.0)),
    ]
}

#[test]
fn the_workload_is_clean_on_an_honest_disk() {
    for seed in 0..8 {
        let seen = workload(&mut world(seed, honest(), false), EXEMPT);
        assert_eq!(seen.faults(), Vec::<&str>::new(), "seed {seed}");
    }
}

#[test]
fn every_family_shows_on_a_plain_file() {
    for (name, config) in families() {
        let shown = (0..8).any(|seed| {
            !workload(&mut world(seed, config.clone(), false), EXEMPT)
                .faults()
                .is_empty()
        });
        assert!(
            shown,
            "{name}: the family never showed, so the check proves nothing"
        );
    }
}

#[test]
fn an_exempt_file_takes_no_fault_of_any_family() {
    for (name, config) in families() {
        for seed in 0..8 {
            let exempt = workload(&mut world(seed, config.clone(), true), EXEMPT);
            assert_eq!(exempt.faults(), Vec::<&str>::new(), "{name}, seed {seed}");
        }
    }
}

#[test]
fn an_exemption_that_names_no_touched_file_changes_nothing() {
    for (name, config) in families() {
        for seed in 0..8 {
            let without = workload(&mut world(seed, config.clone(), false), PLAIN);
            let with = workload(&mut world(seed, config.clone(), true), PLAIN);
            assert_eq!(with, without, "{name}, seed {seed}");
        }
    }
}

#[test]
fn an_exempt_file_is_served_on_a_failed_disk() {
    let config = StorageConfiguration {
        disk_failure_probability: 1.0,
        ..honest()
    };
    // Without the exemption the first operation fails the disk and parks.
    let mut sim = world(1, config.clone(), false);
    let file = open(&mut sim, EXEMPT);
    assert!(try_settle(&mut sim, file.write_at(0, b"x")).is_none());
    assert!(sim.is_disk_failed(ip()));

    // With it the coin is refused and the workload runs to its end.
    let mut sim = world(1, config.clone(), true);
    assert_eq!(workload(&mut sim, EXEMPT).faults(), Vec::<&str>::new());
    assert!(!sim.is_disk_failed(ip()));

    // A disk another file failed still serves the exempt file.
    let mut sim = world(1, config, true);
    let plain = open(&mut sim, PLAIN);
    let exempt = open(&mut sim, EXEMPT);
    assert!(try_settle(&mut sim, plain.write_at(0, b"x")).is_none());
    assert!(sim.is_disk_failed(ip()));
    assert_eq!(
        settle(&mut sim, exempt.write_at(0, b"y")).expect("served"),
        1
    );
    settle(&mut sim, exempt.sync_all()).expect("served");
}

#[test]
fn a_dropped_mutation_on_an_exempt_file_still_lands() {
    let config = StorageConfiguration {
        dropped_mutation_discard_probability: 1.0,
        ..honest()
    };
    let landed = |exemption: bool| {
        let mut sim = world(3, config.clone(), exemption);
        let file = open(&mut sim, EXEMPT);
        {
            let mut write = pin!(file.write_at(0, b"new"));
            let waker = futures::task::noop_waker();
            let mut context = std::task::Context::from_waker(&waker);
            assert!(write.as_mut().poll(&mut context).is_pending());
        }
        while sim.has_pending_events() {
            sim.step();
        }
        let mut buf = vec![0; 3];
        let read = settle(&mut sim, file.read_at(0, &mut buf)).expect("read");
        read == 3 && buf == b"new"
    };
    let discarded_landed = landed(false);
    let exempt_landed = landed(true);
    assert!(!discarded_landed, "the family discards a dropped write");
    assert!(exempt_landed, "an exempt dropped write lands");
}

#[test]
fn an_exempt_entry_and_its_directory_survive_a_crash_and_a_directory_sync() {
    let entry_loss = StorageConfiguration {
        unsynced_dir_entry_loss_probability: 1.0,
        ..honest()
    };
    let survivors = |exemption: bool| {
        let mut sim = world(5, entry_loss.clone(), false);
        if exemption {
            sim.set_storage_exemption(Some(Arc::new(|path: &str| path.contains("/mm-"))));
        }
        let provider = sim.storage_provider(ip());
        settle(&mut sim, provider.create_dir_all("data/mm-1")).expect("mkdir");
        drop(open(&mut sim, "data/mm-1/store"));
        drop(open(&mut sim, "data/node"));
        sim.simulate_crash_for_process(ip(), true);
        let provider = sim.storage_provider(ip());
        (
            settle(&mut sim, provider.exists("data/mm-1/store")).expect("exists"),
            settle(&mut sim, provider.exists("data/node")).expect("exists"),
        )
    };
    // Without the exemption every unsynced entry is lost.
    assert_eq!(survivors(false), (false, false));
    // With it the exempt entry stays, and so do the directories above it;
    // the plain entry beside them is still lost.
    assert_eq!(survivors(true), (true, false));

    // A directory that holds an exempt entry syncs; one that does not fails.
    let sync_failure = StorageConfiguration {
        sync_failure_probability: 1.0,
        ..honest()
    };
    let mut sim = world(6, sync_failure, false);
    sim.set_storage_exemption(Some(Arc::new(|path: &str| path.contains("/mm-"))));
    let provider = sim.storage_provider(ip());
    settle(&mut sim, provider.create_dir_all("data/mm-1")).expect("mkdir");
    settle(&mut sim, provider.create_dir_all("other")).expect("mkdir");
    drop(open(&mut sim, "data/mm-1/store"));
    assert!(settle(&mut sim, provider.sync_dir("data")).is_ok());
    assert!(settle(&mut sim, provider.sync_dir("other")).is_err());
}

#[test]
fn gated_scripted_damage_refuses_an_exempt_file() {
    let mut sim = world(7, honest(), true);
    for path in [EXEMPT, PLAIN] {
        let file = open(&mut sim, path);
        settle(&mut sim, file.write_at(0, &[1; BLOCK])).expect("write");
        settle(&mut sim, file.sync_all()).expect("sync");
    }
    assert!(
        !sim.corrupt_process_file_bytes_gated(ip(), EXEMPT, 0..8)
            .expect("exempt file")
    );
    assert!(
        sim.corrupt_process_file_bytes_gated(ip(), PLAIN, 0..8)
            .expect("plain file")
    );
    assert_eq!(
        sim.process_file_durable_bytes(ip(), EXEMPT).expect("bytes"),
        vec![1; BLOCK]
    );
    assert!(sim.is_process_file_exempt(ip(), EXEMPT));
    assert!(!sim.is_process_file_exempt(ip(), PLAIN));
}

/// One crash resolves an exempt file and a plain file: the plain file's
/// outcome and the draws are the same with or without the exemption, for
/// every family a crash rolls (a refused shorn write still draws its cut).
#[test]
fn a_crash_resolves_a_plain_file_alike_beside_an_exempt_one() {
    let crash_families = [
        ("crash lost", crashing(|c| c.crash_lost_probability = 0.5)),
        (
            "crash latent",
            crashing(|c| c.crash_latent_fault_probability = 0.5),
        ),
        ("crash shorn", crashing(|c| c.shorn_write_probability = 0.5)),
        (
            "crash mixed",
            crashing(|c| {
                c.crash_lost_probability = 0.2;
                c.crash_latent_fault_probability = 0.2;
                c.shorn_write_probability = 0.3;
            }),
        ),
    ];
    for (name, config) in crash_families {
        for seed in 0..16 {
            let run = |exemption: bool| {
                let mut sim = world(seed, config.clone(), exemption);
                // The exempt file first, so the plain one resolves after it.
                let exempt = open(&mut sim, EXEMPT);
                let plain = open(&mut sim, PLAIN);
                for file in [&exempt, &plain] {
                    settle(&mut sim, file.write_at(0, &[0x11; 2 * BLOCK])).expect("write");
                }
                drop((exempt, plain));
                let draws = rng_call_count();
                sim.simulate_crash_for_process(ip(), true);
                let draws = rng_call_count() - draws;
                let plain_report = sim
                    .take_storage_crash_reports()
                    .into_iter()
                    .find(|report| report.path == PLAIN)
                    .expect("the plain file crashed");
                (plain_report, draws)
            };
            assert_eq!(run(true), run(false), "{name}, seed {seed}");
        }
    }
}

#[test]
fn a_root_directory_that_holds_an_exempt_file_syncs() {
    let sync_failure = honest_but(|c| c.sync_failure_probability = 1.0);
    for (root, exempt, plain_dir) in [(".", "mm-store", "other"), ("/", "/mm-store", "/other")] {
        let mut sim = world(8, sync_failure.clone(), true);
        sim.set_storage_exemption(Some(Arc::new(|path: &str| path.ends_with("mm-store"))));
        let provider = sim.storage_provider(ip());
        settle(&mut sim, provider.create_dir_all(plain_dir)).expect("mkdir");
        drop(open(&mut sim, exempt));
        assert!(
            settle(&mut sim, provider.sync_dir(root)).is_ok(),
            "root {root}"
        );
        assert!(
            settle(&mut sim, provider.sync_dir(plain_dir)).is_err(),
            "{plain_dir}"
        );
    }
}

#[test]
fn namespace_operations_on_exempt_paths_are_served_on_a_failed_disk() {
    let mut sim = world(9, honest(), true);
    let provider = sim.storage_provider(ip());
    sim.fail_disk_for_process(ip());
    // An exempt file opens, renames and syncs on the failed disk.
    let file = open(&mut sim, "mm-new");
    assert_eq!(settle(&mut sim, file.write_at(0, b"v")).expect("write"), 1);
    settle(&mut sim, file.sync_all()).expect("sync");
    drop(file);
    settle(&mut sim, provider.rename("mm-new", "mm-final")).expect("rename");
    settle(&mut sim, provider.sync_dir(".")).expect("sync dir");
    // A plain file's open still hangs.
    let open_plain = provider.open(PLAIN, OpenOptions::read_write().create(true));
    assert!(try_settle(&mut sim, open_plain).is_none());
}

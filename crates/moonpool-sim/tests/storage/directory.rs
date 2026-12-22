//! Directory-entry durability: `sync_dir` versus `sync_all`.
//!
//! A file sync makes the *bytes* survive a crash. It says nothing about the
//! *name* that reaches them. These tests pin that distinction — and the fault
//! that punishes an engine which forgets the second half.

use crate::{local_runtime, run_on, step_until_done, test_ip};
use moonpool_core::FileCursor;
use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::{
    CrashOutcome, EioTarget, FaultFocus, SECTOR_SIZE, SimFaultEvent, SimWorld,
    StorageConfiguration, StorageFaultKind,
};
use std::future::Future;
use std::net::IpAddr;

/// A world whose crashes always lose an unsynced directory entry, so the
/// distinction is deterministic rather than statistical.
fn losing_sim() -> SimWorld {
    let mut config = StorageConfiguration::fast_local();
    config.unsynced_dir_entry_loss_probability = 1.0;
    let mut sim = SimWorld::new();
    sim.set_storage_config(config);
    sim
}

/// Drive a low-level provider future and its scheduled storage events on
/// Moonpool's executor, without a Tokio runtime inside the simulation.
fn drive_on<F: Future>(sim: &mut SimWorld, future: F) -> F::Output {
    sim.block_on(7, future)
}

/// A crash profile that makes the fault-coordinate path observable: the first
/// dirty sector is lost only when its surviving name has weight in the focus.
fn focused_rename_sim(seed: u64, dir_loss_probability: f64) -> SimWorld {
    let mut config = StorageConfiguration::fast_local();
    config.unsynced_dir_entry_loss_probability = dir_loss_probability;
    config.clean_crash_probability = 0.0;
    config.correlated_rollback_probability = 0.0;
    config.crash_lost_probability = 1.0;
    config.length_survives_crash_probability = 1.0;
    let mut sim = SimWorld::new_with_seed(seed);
    sim.set_storage_config(config);
    sim.set_fault_focus(
        test_ip(),
        FaultFocus::new()
            .background(0.0)
            .spot("a-original", 0..SECTOR_SIZE as u64, 1.0),
    );
    sim
}

fn make_unsynced_rename(sim: &mut SimWorld) {
    let provider = sim.storage_provider(test_ip());
    drive_on(sim, async move {
        let file = provider
            .open("a-original", OpenOptions::create_write())
            .await
            .expect("create old name");
        file.write_at(0, b"dirty").await.expect("write old file");
        provider.sync_dir(".").await.expect("durable old name");
        provider
            .rename("a-original", "z-renamed")
            .await
            .expect("unsynced rename");
    });
}

/// Write and `sync_all` a brand-new file, then crash without syncing the
/// directory: the bytes were durable, the name was not.
#[test]
fn file_sync_does_not_make_the_directory_entry_durable() {
    local_runtime().block_on(async {
        let mut sim = losing_sim();

        run_on(&mut sim, |provider| async move {
            provider.create_dir_all("db").await.expect("create db");
            provider.sync_dir(".").await.expect("durable db");
            let mut file = FileCursor::new(
                provider
                    .open("db/wal", OpenOptions::create_write())
                    .await
                    .expect("open failed"),
            );
            file.write_all(b"committed").await.expect("write failed");
            file.sync_all().await.expect("sync failed");
            // Deliberately no sync_dir.
        })
        .await;

        sim.simulate_crash_for_process(test_ip(), true);

        let exists = run_on(&mut sim, |provider| async move {
            provider.exists("db/wal").await.expect("exists failed")
        })
        .await;

        assert!(
            !exists,
            "an unsynced directory entry must not survive a crash"
        );
    });
}

/// A listing is the visible namespace: it shows an unsynced name at once,
/// and a crash takes that name out of the listing along with the entry.
#[test]
fn listing_shows_the_visible_namespace_and_follows_a_crash() {
    local_runtime().block_on(async {
        let mut sim = losing_sim();

        let before = run_on(&mut sim, |provider| async move {
            provider.create_dir_all("db").await.expect("create db");
            provider.sync_dir(".").await.expect("durable db");
            for name in ["db/seg-2", "db/seg-1"] {
                let file = provider
                    .open(name, OpenOptions::create_write())
                    .await
                    .expect("create segment");
                file.sync_all().await.expect("sync segment");
            }
            provider.sync_dir("db").await.expect("durable segments");
            provider.create_dir_all("db/sub").await.expect("create sub");
            let file = provider
                .open("db/seg-3", OpenOptions::create_write())
                .await
                .expect("create unsynced segment");
            file.sync_all().await.expect("sync bytes, not the name");
            provider.list_dir("db").await.expect("list db")
        })
        .await;
        assert_eq!(before, ["seg-1", "seg-2", "seg-3", "sub"]);

        sim.simulate_crash_for_process(test_ip(), true);

        let after = run_on(&mut sim, |provider| async move {
            provider.list_dir("db").await.expect("list db")
        })
        .await;
        assert_eq!(
            after,
            ["seg-1", "seg-2"],
            "names never made durable by sync_dir leave the listing"
        );
    });
}

/// The same run with a directory sync: the name survives too.
#[test]
fn a_synced_directory_entry_survives() {
    local_runtime().block_on(async {
        let mut sim = losing_sim();

        run_on(&mut sim, |provider| async move {
            provider.create_dir_all("db").await.expect("create db");
            provider.sync_dir(".").await.expect("durable db");
            let mut file = FileCursor::new(
                provider
                    .open("db/wal", OpenOptions::create_write())
                    .await
                    .expect("open failed"),
            );
            file.write_all(b"committed").await.expect("write failed");
            file.sync_all().await.expect("sync failed");
            provider.sync_dir("db").await.expect("sync_dir failed");
        })
        .await;

        sim.simulate_crash_for_process(test_ip(), true);

        let exists = run_on(&mut sim, |provider| async move {
            provider.exists("db/wal").await.expect("exists failed")
        })
        .await;

        assert!(exists, "a synced directory entry must survive a crash");
    });
}

/// Syncing entries inside a new directory does not sync the new directory's
/// own name in its parent. A crash can lose the directory and its files.
#[test]
fn syncing_new_directory_without_parent_does_not_save_its_file() {
    let mut sim = losing_sim();
    let provider = sim.storage_provider(test_ip());
    drive_on(&mut sim, async move {
        provider.create_dir_all("db").await.expect("create db");
        let file = provider
            .open("db/wal", OpenOptions::create_write())
            .await
            .expect("create wal");
        file.write_at(0, b"committed").await.expect("write wal");
        file.sync_all().await.expect("sync bytes");
        provider.sync_dir("db").await.expect("sync wal name");
        // No sync_dir("."): the new db name is still unsynced.
    });
    sim.simulate_crash_for_process(test_ip(), true);

    let provider = sim.storage_provider(test_ip());
    drive_on(&mut sim, async move {
        assert!(!provider.exists("db").await.expect("db exists"));
        assert!(!provider.exists("db/wal").await.expect("wal exists"));
    });
    assert_eq!(sim.take_storage_crash_reports().len(), 1);
}

/// Even a durable child entry cannot outlive an unsynced parent name.
#[test]
fn durable_nested_child_is_pruned_when_parent_directory_is_lost() {
    let mut sim = losing_sim();
    let provider = sim.storage_provider(test_ip());
    drive_on(&mut sim, async move {
        provider
            .create_dir_all("db/nested")
            .await
            .expect("create dirs");
        provider.sync_dir("db").await.expect("sync nested name");
        let file = provider
            .open("db/nested/wal", OpenOptions::create_write())
            .await
            .expect("create wal");
        file.sync_all().await.expect("sync bytes");
        provider.sync_dir("db/nested").await.expect("sync wal name");
    });
    sim.simulate_crash_for_process(test_ip(), true);

    let provider = sim.storage_provider(test_ip());
    drive_on(&mut sim, async move {
        for path in ["db", "db/nested", "db/nested/wal"] {
            assert!(
                !provider.exists(path).await.expect("exists"),
                "{path} survived"
            );
        }
    });
}

#[test]
fn syncing_each_parent_makes_nested_directory_and_file_survive() {
    let mut sim = losing_sim();
    let provider = sim.storage_provider(test_ip());
    drive_on(&mut sim, async move {
        provider
            .create_dir_all("db/nested")
            .await
            .expect("create dirs");
        provider.sync_dir(".").await.expect("sync db name");
        provider.sync_dir("db").await.expect("sync nested name");
        let file = provider
            .open("db/nested/wal", OpenOptions::create_write())
            .await
            .expect("create wal");
        file.sync_all().await.expect("sync bytes");
        provider.sync_dir("db/nested").await.expect("sync wal name");
    });
    sim.simulate_crash_for_process(test_ip(), true);

    let provider = sim.storage_provider(test_ip());
    drive_on(&mut sim, async move {
        for path in ["db", "db/nested", "db/nested/wal"] {
            assert!(
                provider.exists(path).await.expect("exists"),
                "{path} was lost"
            );
        }
    });
}

#[test]
fn targeted_faults_resolve_directory_aliases() {
    let mut sim = SimWorld::new();
    sim.set_storage_config(StorageConfiguration::fast_local());
    let provider = sim.storage_provider(test_ip());
    drive_on(&mut sim, async move {
        provider.create_dir_all("db").await.expect("create db");
        let file = provider
            .open("db/wal", OpenOptions::create_write())
            .await
            .expect("create wal");
        file.write_at(0, b"seed").await.expect("seed wal");
    });
    sim.fail_file_with_eio("./db/../db/wal", 0..1, EioTarget::Write)
        .expect("alias targets wal");
    let provider = sim.storage_provider(test_ip());
    drive_on(&mut sim, async move {
        let file = provider
            .open("./db/wal", OpenOptions::read_write())
            .await
            .expect("open alias");
        assert!(file.write_at(0, b"changed").await.is_err());
    });
}

#[test]
fn relative_and_absolute_roots_have_distinct_namespaces() {
    let mut sim = SimWorld::new();
    sim.set_storage_config(StorageConfiguration::fast_local());
    let provider = sim.storage_provider(test_ip());
    drive_on(&mut sim, async move {
        provider.create_dir_all("db").await.expect("relative db");
        provider.create_dir_all("/db").await.expect("absolute db");
        let relative = provider
            .open("db/wal", OpenOptions::create_new_write())
            .await
            .expect("relative wal");
        let absolute = provider
            .open("/db/wal", OpenOptions::create_new_write())
            .await
            .expect("absolute wal");
        relative
            .write_at(0, b"relative")
            .await
            .expect("relative bytes");
        absolute
            .write_at(0, b"absolute")
            .await
            .expect("absolute bytes");
        assert_eq!(relative.size().await.expect("relative size"), 8);
        assert_eq!(absolute.size().await.expect("absolute size"), 8);
    });
}

#[test]
fn directory_rename_is_rejected_without_moving_its_children() {
    let mut sim = SimWorld::new();
    sim.set_storage_config(StorageConfiguration::fast_local());
    let provider = sim.storage_provider(test_ip());
    drive_on(&mut sim, async move {
        provider.create_dir_all("db").await.expect("create db");
        let file = provider
            .open("db/wal", OpenOptions::create_write())
            .await
            .expect("create wal");
        drop(file);
        assert!(provider.rename("db", "renamed").await.is_err());
        assert!(provider.exists("db/wal").await.expect("wal exists"));
        assert!(!provider.exists("renamed").await.expect("renamed exists"));
    });
}

/// Replacing a durable file name with an unsynced directory must choose one
/// complete entry type per crash, never an invisible file behind a directory.
#[test]
fn file_to_directory_replacement_crash_keeps_one_entry_type() {
    let mut seen_file = false;
    let mut seen_directory = false;
    for seed in 0..64 {
        let mut config = StorageConfiguration::fast_local();
        config.unsynced_dir_entry_loss_probability = 0.5;
        let mut sim = SimWorld::new_with_seed(seed);
        sim.set_storage_config(config);
        let provider = sim.storage_provider(test_ip());
        drive_on(&mut sim, async move {
            let file = provider
                .open("x", OpenOptions::create_write())
                .await
                .expect("create x file");
            file.write_at(0, b"file").await.expect("write x file");
            file.sync_all().await.expect("sync x bytes");
            provider.sync_dir(".").await.expect("sync x name");
            drop(file);
            provider.delete("x").await.expect("unlink x file");
            provider
                .create_dir_all("x")
                .await
                .expect("replace with x dir");
        });
        sim.simulate_crash_for_process(test_ip(), true);

        let provider = sim.storage_provider(test_ip());
        let (file, directory) = drive_on(&mut sim, async move {
            (
                provider.open("x", OpenOptions::read_only()).await.is_ok(),
                provider.sync_dir("x").await.is_ok(),
            )
        });
        assert_ne!(file, directory, "seed {seed} left conflicting entry types");
        seen_file |= file;
        seen_directory |= directory;
    }
    assert!(
        seen_file && seen_directory,
        "replacement sweep missed an outcome"
    );
}

#[test]
fn failed_directory_sync_reaches_the_simulation_fault_timeline() {
    let mut config = StorageConfiguration::fast_local();
    config.sync_failure_probability = 1.0;
    let mut sim = SimWorld::new();
    sim.set_storage_config(config);
    let provider = sim.storage_provider(test_ip());
    let results = drive_on(&mut sim, async move {
        (
            provider.sync_dir("missing").await,
            provider.sync_dir(".").await,
        )
    });
    assert_eq!(
        results.0.expect_err("missing dir must fail").kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(
        results
            .1
            .expect_err("injected sync must fail")
            .raw_os_error(),
        Some(5),
        "an injected failure is EIO"
    );

    let faults = sim.take_faults();
    assert_eq!(faults.len(), 1, "only the valid sync gets a fault event");
    assert!(matches!(
        &faults[0].event,
        SimFaultEvent::StorageSyncFault { ip, file_id }
            if ip == &test_ip().to_string() && *file_id == u64::MAX
    ));
    let records = sim.take_storage_fault_records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].path, ".");
    assert_eq!(records[0].kind, StorageFaultKind::SyncFailure);
}

/// A delete is a directory operation too: unsynced, the crash brings the name
/// back; synced, it stays gone.
#[test]
fn delete_durability_needs_the_directory_sync() {
    local_runtime().block_on(async {
        for (sync_after_delete, expected) in [(false, true), (true, false)] {
            let mut sim = losing_sim();

            run_on(&mut sim, |provider| async move {
                provider.create_dir_all("db").await.expect("create db");
                provider.sync_dir(".").await.expect("durable db");
                let file = provider
                    .open("db/stale", OpenOptions::create_write())
                    .await
                    .expect("open failed");
                file.sync_all().await.expect("sync failed");
                drop(file);
                provider.sync_dir("db").await.expect("sync_dir failed");

                provider.delete("db/stale").await.expect("delete failed");
                if sync_after_delete {
                    provider.sync_dir("db").await.expect("sync_dir failed");
                }
            })
            .await;

            sim.simulate_crash_for_process(test_ip(), true);

            let exists = run_on(&mut sim, |provider| async move {
                provider.exists("db/stale").await.expect("exists failed")
            })
            .await;

            assert_eq!(
                exists, expected,
                "delete with sync_dir={sync_after_delete} resolved wrongly across the crash"
            );
        }
    });
}

/// A filesystem commits its metadata at an interval too. A file created and
/// deleted with no directory sync may be back after a crash, with the bytes
/// its own sync covered, and a directory sync after the delete rules it out.
#[test]
fn a_deleted_file_may_come_back_though_no_sync_saw_its_name() {
    local_runtime().block_on(async {
        for synced in [false, true] {
            let mut back = 0;
            for seed in 0..32 {
                let mut config = StorageConfiguration::fast_local();
                config.unsynced_dir_entry_loss_probability = 1.0;
                let mut sim = SimWorld::new_with_seed(seed);
                sim.set_storage_config(config);
                run_on(&mut sim, move |provider| async move {
                    let file = provider
                        .open("half-made", OpenOptions::create_write())
                        .await
                        .expect("create");
                    file.write_at(0, b"header").await.expect("write");
                    file.sync_all().await.expect("sync the bytes");
                    file.write_at(6, b"tail").await.expect("write unsynced");
                    drop(file);
                    provider.delete("half-made").await.expect("delete");
                    if synced {
                        provider.sync_dir(".").await.expect("durable delete");
                    }
                })
                .await;
                sim.simulate_crash_for_process(test_ip(), true);
                back += run_on(&mut sim, |provider| async move {
                    if !provider.exists("half-made").await.expect("exists") {
                        return 0;
                    }
                    let file = provider
                        .open("half-made", OpenOptions::read_only())
                        .await
                        .expect("open");
                    let mut bytes = [0; 6];
                    file.read_at(0, &mut bytes).await.expect("read");
                    assert_eq!(&bytes, b"header");
                    1
                })
                .await;
            }
            if synced {
                assert_eq!(back, 0, "a synced delete was undone");
            } else {
                assert!((1..32).contains(&back), "back in {back} of 32 runs");
            }
        }
    });
}

/// Rename is the durability trick engines rely on for atomic replacement, and
/// it needs the directory sync just as much.
#[test]
fn rename_durability_needs_the_directory_sync() {
    local_runtime().block_on(async {
        let mut sim = losing_sim();

        run_on(&mut sim, |provider| async move {
            provider.create_dir_all("db").await.expect("create db");
            provider.sync_dir(".").await.expect("durable db");
            let mut file = FileCursor::new(
                provider
                    .open("db/manifest.tmp", OpenOptions::create_write())
                    .await
                    .expect("open failed"),
            );
            file.write_all(b"v2").await.expect("write failed");
            file.sync_all().await.expect("sync failed");
            drop(file);
            provider.sync_dir("db").await.expect("sync_dir failed");

            provider
                .rename("db/manifest.tmp", "db/manifest")
                .await
                .expect("rename failed");
            // No sync_dir after the rename.
        })
        .await;

        sim.simulate_crash_for_process(test_ip(), true);

        let (old, new) = run_on(&mut sim, |provider| async move {
            (
                provider.exists("db/manifest.tmp").await.expect("exists"),
                provider.exists("db/manifest").await.expect("exists"),
            )
        })
        .await;

        assert!(old, "the unsynced rename must roll back to the old name");
        assert!(!new, "the unsynced rename must not be durable");
    });
}

/// When a crash rolls a rename back, the original name must govern that
/// crash's fault focus and reports, and later I/O through the recovered file.
#[test]
fn rolled_back_rename_restores_the_original_fault_coordinate() {
    let mut sim = focused_rename_sim(17, 1.0);
    make_unsynced_rename(&mut sim);
    sim.simulate_crash_for_process(test_ip(), true);

    let reports = sim.take_storage_crash_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].path, "a-original");
    assert_eq!(reports[0].resolutions[0].outcome, CrashOutcome::Lost);

    let provider = sim.storage_provider(test_ip());
    drive_on(&mut sim, async move {
        assert!(
            provider
                .exists("a-original")
                .await
                .expect("old name exists")
        );
        assert!(!provider.exists("z-renamed").await.expect("new name absent"));
    });

    let mut config = StorageConfiguration::fast_local();
    config.write_eio_probability = 1.0;
    sim.set_storage_config(config);
    let provider = sim.storage_provider(test_ip());
    drive_on(&mut sim, async move {
        let file = provider
            .open("a-original", OpenOptions::read_write())
            .await
            .expect("reopen recovered file");
        let error = file.write_at(0, b"later").await.expect_err("injected EIO");
        assert_eq!(error.raw_os_error(), Some(5), "an injected failure is EIO");
    });
}

/// A rename is one journal transaction: a crash keeps it whole or loses it
/// whole. It never keeps both names, and never loses both.
#[test]
fn a_crash_keeps_exactly_one_name_of_an_unsynced_rename() {
    let (mut kept, mut lost) = (false, false);
    for seed in 0..64_u64 {
        let mut sim = focused_rename_sim(seed, 0.5);
        make_unsynced_rename(&mut sim);
        sim.simulate_crash_for_process(test_ip(), true);
        let provider = sim.storage_provider(test_ip());
        let (old, new) = drive_on(&mut sim, async move {
            (
                provider.exists("a-original").await.expect("old name"),
                provider.exists("z-renamed").await.expect("new name"),
            )
        });
        assert!(old != new, "seed {seed}: old {old}, new {new}");
        kept |= new;
        lost |= old;
    }
    assert!(
        kept && lost,
        "both outcomes occur: kept {kept}, lost {lost}"
    );
}

/// A `sync_dir` of the source directory commits the whole rename, so the
/// new name in another directory survives a crash too.
#[test]
fn a_sync_of_the_source_directory_commits_a_cross_directory_rename() {
    for seed in 0..32_u64 {
        let mut sim = focused_rename_sim(seed, 1.0);
        let provider = sim.storage_provider(test_ip());
        drive_on(&mut sim, async move {
            provider.create_dir_all("src").await.expect("src");
            provider.create_dir_all("dst").await.expect("dst");
            provider.sync_dir(".").await.expect("durable dirs");
            let file = provider
                .open("src/data", OpenOptions::create_write())
                .await
                .expect("create");
            file.write_at(0, b"data").await.expect("write");
            file.sync_all().await.expect("sync");
            provider.sync_dir("src").await.expect("durable old name");
            provider
                .rename("src/data", "dst/data")
                .await
                .expect("rename");
            provider.sync_dir("src").await.expect("commit the rename");
        });
        sim.simulate_crash_for_process(test_ip(), true);
        let provider = sim.storage_provider(test_ip());
        let (old, new) = drive_on(&mut sim, async move {
            (
                provider.exists("src/data").await.expect("old name"),
                provider.exists("dst/data").await.expect("new name"),
            )
        });
        assert!(!old && new, "seed {seed}: old {old}, new {new}");
    }
}

/// Losing the only unsynced name must not skip the byte-crash oracle for the
/// image that existed when the power failure began.
#[test]
fn a_lost_new_name_still_gets_a_crash_report() {
    let mut config = StorageConfiguration::fast_local();
    config.unsynced_dir_entry_loss_probability = 1.0;
    config.clean_crash_probability = 0.0;
    config.length_survives_crash_probability = 1.0;
    let mut sim = SimWorld::new_with_seed(23);
    sim.set_storage_config(config);

    let provider = sim.storage_provider(test_ip());
    drive_on(&mut sim, async move {
        let file = provider
            .open("new-file", OpenOptions::create_write())
            .await
            .expect("create unsynced name");
        file.write_at(0, b"dirty")
            .await
            .expect("write unsynced bytes");
    });
    sim.simulate_crash_for_process(test_ip(), true);

    let reports = sim.take_storage_crash_reports();
    assert_eq!(
        reports.len(),
        1,
        "lost name must not bypass the crash oracle"
    );
    assert_eq!(reports[0].path, "new-file");
    let provider = sim.storage_provider(test_ip());
    drive_on(&mut sim, async move {
        assert!(!provider.exists("new-file").await.expect("name was lost"));
    });
}

/// A directory sync promotes the entries of *that* directory only.
#[test]
fn sync_dir_is_scoped_to_one_directory() {
    local_runtime().block_on(async {
        let mut sim = losing_sim();

        run_on(&mut sim, |provider| async move {
            for directory in ["a", "b"] {
                provider
                    .create_dir_all(directory)
                    .await
                    .expect("create dir");
            }
            provider.sync_dir(".").await.expect("durable dirs");
            for path in ["a/one", "b/two"] {
                let file = provider
                    .open(path, OpenOptions::create_write())
                    .await
                    .expect("open failed");
                file.sync_all().await.expect("sync failed");
            }
            provider.sync_dir("a").await.expect("sync_dir failed");
        })
        .await;

        sim.simulate_crash_for_process(test_ip(), true);

        let (a, b) = run_on(&mut sim, |provider| async move {
            (
                provider.exists("a/one").await.expect("exists"),
                provider.exists("b/two").await.expect("exists"),
            )
        })
        .await;

        assert!(a, "the synced directory keeps its entry");
        assert!(!b, "the unsynced directory does not");
    });
}

/// With the family off — the default — a crash keeps the namespace it had, so
/// tests that do not care about entry durability are not made to care.
#[test]
fn namespace_survives_when_the_family_is_off() {
    local_runtime().block_on(async {
        let mut sim = SimWorld::new();
        sim.set_storage_config(StorageConfiguration::fast_local());

        run_on(&mut sim, |provider| async move {
            provider.create_dir_all("db").await.expect("create db");
            let file = provider
                .open("db/wal", OpenOptions::create_write())
                .await
                .expect("open failed");
            file.sync_all().await.expect("sync failed");
        })
        .await;

        sim.simulate_crash_for_process(test_ip(), true);

        let exists = run_on(&mut sim, |provider| async move {
            provider.exists("db/wal").await.expect("exists failed")
        })
        .await;

        assert!(exists);
    });
}

/// One process's crash resolves one process's namespace. A neighbour's
/// unsynced directory entry is not made durable by someone else crashing, and
/// is still at risk when that neighbour crashes in turn.
#[test]
fn a_crash_resolves_only_the_crashing_processs_namespace() {
    local_runtime().block_on(async {
        let mut sim = losing_sim();
        let neighbour: IpAddr = "127.0.0.2".parse().expect("valid IP");

        // Both processes create a file; neither syncs its directory.
        for owner in [test_ip(), neighbour] {
            let provider = sim.storage_provider(owner);
            let path = format!("db/{owner}");
            let handle = tokio::spawn(async move {
                provider.create_dir_all("db").await.expect("create db");
                provider.sync_dir(".").await.expect("durable db");
                let file = provider
                    .open(&path, OpenOptions::create_write())
                    .await
                    .expect("open failed");
                file.sync_all().await.expect("sync failed");
            });
            step_until_done(&mut sim, handle).await;
        }

        // Crash only the first process.
        sim.simulate_crash_for_process(test_ip(), true);

        let exists = |sim: &mut SimWorld, owner: IpAddr, path: String| {
            let provider = sim.storage_provider(owner);
            async move { provider.exists(&path).await.expect("exists failed") }
        };

        let neighbour_path = format!("db/{neighbour}");
        let mine = run_on(&mut sim, {
            let path = format!("db/{}", test_ip());
            move |provider| async move { provider.exists(&path).await.expect("exists failed") }
        })
        .await;
        assert!(!mine, "the crashing process loses its unsynced entry");

        // The neighbour's entry is untouched by someone else's crash...
        let still_there = exists(&mut sim, neighbour, neighbour_path.clone()).await;
        assert!(still_there, "a neighbour's namespace is not resolved");

        // ...and is still unsynced, so its own crash still loses it.
        sim.simulate_crash_for_process(neighbour, true);
        let after = exists(&mut sim, neighbour, neighbour_path).await;
        assert!(
            !after,
            "the neighbour's entry was never made durable by the other crash"
        );
    });
}

/// Poll `future` once: its operation is in the disk's queue from here on.
async fn submit<F: Future + Unpin>(future: &mut F) {
    std::future::poll_fn(|context| {
        assert!(
            std::pin::Pin::new(&mut *future).poll(context).is_pending(),
            "the operation waits for the disk"
        );
        std::task::Poll::Ready(())
    })
    .await;
}

/// A world where a sync takes much longer than any other operation, so the
/// operations issued after it complete first, and where a crash loses
/// everything unsynced.
fn slow_sync_sim() -> SimWorld {
    let slow = std::time::Duration::from_millis(50);
    let mut sim = SimWorld::new_with_seed(3);
    sim.set_storage_config(StorageConfiguration {
        sync_latency: moonpool_sim::LatencyDistribution::Uniform {
            start: slow,
            end: slow,
        },
        unsynced_dir_entry_loss_probability: 1.0,
        clean_crash_probability: 0.0,
        crash_lost_probability: 1.0,
        length_survives_crash_probability: 0.0,
        ..StorageConfiguration::fast_local()
    });
    sim
}

/// A world where namespace operations overtake each other on some seeds, and
/// where a crash loses every unsynced name.
fn uneven_namespace_sim(seed: u64) -> SimWorld {
    let mut sim = SimWorld::new_with_seed(seed);
    sim.set_storage_config(StorageConfiguration {
        namespace_latency: moonpool_sim::LatencyDistribution::Uniform {
            start: std::time::Duration::from_micros(1),
            end: std::time::Duration::from_millis(5),
        },
        unsynced_dir_entry_loss_probability: 1.0,
        ..StorageConfiguration::fast_local()
    });
    sim
}

/// `fsync` promises the writes completed before the call. One that completes
/// while the sync runs is not covered: a crash can lose it.
#[test]
fn a_file_sync_does_not_cover_a_write_issued_after_it() {
    let mut sim = slow_sync_sim();
    let provider = sim.storage_provider(test_ip());
    drive_on(&mut sim, async move {
        let file = provider
            .open("log", OpenOptions::create_write())
            .await
            .expect("create");
        provider.sync_dir(".").await.expect("durable name");
        file.write_at(0, &[1; SECTOR_SIZE]).await.expect("write");
        let mut sync = Box::pin(file.sync_all());
        submit(&mut sync).await;
        file.write_at(SECTOR_SIZE as u64, &[2; SECTOR_SIZE])
            .await
            .expect("late write");
        sync.await.expect("sync");
    });
    sim.simulate_crash_for_process(test_ip(), true);
    let bytes = sim
        .process_file_durable_bytes(test_ip(), "log")
        .expect("the log survives");
    assert_eq!(bytes[..SECTOR_SIZE], [1; SECTOR_SIZE], "covered");
    assert!(!bytes.contains(&2), "the late write was never synced");
}

/// The same for names: a directory sync covers the entries of the moment it
/// was issued. A file replaced by a late rename is still there after a crash,
/// also when nothing else held it.
#[test]
fn a_directory_sync_does_not_cover_a_name_changed_after_it() {
    let mut found_late = false;
    // The namespace operations share one latency: draw it wide, and look for
    // the seeds where the late rename completed first.
    for seed in 0..64 {
        let mut sim = uneven_namespace_sim(seed);
        let provider = sim.storage_provider(test_ip());
        let late = drive_on(&mut sim, async move {
            for (name, byte) in [("current", 1), ("next", 2)] {
                let file = provider
                    .open(name, OpenOptions::create_write())
                    .await
                    .expect("create");
                file.write_at(0, &[byte; 8]).await.expect("write");
                file.sync_all().await.expect("sync");
            }
            let mut sync = Box::pin(provider.sync_dir("."));
            submit(&mut sync).await;
            provider.rename("next", "current").await.expect("rename");
            let late = futures::poll!(&mut sync).is_pending();
            if late {
                sync.await.expect("sync dir");
            }
            late
        });
        if !late {
            continue;
        }
        found_late = true;
        sim.simulate_crash_for_process(test_ip(), true);
        for (name, byte) in [("current", 1), ("next", 2)] {
            let bytes = sim
                .process_file_durable_bytes(test_ip(), name)
                .unwrap_or_else(|error| panic!("seed {seed}: {name}: {error}"));
            assert_eq!(bytes, [byte; 8], "seed {seed}: {name}");
        }
    }
    assert!(found_late, "no rename overtook the sync");
}

/// Two directory syncs that complete in the other order: the older one does
/// not put back the names of its own time over the newer durable ones.
#[test]
fn an_older_directory_sync_does_not_undo_a_newer_one() {
    let mut overtaken = false;
    for seed in 0..64 {
        let mut sim = uneven_namespace_sim(seed);
        let provider = sim.storage_provider(test_ip());
        overtaken |= drive_on(&mut sim, async move {
            provider
                .open("a", OpenOptions::create_write())
                .await
                .expect("create");
            let mut older = Box::pin(provider.sync_dir("."));
            submit(&mut older).await;
            provider.rename("a", "b").await.expect("rename");
            provider.sync_dir(".").await.expect("newer sync");
            let overtaken = futures::poll!(&mut older).is_pending();
            if overtaken {
                older.await.expect("older sync");
            }
            overtaken
        });
        sim.simulate_crash_for_process(test_ip(), true);
        let provider = sim.storage_provider(test_ip());
        let names = drive_on(&mut sim, provider.list_dir(".")).expect("list");
        assert_eq!(names, ["b"], "seed {seed}");
    }
    assert!(overtaken, "no sync overtook the older one");
}

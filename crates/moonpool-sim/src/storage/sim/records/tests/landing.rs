//! Who holds the bytes of a write that fails, lands late, or lands where an
//! earlier declaration still waits.

use super::*;

/// Make the next write of the sector `sector` of `path` fail, and `write`
/// it: the code gets an I/O error, and the disk keeps its old bytes.
async fn write_fails(
    world: &crate::sim::WeakSimWorld,
    file: &crate::storage::SimStorageFile,
    path: &str,
) {
    let world = || world.upgrade().expect("the world runs");
    let target = crate::storage::EioTarget::Write;
    (world().fail_process_file_with_eio(ip(), path, 0..1, target)).expect("the file is there");
    file.write_at(0, &[1; SECTOR_BYTES])
        .await
        .expect_err("the disk refuses the write");
    (world().clear_process_file_eio(ip(), path, target)).expect("the file is there");
}

/// Open `d/hint` and `d/data`, and write the record 0 in the first sector
/// of both.
async fn record_0(
    provider: &crate::SimStorageProvider,
) -> (
    crate::storage::SimStorageFile,
    crate::storage::SimStorageFile,
) {
    let hint = provider.open("d/hint", OpenOptions::create_write());
    let hint = hint.await.expect("open");
    let data = provider.open("d/data", OpenOptions::create_write());
    let data = data.await.expect("open");
    moonpool_buggify::record!("s", 0, [("d/hint", 0..SECTOR), ("d/data", 0..SECTOR)]);
    for file in [&hint, &data] {
        file.write_at(0, &[1; SECTOR_BYTES]).await.expect("write");
        file.sync_all().await.expect("sync");
    }
    (hint, data)
}

/// The code writes a record again in place, the write fails, and it makes
/// the write again with no new declaration. The bytes keep their key.
#[test]
fn a_write_made_again_after_an_error_keeps_the_key_of_its_bytes() {
    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    let world = sim.downgrade();
    owned(&mut sim, async move {
        let (hint, _data) = record_0(&provider).await;
        moonpool_buggify::record!("s", 0, [("d/hint", 0..SECTOR), ("d/data", 0..SECTOR)]);
        write_fails(&world, &hint, "d/hint").await;
        hint.write_at(0, &[1; SECTOR_BYTES]).await.expect("write");
        hint.sync_all().await.expect("sync");
    });
    assert_eq!(view(&sim), RecordView::default());
    corrupt(&sim, "d/hint", 0);
    assert_eq!(view(&sim).damaged, damaged(&[("s", 0)]));
    assert!(view(&sim).whole.is_empty(), "one bad location, one record");
    corrupt(&sim, "d/data", 0);
    assert!(view(&sim).whole.contains("s"), "both locations are bad");
}

/// Record 1 lands its data and not its hint, and record 2 then takes the
/// place of that hint. `sync` says whether the hint of record 2 is
/// durable.
fn a_hint_taken_before_it_landed(sync: bool) -> SimWorld {
    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    let world = sim.downgrade();
    owned(&mut sim, async move {
        let (hint, data) = record_0(&provider).await;
        moonpool_buggify::record!(
            "s",
            1,
            [("d/hint", 0..SECTOR), ("d/data", SECTOR..2 * SECTOR)]
        );
        let sector = [1; SECTOR_BYTES];
        data.write_at(SECTOR, &sector).await.expect("write");
        data.sync_all().await.expect("sync");
        write_fails(&world, &hint, "d/hint").await;
        moonpool_buggify::record!(
            "s",
            2,
            [("d/hint", 0..SECTOR), ("d/data", 2 * SECTOR..3 * SECTOR)]
        );
        data.write_at(2 * SECTOR, &sector).await.expect("write");
        data.sync_all().await.expect("sync");
        hint.write_at(0, &sector).await.expect("write");
        if sync {
            hint.sync_all().await.expect("sync");
        }
    });
    sim
}

/// The code used the place of a location for another record before it
/// wrote that location. So the location is gone by the code's own act, and
/// one fault on the rest of that record is not a second one.
#[test]
fn a_location_overtaken_before_it_landed_is_not_a_bad_one() {
    let sim = a_hint_taken_before_it_landed(true);
    assert_eq!(view(&sim), RecordView::default());
    corrupt(&sim, "d/data", 1);
    assert_eq!(view(&sim), RecordView::default(), "the rest of record 1");
    corrupt(&sim, "d/data", 2);
    assert_eq!(view(&sim).damaged, damaged(&[("s", 2)]));
    assert!(view(&sim).whole.is_empty());
}

/// Before the sync, a crash can take the bytes of the later record back.
/// The disk then holds a record that the code never finished.
#[test]
fn a_location_overtaken_by_bytes_that_a_crash_takes_back_is_bad() {
    let sim = a_hint_taken_before_it_landed(false);
    corrupt(&sim, "d/data", 1);
    assert!(view(&sim).whole.contains("s"));
}

/// The code keeps the entry of record 0 and writes no more of it. A write
/// that lands there is the one of record 1, which failed before.
#[test]
fn a_kept_location_leaves_its_bytes_to_another_record_that_waits_for_them() {
    use moonpool_buggify::record::Location;

    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    let world = sim.downgrade();
    owned(&mut sim, async move {
        let (_hint, data) = record_0(&provider).await;
        moonpool_buggify::record!("s", 1, [("d/data", 0..SECTOR)]);
        write_fails(&world, &data, "d/data").await;
        moonpool_buggify::record!(
            "s",
            0,
            [
                Location::new("d/hint", 0..SECTOR),
                Location::kept("d/data", 0..SECTOR)
            ]
        );
        data.write_at(0, &[1; SECTOR_BYTES]).await.expect("write");
        data.sync_all().await.expect("sync");
    });
    corrupt(&sim, "d/data", 0);
    assert_eq!(view(&sim).damaged, damaged(&[("s", 1)]));
}

/// The first sector of an entry landed and the write of the second one
/// failed. The code keeps the entry and then fills the hole: these bytes
/// belong to the declaration that keeps it, not to the one that failed.
#[test]
fn a_kept_location_takes_the_bytes_that_fill_its_hole() {
    use moonpool_buggify::record::Location;

    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let hint = provider.open("d/hint", OpenOptions::create_write());
        let hint = hint.await.expect("open");
        let data = provider.open("d/data", OpenOptions::create_write());
        let data = data.await.expect("open");
        let (at_hint, at_data) = (0..SECTOR, 0..2 * SECTOR);
        let sector = [1; SECTOR_BYTES];
        // The first declaration of a run is the one of another record.
        moonpool_buggify::record!("s", 7, [("d/data", 5 * SECTOR..6 * SECTOR)]);
        moonpool_buggify::record!(
            "s",
            0,
            [("d/hint", at_hint.clone()), ("d/data", at_data.clone())]
        );
        data.write_at(0, &sector).await.expect("write");
        moonpool_buggify::record!(
            "s",
            0,
            [
                Location::new("d/hint", at_hint),
                Location::kept("d/data", at_data)
            ]
        );
        data.write_at(SECTOR, &sector).await.expect("write");
        data.sync_all().await.expect("sync");
        hint.write_at(0, &sector).await.expect("write");
        hint.sync_all().await.expect("sync");
    });
    // The last whole copy is the one that keeps the entry, and it shows
    // no hole any more.
    let holes = Hypothesis {
        holes: crate::storage::sim::records::Holes::Damaged,
        ..Hypothesis::default()
    };
    let state = |sim: &SimWorld| sim.inner.read().storage.state.record_view(ip(), &holes);
    assert_eq!(state(&sim), RecordView::default());
    corrupt(&sim, "d/data", 1);
    assert_eq!(view(&sim).damaged, damaged(&[("s", 0)]));
}

/// A batch wrote over the padding of a record before the record landed
/// there, and the code then wrote the rest: the record is there.
#[test]
fn a_record_overtaken_on_its_padding_is_still_a_copy() {
    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let data = provider.open("d/data", OpenOptions::create_write());
        let data = data.await.expect("open");
        moonpool_buggify::record!("s", 0, [("d/data", 0..2 * SECTOR)]);
        moonpool_buggify::record!("s", 1, [("d/data", SECTOR..2 * SECTOR)]);
        for at in [SECTOR, 0] {
            let sector = [1; SECTOR_BYTES];
            data.write_at(at, &sector).await.expect("write");
        }
        data.sync_all().await.expect("sync");
    });
    assert_eq!(view(&sim), RecordView::default());
    corrupt(&sim, "d/data", 0);
    assert_eq!(view(&sim).damaged, damaged(&[("s", 0)]));
}

type File = crate::storage::SimStorageFile;

/// Open `path`, with `sectors` durable sectors of zeros and a durable name.
async fn filled(provider: &crate::SimStorageProvider, path: &str, sectors: usize) -> File {
    let file = provider.open(path, OpenOptions::create_write());
    let file = file.await.expect("open");
    let zeros = vec![0; sectors * SECTOR_BYTES];
    file.write_at(0, &zeros).await.expect("fill");
    file.sync_all().await.expect("sync");
    provider.sync_dir("d").await.expect("sync the directory");
    file
}

/// Write the sector `sector` of `file`.
async fn put_sector(file: &File, sector: u64) {
    let bytes = [7; SECTOR_BYTES];
    (file.write_at(sector * SECTOR, &bytes).await).expect("write");
}

/// Start `write` and leave it on its way.
async fn start(write: &mut (impl Future<Output = std::io::Result<usize>> + Unpin)) {
    std::future::poll_fn(|context| {
        assert!(std::pin::Pin::new(&mut *write).poll(context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
}

/// The record whose key `path` shows at `sector`.
fn id_at(sim: &SimWorld, path: &str, sector: u64) -> Option<u64> {
    let inner = sim.inner.read();
    let state = &inner.storage.state;
    let file = state.path_to_file.get(&(ip(), path.to_string()))?;
    let at = sector * SECTOR..(sector + 1) * SECTOR;
    let (_, key) = state.files[file].image.keys().overlapping(at).next()?;
    let (number, _) = super::super::split_key(key);
    Some(state.records.declarations.get(&number)?.id)
}

/// Whether `path` shows a key at `sector`.
fn has_key(sim: &SimWorld, path: &str, sector: u64) -> bool {
    id_at(sim, path, sector).is_some()
}

/// Run `job` and crash the machine, on the first seed where `wanted` holds
/// after the crash.
fn crashed<J: Future<Output = ()> + Send + 'static>(
    config: &crate::StorageConfiguration,
    job: impl Fn(crate::SimStorageProvider) -> J,
    wanted: impl Fn(&SimWorld) -> bool,
) -> SimWorld {
    (0..60)
        .map(|seed| {
            let mut sim = world(seed);
            sim.set_storage_config(config.clone());
            let provider = sim.storage_provider(ip());
            owned(&mut sim, job(provider));
            sim.simulate_crash_for_process(ip(), true);
            sim
        })
        .find(wanted)
        .expect("some seed has this crash")
}

/// Record 6 took the last sector of record 5 for good, and a crash then lost
/// another sector of record 5. The older copy of record 5 is the one that
/// counts.
#[test]
fn a_torn_record_that_was_overtaken_in_part_leaves_the_older_copy() {
    let job = |provider: crate::SimStorageProvider| async move {
        let data = filled(&provider, "d/data", 12).await;
        moonpool_buggify::record!("s", 5, [("d/data", 8 * SECTOR..11 * SECTOR)]);
        for sector in 8..11 {
            put_sector(&data, sector).await;
        }
        data.sync_all().await.expect("sync");
        moonpool_buggify::record!("s", 5, [("d/data", 0..3 * SECTOR)]);
        moonpool_buggify::record!("s", 6, [("d/data", 2 * SECTOR..3 * SECTOR)]);
        put_sector(&data, 2).await;
        put_sector(&data, 0).await;
        data.sync_all().await.expect("sync");
        put_sector(&data, 1).await;
    };
    let config = crate::StorageConfiguration::fast_local();
    let sim = crashed(&config, job, |sim| !has_key(sim, "d/data", 1));
    corrupt(&sim, "d/data", 8);
    assert_eq!(view(&sim).damaged, damaged(&[("s", 5)]));
}

/// The same with a hint of two sectors and an entry: the record is torn, so
/// it is no copy, and damage on its entry is damage on bytes with no key.
#[test]
fn a_torn_hint_that_was_overtaken_in_part_abandons_its_record() {
    let job = |provider: crate::SimStorageProvider| async move {
        let hint = filled(&provider, "d/hint", 2).await;
        let data = filled(&provider, "d/data", 1).await;
        moonpool_buggify::record!("s", 5, [("d/hint", 0..2 * SECTOR), ("d/data", 0..SECTOR)]);
        put_sector(&data, 0).await;
        data.sync_all().await.expect("sync");
        moonpool_buggify::record!("s", 6, [("d/hint", SECTOR..2 * SECTOR)]);
        put_sector(&hint, 1).await;
        hint.sync_all().await.expect("sync");
        put_sector(&hint, 0).await;
    };
    let config = crate::StorageConfiguration::fast_local();
    let sim = crashed(&config, job, |sim| !has_key(sim, "d/hint", 0));
    corrupt(&sim, "d/data", 0);
    assert!(view(&sim).whole.contains("s"));
}

/// Declare record 1 in `d/hint` and `d/data`, write its entry only, and give
/// the place of its hint to record 2, with no sync.
async fn take_the_hint_of_record_1(provider: &crate::SimStorageProvider) -> File {
    let hint = filled(provider, "d/hint", 1).await;
    let data = filled(provider, "d/data", 1).await;
    moonpool_buggify::record!("s", 1, [("d/hint", 0..SECTOR), ("d/data", 0..SECTOR)]);
    put_sector(&data, 0).await;
    data.sync_all().await.expect("sync");
    moonpool_buggify::record!("s", 2, [("d/hint", 0..SECTOR)]);
    put_sector(&hint, 0).await;
    hint
}

/// The sync of a deleted file says nothing about the new file of its name.
#[test]
fn the_sync_of_a_deleted_file_settles_nothing_in_the_new_one() {
    let mut sim = world(1);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let deleted = filled(&provider, "d/hint", 1).await;
        provider.delete("d/hint").await.expect("delete");
        let _hint = take_the_hint_of_record_1(&provider).await;
        deleted.sync_all().await.expect("sync");
    });
    corrupt(&sim, "d/data", 0);
    assert!(view(&sim).whole.contains("s"), "record 2 is volatile");
}

/// Nor does the sync of a file that a rename put there: the crash undoes the
/// rename, and takes back the bytes of record 2 in the file below.
#[test]
fn the_sync_of_a_renamed_file_settles_nothing_in_the_one_it_replaced() {
    let mut config = crate::StorageConfiguration::fast_local();
    config.unsynced_dir_entry_loss_probability = 0.5;
    let job = |provider: crate::SimStorageProvider| async move {
        let _hint = take_the_hint_of_record_1(&provider).await;
        let new = filled(&provider, "d/new", 1).await;
        let renamed = provider.rename("d/new", "d/hint");
        renamed.await.expect("rename");
        new.sync_all().await.expect("sync");
    };
    let is_undone = |sim: &SimWorld| {
        let there = |path: &str| {
            let files = &sim.inner.read().storage.state.path_to_file;
            files.contains_key(&(ip(), path.to_string()))
        };
        there("d/new") && there("d/hint") && !has_key(sim, "d/hint", 0)
    };
    let sim = crashed(&config, job, is_undone);
    corrupt(&sim, "d/data", 0);
    assert!(view(&sim).whole.contains("s"));
}

/// Record 2 takes the place of record 1 with a write that is on its way when
/// the file gets another name. Record 1 waits for nothing at the old name.
#[test]
fn a_rename_during_a_write_leaves_no_claim_at_the_old_name() {
    let mut sim = world(1);
    let provider = sim.storage_provider(ip());
    let world = sim.downgrade();
    owned(&mut sim, async move {
        let file = provider.open("d/tmp", OpenOptions::create_write());
        let file = file.await.expect("open");
        let data = filled(&provider, "d/data", 1).await;
        moonpool_buggify::record!("s", 1, [("d/tmp", 0..SECTOR), ("d/data", 0..SECTOR)]);
        put_sector(&data, 0).await;
        moonpool_buggify::record!("s", 2, [("d/tmp", 0..SECTOR)]);
        let mut config = crate::StorageConfiguration::fast_local();
        let slow = std::time::Duration::from_millis(50);
        config.write_latency = crate::LatencyDistribution::Uniform {
            start: slow,
            end: slow,
        };
        let mut world = world.upgrade().expect("the world runs");
        world.set_storage_config(config);
        let mut write = Box::pin(file.write_at(0, &[7; SECTOR_BYTES]));
        start(&mut write).await;
        provider.rename("d/tmp", "d/final").await.expect("rename");
        let on_its_way = !world.inner.read().storage.state.pending_ops.is_empty();
        assert!(on_its_way, "the rename ends first");
        write.await.expect("write");
        // A new file under the old name, with no declaration.
        let new = provider.open("d/tmp", OpenOptions::create_write());
        put_sector(&new.await.expect("open"), 0).await;
    });
    assert!(has_key(&sim, "d/final", 0) && !has_key(&sim, "d/tmp", 0));
}

/// The disk moves a part of a write, the write of the rest fails, and the
/// code writes the whole again: the first part still holds its record.
#[test]
fn a_write_that_fails_does_not_end_the_short_one_before_it() {
    let mut sim = world(1);
    let provider = sim.storage_provider(ip());
    let world = sim.downgrade();
    owned(&mut sim, async move {
        let data = filled(&provider, "d/data", 4).await;
        let whole = [7; 4 * SECTOR_BYTES];
        moonpool_buggify::record!("s", 1, [("d/data", 0..4 * SECTOR)]);
        let short = |probability| {
            let mut config = crate::StorageConfiguration::fast_local();
            config.short_transfer_probability = probability;
            let mut world = world.upgrade().expect("the world runs");
            world.set_storage_config(config);
        };
        short(1.0);
        let moved = data.write_at(0, &whole).await.expect("write");
        assert!(moved < whole.len(), "a short write");
        short(0.0);
        write_fails(&world, &data, "d/data").await;
        let moved = data.write_at(0, &whole).await.expect("write");
        assert_eq!(moved, whole.len());
        data.sync_all().await.expect("sync");
    });
    assert_eq!(view(&sim), RecordView::default());
    corrupt(&sim, "d/data", 0);
    assert_eq!(view(&sim).damaged, damaged(&[("s", 1)]));
}

/// The code declares a record again while a write of its hint is on its way.
/// The new declaration adopted these bytes, and they stay its bytes.
#[test]
fn a_late_write_of_the_same_record_belongs_to_the_declaration_that_adopted_it() {
    let mut sim = world(1);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let (hint, _data) = record_0(&provider).await;
        let again = || {
            moonpool_buggify::record!("s", 0, [("d/hint", 0..SECTOR), ("d/data", 0..SECTOR)]);
        };
        again();
        let mut late = Box::pin(hint.write_at(0, &[7; SECTOR_BYTES]));
        start(&mut late).await;
        again();
        late.await.expect("write");
        put_sector(&hint, 0).await;
        hint.sync_all().await.expect("sync");
    });
    assert_eq!(view(&sim), RecordView::default());
    corrupt(&sim, "d/data", 0);
    assert_eq!(view(&sim).damaged, damaged(&[("s", 0)]));
    corrupt(&sim, "d/hint", 0);
    assert!(view(&sim).whole.contains("s"), "both locations are bad");
}

/// Declare record 2 over the hint of record 1, which never landed there, and
/// write it on a disk that takes it back.
async fn hint_that_the_disk_reverts(
    provider: &crate::SimStorageProvider,
    world: &crate::WeakSimWorld,
) {
    let (hint, data) = record_0(provider).await;
    moonpool_buggify::record!(
        "s",
        1,
        [("d/hint", 0..SECTOR), ("d/data", SECTOR..2 * SECTOR)]
    );
    put_sector(&data, 1).await;
    data.sync_all().await.expect("sync");
    moonpool_buggify::record!("s", 2, [("d/hint", 0..SECTOR)]);
    let revert = |probability| {
        let mut config = crate::StorageConfiguration::fast_local();
        config.writeback_error_probability = probability;
        config.writeback_error_revert_probability = probability;
        let mut world = world.upgrade().expect("the world runs");
        world.set_storage_config(config);
    };
    revert(1.0);
    put_sector(&hint, 0).await;
    revert(0.0);
    // The sync reports the error of the writeback, or a good end.
    let _ = hint.sync_all().await;
}

/// A sync after a writeback that the disk took back makes nothing durable of
/// it: the hint of record 1 is bad, and damage on its entry is the second bad
/// location. A crash after the sync changes nothing there.
#[test]
fn a_sync_settles_no_bytes_that_the_disk_took_back() {
    for crash in [false, true] {
        let mut sim = world(11);
        let provider = sim.storage_provider(ip());
        let weak = sim.downgrade();
        owned(&mut sim, async move {
            hint_that_the_disk_reverts(&provider, &weak).await;
        });
        assert_eq!(id_at(&sim, "d/hint", 0), Some(0), "the disk took it back");
        if crash {
            sim.simulate_crash_for_process(ip(), true);
        }
        corrupt(&sim, "d/data", 1);
        assert!(view(&sim).whole.contains("s"), "crash: {crash}");
    }
}

/// A crash took the hint of record 2 back, and a sync of the next boot is for
/// other bytes. Record 1 keeps its entry, so the crash does not abandon it.
#[test]
fn a_sync_of_the_next_boot_settles_no_bytes_that_a_crash_took_back() {
    use moonpool_buggify::record::Location;

    let job = |provider: crate::SimStorageProvider| async move {
        let hint = filled(&provider, "d/hint", 2).await;
        let data = filled(&provider, "d/data", 1).await;
        moonpool_buggify::record!("s", 1, [("d/data", 0..SECTOR)]);
        put_sector(&data, 0).await;
        data.sync_all().await.expect("sync");
        moonpool_buggify::record!(
            "s",
            1,
            [
                Location::new("d/hint", 0..SECTOR),
                Location::kept("d/data", 0..SECTOR)
            ]
        );
        moonpool_buggify::record!("s", 2, [("d/hint", 0..SECTOR)]);
        put_sector(&hint, 0).await;
    };
    let config = crate::StorageConfiguration::fast_local();
    let mut sim = crashed(&config, job, |sim| !has_key(sim, "d/hint", 0));
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let hint = provider.open("d/hint", OpenOptions::read_write());
        let hint = hint.await.expect("open");
        put_sector(&hint, 1).await;
        hint.sync_all().await.expect("sync");
    });
    corrupt(&sim, "d/data", 0);
    assert!(view(&sim).whole.contains("s"), "both locations are bad");
}

/// The code cuts the hint of record 2 off before any sync, and makes another
/// sector of the file durable. A crash brings the length back, and nothing of
/// record 2.
#[test]
fn a_sync_settles_no_bytes_past_a_truncation_that_a_crash_undoes() {
    let job = |provider: crate::SimStorageProvider| async move {
        let hint = filled(&provider, "d/hint", 3).await;
        let data = filled(&provider, "d/data", 1).await;
        let last = 2 * SECTOR..3 * SECTOR;
        moonpool_buggify::record!("s", 1, [("d/hint", last.clone()), ("d/data", 0..SECTOR)]);
        put_sector(&data, 0).await;
        data.sync_all().await.expect("sync");
        moonpool_buggify::record!("s", 2, [("d/hint", last)]);
        put_sector(&hint, 2).await;
        hint.set_len(2 * SECTOR).await.expect("cut");
        let bytes = [7; SECTOR_BYTES];
        (hint.write_at_durable(0, &bytes).await).expect("write");
    };
    let config = crate::StorageConfiguration::fast_local();
    let is_undone = |sim: &SimWorld| {
        let inner = sim.inner.read();
        let state = &inner.storage.state;
        let file = &state.path_to_file[&(ip(), "d/hint".to_string())];
        state.files[file].image.size() == 3 * SECTOR
    };
    let sim = crashed(&config, job, is_undone);
    corrupt(&sim, "d/data", 0);
    assert!(view(&sim).whole.contains("s"), "both locations are bad");
}

/// A later record took the padding of record 0, and no sync came yet. Record 0
/// is the copy all the same, and damage on it costs it.
#[test]
fn a_record_overtaken_on_its_padding_is_a_copy_before_the_sync() {
    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let data = filled(&provider, "d/data", 2).await;
        moonpool_buggify::record!("s", 0, [("d/data", 0..2 * SECTOR)]);
        moonpool_buggify::record!("s", 1, [("d/data", SECTOR..2 * SECTOR)]);
        put_sector(&data, 1).await;
        put_sector(&data, 0).await;
    });
    assert_eq!(price(&sim, "d/data", 0).damaged, damaged(&[("s", 0)]));
}

/// Record 6 took one hole of record 5, and a crash then lost the write that
/// filled the other one. That is a torn record: the hole that record 6 took
/// does not count two times.
#[test]
fn a_hole_that_a_later_record_took_hides_no_torn_sector() {
    use moonpool_buggify::record::Location;

    let job = |provider: crate::SimStorageProvider| async move {
        let data = filled(&provider, "d/data", 4).await;
        moonpool_buggify::record!("s", 5, [("d/data", 0..4 * SECTOR)]);
        put_sector(&data, 0).await;
        put_sector(&data, 2).await;
        moonpool_buggify::record!("s", 5, [Location::kept("d/data", 0..4 * SECTOR)]);
        moonpool_buggify::record!("s", 6, [("d/data", 3 * SECTOR..4 * SECTOR)]);
        put_sector(&data, 3).await;
        data.sync_all().await.expect("sync");
        put_sector(&data, 1).await;
    };
    let config = crate::StorageConfiguration::fast_local();
    let sim = crashed(&config, job, |sim| !has_key(sim, "d/data", 1));
    assert_eq!(id_at(&sim, "d/data", 3), Some(6));
    let inner = sim.inner.read();
    let mut declarations = inner.storage.state.records.declarations.values();
    let last = declarations.rfind(|by| by.id == 5).map(|by| by.abandoned);
    assert_eq!(last, Some(true));
}

/// Record 2 took the place of the hint of record 1 with no sync, and the
/// crash left its bytes on the disk. The code gave that place away, as after
/// a sync, so the entry of record 1 is the only location that can be bad.
#[test]
fn a_crash_that_keeps_the_later_bytes_settles_them() {
    let job = |provider: crate::SimStorageProvider| async move {
        let _hint = take_the_hint_of_record_1(&provider).await;
    };
    let config = crate::StorageConfiguration::fast_local();
    let sim = crashed(&config, job, |sim| id_at(sim, "d/hint", 0) == Some(2));
    corrupt(&sim, "d/data", 0);
    assert!(view(&sim).whole.is_empty(), "one bad location");
}

/// Two writes of the hint of record 0 are on their way for two declarations
/// of it, and the later one lands first. The late one belongs to the last
/// declaration too, so damage on the hint costs the record.
#[test]
fn a_write_that_a_later_one_passed_belongs_to_the_last_declaration() {
    let mut sim = world(1);
    let provider = sim.storage_provider(ip());
    let world = sim.downgrade();
    owned(&mut sim, async move {
        let (hint, _data) = record_0(&provider).await;
        let again = || {
            moonpool_buggify::record!("s", 0, [("d/hint", 0..SECTOR), ("d/data", 0..SECTOR)]);
        };
        again();
        latency(&world, 50);
        let mut late = Box::pin(hint.write_at(0, &[7; SECTOR_BYTES]));
        start(&mut late).await;
        again();
        latency(&world, 1);
        put_sector(&hint, 0).await;
        start(&mut late).await;
        late.await.expect("write");
        hint.sync_all().await.expect("sync");
    });
    assert_eq!(view(&sim), RecordView::default());
    corrupt(&sim, "d/hint", 0);
    assert_eq!(view(&sim).damaged, damaged(&[("s", 0)]));
}

/// Record 6 wrote over a half written declaration of record 5, and a crash
/// took that back. The declaration is one that the code never finished, so
/// the older copy of record 5 is the one that counts.
#[test]
fn a_crash_that_takes_the_later_bytes_back_leaves_the_older_copy() {
    let job = |provider: crate::SimStorageProvider| async move {
        let data = filled(&provider, "d/data", 4).await;
        moonpool_buggify::record!("s", 5, [("d/data", 3 * SECTOR..4 * SECTOR)]);
        put_sector(&data, 3).await;
        moonpool_buggify::record!("s", 5, [("d/data", 0..2 * SECTOR)]);
        put_sector(&data, 0).await;
        data.sync_all().await.expect("sync");
        moonpool_buggify::record!("s", 6, [("d/data", 0..2 * SECTOR)]);
        put_other(&data, 0).await;
        put_other(&data, 1).await;
    };
    let config = crate::StorageConfiguration::fast_local();
    let sim = crashed(&config, job, |sim| {
        // The crash tore nothing of record 6.
        id_at(sim, "d/data", 0) == Some(5)
            && !has_key(sim, "d/data", 1)
            && view(sim) == RecordView::default()
    });
    corrupt(&sim, "d/data", 3);
    assert_eq!(view(&sim).damaged, damaged(&[("s", 5)]));
}

/// Record 6 wrote over two sectors of record 5, and the crash kept them. The
/// code gave that place away for good, so the older copy of record 5 is no
/// copy.
#[test]
fn a_crash_that_keeps_the_later_bytes_leaves_the_place_given_away() {
    let job = |provider: crate::SimStorageProvider| async move {
        let data = filled(&provider, "d/data", 4).await;
        moonpool_buggify::record!("s", 5, [("d/data", 3 * SECTOR..4 * SECTOR)]);
        put_sector(&data, 3).await;
        moonpool_buggify::record!("s", 5, [("d/data", 0..3 * SECTOR)]);
        for sector in 0..3 {
            put_sector(&data, sector).await;
        }
        data.sync_all().await.expect("sync");
        moonpool_buggify::record!("s", 6, [("d/data", 0..2 * SECTOR)]);
        put_sector(&data, 0).await;
        put_sector(&data, 1).await;
    };
    let config = crate::StorageConfiguration::fast_local();
    let sim = crashed(&config, job, |sim| id_at(sim, "d/data", 0) == Some(6));
    corrupt(&sim, "d/data", 3);
    assert_eq!(view(&sim), RecordView::default());
    let inner = sim.inner.read();
    assert!(inner.storage.state.records.overtaken.is_empty());
}

/// The same with a truncation in place of the later record: the crash brings
/// the length back, and with it the half written declaration.
#[test]
fn a_crash_that_undoes_a_truncation_leaves_the_older_copy() {
    let job = |provider: crate::SimStorageProvider| async move {
        let hint = filled(&provider, "d/hint", 1).await;
        let data = filled(&provider, "d/data", 1).await;
        moonpool_buggify::record!("s", 5, [("d/hint", 0..SECTOR)]);
        put_sector(&hint, 0).await;
        hint.sync_all().await.expect("sync");
        moonpool_buggify::record!("s", 5, [("d/data", 0..2 * SECTOR)]);
        put_sector(&data, 0).await;
        data.sync_all().await.expect("sync");
        moonpool_buggify::record!("s", 6, [("d/data", SECTOR..2 * SECTOR)]);
        put_sector(&data, 1).await;
        data.set_len(0).await.expect("cut");
    };
    let config = crate::StorageConfiguration::fast_local();
    let sim = crashed(&config, job, |sim| {
        id_at(sim, "d/data", 0) == Some(5) && !has_key(sim, "d/data", 1)
    });
    assert_eq!(view(&sim), RecordView::default());
    corrupt(&sim, "d/hint", 0);
    assert_eq!(view(&sim).damaged, damaged(&[("s", 5)]));
}

/// Record 2 took the place of the hint of record 1 with no sync, and the
/// code then deleted that file for good. No crash gives the place back, so
/// the entry of record 1 is the only location that can be bad.
#[test]
fn a_file_that_is_deleted_for_good_settles_what_was_taken_in_it() {
    let mut sim = world(1);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let hint = take_the_hint_of_record_1(&provider).await;
        provider.delete("d/hint").await.expect("delete");
        provider.sync_dir("d").await.expect("sync the directory");
        drop(hint);
    });
    corrupt(&sim, "d/data", 0);
    assert!(view(&sim).whole.is_empty(), "one bad location");
    let inner = sim.inner.read();
    assert!(inner.storage.state.records.overtaken.is_empty());
}

/// Before the sync of the directory, a crash can bring the file back with
/// the old bytes.
#[test]
fn a_delete_that_a_crash_can_undo_settles_nothing() {
    let mut sim = world(1);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let hint = take_the_hint_of_record_1(&provider).await;
        provider.delete("d/hint").await.expect("delete");
        drop(hint);
    });
    corrupt(&sim, "d/data", 0);
    assert!(view(&sim).whole.contains("s"), "both locations are bad");
}

/// Declare record 5 on two sectors, let record 6 take the second one, and
/// keep record 5 where it is. `sync_first` says whether the bytes of
/// record 6 are durable when the code keeps record 5.
async fn keep_a_record_with_taken_padding(provider: crate::SimStorageProvider, sync_first: bool) {
    use moonpool_buggify::record::Location;

    let data = filled(&provider, "d/data", 2).await;
    moonpool_buggify::record!("s", 5, [("d/data", 0..2 * SECTOR)]);
    moonpool_buggify::record!("s", 6, [("d/data", SECTOR..2 * SECTOR)]);
    put_sector(&data, 0).await;
    if sync_first {
        put_sector(&data, 1).await;
        data.sync_all().await.expect("sync");
    } else {
        data.sync_all().await.expect("sync");
        put_sector(&data, 1).await;
    }
    moonpool_buggify::record!("s", 5, [Location::kept("d/data", 0..2 * SECTOR)]);
}

/// What the disk of `sim` costs when a hole counts as damage.
fn view_of_holes(sim: &SimWorld) -> RecordView {
    let holes = Hypothesis {
        holes: crate::storage::sim::records::Holes::Damaged,
        ..Hypothesis::default()
    };
    view_of(sim, &holes)
}

/// What damage on the sector `sector` of `path` would leave.
fn price(sim: &SimWorld, path: &str, sector: u64) -> RecordView {
    let bytes = sector * SECTOR..(sector + 1) * SECTOR;
    view_of(sim, &Hypothesis::damage(path, bytes))
}

/// Make each write to a disk of `world` last `millis`.
fn latency(world: &crate::WeakSimWorld, millis: u64) {
    let mut config = crate::StorageConfiguration::fast_local();
    let time = std::time::Duration::from_millis(millis);
    config.write_latency = crate::LatencyDistribution::Uniform {
        start: time,
        end: time,
    };
    let mut world = world.upgrade().expect("the world runs");
    world.set_storage_config(config);
}

/// Write other bytes than [`put_sector`] in the sector `sector` of `file`: a
/// crash can roll back only a sector whose bytes changed.
async fn put_other(file: &File, sector: u64) {
    let bytes = [9; SECTOR_BYTES];
    (file.write_at(sector * SECTOR, &bytes).await).expect("write");
}

/// The padding of a kept record that another record took is no hole, once no
/// crash can take the other record back.
#[test]
fn the_padding_that_a_kept_record_gave_away_is_no_hole() {
    for sync_first in [false, true] {
        let mut sim = world(1);
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            keep_a_record_with_taken_padding(provider.clone(), sync_first).await;
            if !sync_first {
                let data = provider.open("d/data", OpenOptions::read_write());
                let data = data.await.expect("open");
                data.sync_all().await.expect("sync");
            }
        });
        assert_eq!(view_of_holes(&sim), RecordView::default(), "{sync_first}");
        corrupt(&sim, "d/data", 0);
        assert_eq!(view(&sim).damaged, damaged(&[("s", 5)]), "{sync_first}");
    }
}

/// A crash that takes the other record back leaves the hole.
#[test]
fn the_padding_that_a_crash_gives_back_is_a_hole() {
    let job = |provider| keep_a_record_with_taken_padding(provider, false);
    let config = crate::StorageConfiguration::fast_local();
    let sim = crashed(&config, job, |sim| !has_key(sim, "d/data", 1));
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
}

/// The later write of the hint landed first, and nothing of the first
/// declaration was adopted. Its hint is gone by the code's own act, and
/// damage on its old entry is not a second bad location.
#[test]
fn a_write_that_a_later_one_passed_leaves_no_bad_location() {
    let mut sim = world(1);
    let provider = sim.storage_provider(ip());
    let world = sim.downgrade();
    owned(&mut sim, async move {
        let hint = filled(&provider, "d/hint", 1).await;
        let data = filled(&provider, "d/data", 2).await;
        moonpool_buggify::record!("s", 0, [("d/hint", 0..SECTOR), ("d/data", 0..SECTOR)]);
        put_sector(&data, 0).await;
        latency(&world, 50);
        let mut late = Box::pin(hint.write_at(0, &[7; SECTOR_BYTES]));
        start(&mut late).await;
        moonpool_buggify::record!(
            "s",
            0,
            [("d/hint", 0..SECTOR), ("d/data", SECTOR..2 * SECTOR)]
        );
        latency(&world, 1);
        put_sector(&data, 1).await;
        put_sector(&hint, 0).await;
        late.await.expect("write");
        hint.sync_all().await.expect("sync");
        data.sync_all().await.expect("sync");
    });
    assert_eq!(view(&sim), RecordView::default());
    assert_eq!(price(&sim, "d/data", 0), RecordView::default());
    assert_eq!(price(&sim, "d/data", 1).damaged, damaged(&[("s", 0)]));
}

/// The price of a crash is what the crash leaves: it can take back the bytes
/// that hide the older copy of record 5, and that copy is damaged.
#[test]
fn a_crash_that_shows_a_damaged_older_copy_has_its_price() {
    let job = |provider: crate::SimStorageProvider| async move {
        let data = filled(&provider, "d/data", 5).await;
        moonpool_buggify::record!("s", 5, [("d/data", 4 * SECTOR..5 * SECTOR)]);
        put_sector(&data, 4).await;
        moonpool_buggify::record!("s", 5, [("d/data", 0..3 * SECTOR)]);
        put_sector(&data, 0).await;
        put_sector(&data, 1).await;
        data.sync_all().await.expect("sync");
        moonpool_buggify::record!("s", 6, [("d/data", 0..SECTOR)]);
        put_other(&data, 0).await;
        moonpool_buggify::record!("s", 7, [("d/data", 2 * SECTOR..3 * SECTOR)]);
        put_sector(&data, 2).await;
    };
    let is_undone =
        |sim: &SimWorld| id_at(sim, "d/data", 0) == Some(5) && !has_key(sim, "d/data", 2);
    let crash = Hypothesis {
        crash: true,
        durable: true,
        ..Hypothesis::default()
    };
    let undone = (0..60).any(|seed| {
        let mut sim = world(seed);
        sim.set_storage_config(crate::StorageConfiguration::fast_local());
        let provider = sim.storage_provider(ip());
        owned(&mut sim, job(provider));
        corrupt(&sim, "d/data", 4);
        assert_eq!(view_of(&sim, &crash).damaged, damaged(&[("s", 5)]));
        sim.simulate_crash_for_process(ip(), true);
        let undone = is_undone(&sim);
        assert!(!undone || view(&sim).damaged == damaged(&[("s", 5)]));
        undone
    });
    assert!(undone, "some seed has this crash");
}

/// The crash takes back the later write and the one below it, and keeps the
/// other sector of record 5. That is a torn record, so the older copy counts.
#[test]
fn a_crash_that_gives_back_neither_key_leaves_the_older_copy() {
    let job = |provider: crate::SimStorageProvider| async move {
        let data = filled(&provider, "d/data", 4).await;
        moonpool_buggify::record!("s", 5, [("d/data", 3 * SECTOR..4 * SECTOR)]);
        put_sector(&data, 3).await;
        data.sync_all().await.expect("sync");
        moonpool_buggify::record!("s", 5, [("d/data", 0..2 * SECTOR)]);
        put_sector(&data, 0).await;
        put_sector(&data, 1).await;
        moonpool_buggify::record!("s", 6, [("d/data", 0..SECTOR)]);
        put_sector(&data, 0).await;
    };
    let config = crate::StorageConfiguration::fast_local();
    let sim = crashed(&config, job, |sim| {
        !has_key(sim, "d/data", 0) && id_at(sim, "d/data", 1) == Some(5)
    });
    assert_eq!(price(&sim, "d/data", 3).damaged, damaged(&[("s", 5)]));
}

/// A clean crash keeps every byte, so it settles what record 2 took.
#[test]
fn a_clean_crash_settles_the_later_bytes() {
    let job = |provider: crate::SimStorageProvider| async move {
        let _hint = take_the_hint_of_record_1(&provider).await;
    };
    let config = crate::StorageConfiguration::fast_local();
    let sim = crashed(&config, job, |sim| {
        let inner = sim.inner.read();
        let reports = &inner.storage.state.crash_reports;
        reports.iter().any(|report| !report.clean_kept.is_empty())
    });
    corrupt(&sim, "d/data", 0);
    assert!(view(&sim).whole.is_empty(), "one bad location");
}

/// A rename over the file takes it away as a delete does.
#[test]
fn a_file_that_is_replaced_for_good_settles_what_was_taken_in_it() {
    let mut sim = world(1);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let _hint = take_the_hint_of_record_1(&provider).await;
        let _new = filled(&provider, "d/new", 1).await;
        let renamed = provider.rename("d/new", "d/hint");
        renamed.await.expect("rename");
        provider.sync_dir("d").await.expect("sync the directory");
    });
    assert!(price(&sim, "d/data", 0).whole.is_empty());
    let inner = sim.inner.read();
    assert!(inner.storage.state.records.overtaken.is_empty());
}

/// Record 5 was whole, and a later batch took its padding. The code keeps
/// record 5: it has no hole.
#[test]
fn the_padding_that_a_whole_record_gave_away_is_no_hole() {
    use moonpool_buggify::record::Location;

    for sync_first in [false, true] {
        let mut sim = world(1);
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let data = filled(&provider, "d/data", 2).await;
            moonpool_buggify::record!("s", 5, [("d/data", 0..2 * SECTOR)]);
            put_sector(&data, 0).await;
            put_sector(&data, 1).await;
            data.sync_all().await.expect("sync");
            moonpool_buggify::record!("s", 6, [("d/data", SECTOR..2 * SECTOR)]);
            put_other(&data, 1).await;
            if sync_first {
                data.sync_all().await.expect("sync");
            }
            moonpool_buggify::record!("s", 5, [Location::kept("d/data", 0..2 * SECTOR)]);
            data.sync_all().await.expect("sync");
        });
        assert_eq!(view_of_holes(&sim), RecordView::default(), "{sync_first}");
        let costs = price(&sim, "d/data", 0).damaged;
        assert_eq!(costs, damaged(&[("s", 5)]), "{sync_first}");
    }
}

/// A third record takes that padding again: it is still no hole.
#[test]
fn the_padding_that_two_records_took_is_no_hole() {
    let mut sim = world(1);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        keep_a_record_with_taken_padding(provider.clone(), false).await;
        let data = provider.open("d/data", OpenOptions::read_write());
        let data = data.await.expect("open");
        moonpool_buggify::record!("s", 7, [("d/data", SECTOR..2 * SECTOR)]);
        put_sector(&data, 1).await;
        data.sync_all().await.expect("sync");
    });
    assert_eq!(id_at(&sim, "d/data", 1), Some(7));
    assert_eq!(view_of_holes(&sim), RecordView::default());
}

/// A crash cut record 5, and record 6 then took the sector that never landed.
/// The code keeps record 5 all the same: that is a hole.
#[test]
fn a_record_that_a_crash_cut_keeps_its_hole_under_another_record() {
    use moonpool_buggify::record::Location;

    let mut sim = world(1);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let data = filled(&provider, "d/data", 2).await;
        moonpool_buggify::record!("s", 5, [("d/data", 0..2 * SECTOR)]);
        put_sector(&data, 0).await;
        data.sync_all().await.expect("sync");
    });
    sim.simulate_crash_for_process(ip(), true);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let data = provider.open("d/data", OpenOptions::read_write());
        let data = data.await.expect("open");
        moonpool_buggify::record!("s", 6, [("d/data", SECTOR..2 * SECTOR)]);
        put_sector(&data, 1).await;
        data.sync_all().await.expect("sync");
        moonpool_buggify::record!("s", 5, [Location::kept("d/data", 0..2 * SECTOR)]);
    });
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
}

/// The code writes the taken padding of a kept record again: the bytes are
/// those of the kept record, as in any hole.
#[test]
fn a_kept_record_takes_a_write_over_its_taken_padding() {
    for sync_first in [true, false] {
        let mut sim = world(1);
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            keep_a_record_with_taken_padding(provider.clone(), sync_first).await;
            let data = provider.open("d/data", OpenOptions::read_write());
            let data = data.await.expect("open");
            put_sector(&data, 1).await;
            data.sync_all().await.expect("sync");
        });
        assert_eq!(view_of_holes(&sim), RecordView::default());
        let costs = price(&sim, "d/data", 1);
        assert_eq!(costs.damaged, damaged(&[("s", 5)]), "{sync_first}");
        assert!(costs.whole.is_empty(), "{sync_first}");
    }
}

/// Record 5 is whole, record 6 took its second sector with no sync, and the
/// code kept record 5. The crash gives the sector back, so record 5 is whole
/// again.
#[test]
fn a_crash_that_gives_a_kept_record_its_padding_back_leaves_it_whole() {
    use moonpool_buggify::record::Location;

    let job = |provider: crate::SimStorageProvider| async move {
        let data = filled(&provider, "d/data", 2).await;
        moonpool_buggify::record!("s", 5, [("d/data", 0..2 * SECTOR)]);
        put_sector(&data, 0).await;
        put_sector(&data, 1).await;
        data.sync_all().await.expect("sync");
        moonpool_buggify::record!("s", 6, [("d/data", SECTOR..2 * SECTOR)]);
        put_other(&data, 1).await;
        moonpool_buggify::record!("s", 5, [Location::kept("d/data", 0..2 * SECTOR)]);
    };
    let config = crate::StorageConfiguration::fast_local();
    // The price of that crash says so before it comes.
    let mut sim = world(1);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, job(provider));
    let crash = Hypothesis {
        crash: true,
        durable: true,
        ..Hypothesis::damage("d/data", 0..SECTOR)
    };
    let costs = view_of(&sim, &crash);
    assert_eq!(costs.damaged, damaged(&[("s", 5)]));
    assert!(costs.whole.is_empty(), "one record");

    let sim = crashed(&config, job, |sim| id_at(sim, "d/data", 1) == Some(5));
    assert_eq!(view_of_holes(&sim), RecordView::default());
    let costs = price(&sim, "d/data", 0);
    assert_eq!(costs.damaged, damaged(&[("s", 5)]));
    assert!(costs.whole.is_empty(), "one record");
}

/// The code truncates a record in part, and the crash keeps that: the code
/// gave the place away for good, so the older copy is no copy.
#[test]
fn a_crash_that_keeps_a_truncation_leaves_the_place_given_away() {
    let job = |provider: crate::SimStorageProvider| async move {
        let hint = filled(&provider, "d/hint", 1).await;
        let data = filled(&provider, "d/data", 2).await;
        moonpool_buggify::record!("s", 5, [("d/hint", 0..SECTOR)]);
        put_sector(&hint, 0).await;
        hint.sync_all().await.expect("sync");
        moonpool_buggify::record!("s", 5, [("d/data", 0..2 * SECTOR)]);
        put_sector(&data, 0).await;
        put_sector(&data, 1).await;
        data.sync_all().await.expect("sync");
        data.set_len(SECTOR).await.expect("cut");
    };
    let config = crate::StorageConfiguration::fast_local();
    let sim = crashed(&config, job, |sim| !has_key(sim, "d/data", 1));
    assert_eq!(id_at(&sim, "d/data", 0), Some(5));
    assert_eq!(price(&sim, "d/hint", 0), RecordView::default());
}

/// A crash left nothing of an entry, and the code holds its record all the
/// same (a journal whose hint survived): all of it is a hole, also after a
/// crash, until the code writes there again.
#[test]
fn a_kept_record_with_no_byte_left_is_damaged() {
    use moonpool_buggify::record::Location;

    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        filled(&provider, "d/data", 2).await;
        moonpool_buggify::record!("s", 5, [Location::kept("d/data", 0..SECTOR)]);
    });
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
    sim.simulate_crash_for_process(ip(), true);
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));

    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let data = provider.open("d/data", OpenOptions::read_write());
        let data = data.await.expect("open");
        moonpool_buggify::record!("s", 5, [("d/data", 0..SECTOR)]);
        put_sector(&data, 0).await;
        data.sync_all().await.expect("sync");
    });
    assert_eq!(view_of_holes(&sim), RecordView::default());
}

/// The same, where the crash also took the end of the file.
#[test]
fn a_kept_record_past_the_end_of_the_file_is_damaged() {
    use moonpool_buggify::record::Location;

    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        filled(&provider, "d/data", 1).await;
        moonpool_buggify::record!("s", 5, [Location::kept("d/data", SECTOR..2 * SECTOR)]);
    });
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
    sim.simulate_crash_for_process(ip(), true);
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
}

/// The code holds a record of which nothing is left, and another record
/// stands on a part of its bytes: only the rest is a hole, and damage on the
/// part costs the other record.
#[test]
fn a_kept_record_with_no_byte_left_takes_none_of_another() {
    use moonpool_buggify::record::Location;

    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let data = filled(&provider, "d/data", 2).await;
        moonpool_buggify::record!("s", 6, [("d/data", 0..SECTOR)]);
        put_sector(&data, 0).await;
        data.sync_all().await.expect("sync");
        moonpool_buggify::record!("s", 5, [Location::kept("d/data", 0..2 * SECTOR)]);
    });
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
    corrupt(&sim, "d/data", 0);
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5), ("s", 6)]));
}

/// The write that fills a hole over a whole record has its key, also with no
/// new declaration.
#[test]
fn a_write_in_a_hole_over_a_whole_record_has_its_key() {
    use moonpool_buggify::record::Location;

    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let data = filled(&provider, "d/data", 2).await;
        let hint = filled(&provider, "d/hint", 1).await;
        moonpool_buggify::record!(
            "s",
            5,
            [
                Location::new("d/hint", 0..SECTOR),
                Location::kept("d/data", 0..SECTOR),
            ]
        );
        put_sector(&hint, 0).await;
        put_sector(&data, 0).await;
        hint.sync_all().await.expect("sync");
        data.sync_all().await.expect("sync");
    });
    assert_eq!(id_at(&sim, "d/hint", 0), Some(5));
    assert_eq!(id_at(&sim, "d/data", 0), Some(5));
    assert_eq!(view_of_holes(&sim), RecordView::default());
}

/// The code holds a record with a hole and says so again, at each open: the
/// hole stays, over the whole record as over a part of it.
#[test]
fn a_record_kept_twice_keeps_its_hole() {
    use moonpool_buggify::record::Location;

    for landed in [false, true] {
        let mut sim = world(11);
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let data = filled(&provider, "d/data", 2).await;
            if landed {
                moonpool_buggify::record!("s", 5, [("d/data", 0..2 * SECTOR)]);
                put_sector(&data, 0).await;
                data.sync_all().await.expect("sync");
            }
            moonpool_buggify::record!("s", 5, [Location::kept("d/data", 0..2 * SECTOR)]);
        });
        sim.simulate_crash_for_process(ip(), true);
        owned(&mut sim, async move {
            moonpool_buggify::record!("s", 5, [Location::kept("d/data", 0..2 * SECTOR)]);
        });
        let shown = view_of_holes(&sim).damaged;
        assert_eq!(shown, damaged(&[("s", 5)]), "a part landed: {landed}");
    }
}

/// Another record takes the whole place of a record with a hole: the code
/// gave that copy away, so damage on its hint costs nothing.
#[test]
fn a_record_with_a_hole_that_another_overwrites_is_no_copy() {
    use moonpool_buggify::record::Location;

    for (landed, reboots) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut sim = world(11);
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let data = filled(&provider, "d/data", 2).await;
            let hint = filled(&provider, "d/hint", 1).await;
            if landed {
                moonpool_buggify::record!("s", 5, [("d/data", 0..2 * SECTOR)]);
                put_sector(&data, 0).await;
                data.sync_all().await.expect("sync");
            }
            moonpool_buggify::record!(
                "s",
                5,
                [
                    Location::new("d/hint", 0..SECTOR),
                    Location::kept("d/data", 0..2 * SECTOR),
                ]
            );
            put_sector(&hint, 0).await;
            hint.sync_all().await.expect("sync");
        });
        if reboots {
            sim.simulate_crash_for_process(ip(), true);
        }
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let data = provider.open("d/data", OpenOptions::read_write());
            let data = data.await.expect("open");
            moonpool_buggify::record!("s", 6, [("d/data", 0..2 * SECTOR)]);
            let bytes = [7; 2 * SECTOR_BYTES];
            data.write_at(0, &bytes).await.expect("write");
            data.sync_all().await.expect("sync");
        });
        assert_eq!(id_at(&sim, "d/hint", 0), Some(5));
        corrupt(&sim, "d/hint", 0);
        let shown = view_of_holes(&sim);
        assert_eq!(
            shown,
            RecordView::default(),
            "a part landed: {landed}, {reboots}"
        );
    }
}

/// The code wrote other bytes over a record, not synced, and holds the
/// record all the same: only a crash could bring it back.
#[test]
fn a_kept_record_under_other_bytes_is_damaged() {
    use moonpool_buggify::record::Location;

    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let data = filled(&provider, "d/data", 1).await;
        moonpool_buggify::record!("s", 5, [("d/data", 0..SECTOR)]);
        put_sector(&data, 0).await;
        data.sync_all().await.expect("sync");
        put_other(&data, 0).await;
        moonpool_buggify::record!("s", 5, [Location::kept("d/data", 0..SECTOR)]);
    });
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
}

/// A crash tore the sector of a record. Where the record reads as it was
/// written (the tear is in the padding), it is no hole. Another record that
/// the code holds there is one.
#[test]
fn a_record_that_reads_whole_in_a_torn_sector_is_no_hole() {
    use moonpool_buggify::record::Location;

    let mut found = 0;
    let cases = (0..400).map(|case| (case / 4, 5 + case % 2, case / 2 % 2));
    for (seed, id, sector) in cases {
        let at = sector * SECTOR;
        let mut sim = world(seed);
        sim.set_storage_config(crate::StorageConfiguration {
            clean_crash_probability: 0.0,
            crash_lost_probability: 0.0,
            shorn_write_probability: 0.5,
            crash_latent_fault_probability: 0.3,
            ..crate::StorageConfiguration::fast_local()
        });
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let data = filled(&provider, "d/data", 1).await;
            moonpool_buggify::record!("s", 5, [("d/data", at..at + SECTOR)]);
            put_sector(&data, sector).await;
        });
        sim.simulate_crash_for_process(ip(), true);
        if has_key(&sim, "d/data", sector) {
            continue;
        }
        {
            // A long run forgets what no disk shows any more.
            let mut world = sim.inner.write();
            let state = &mut world.storage.state;
            let images = state.files.values().map(|file| &file.image);
            state.records.sweep(images);
        }
        let provider = sim.storage_provider(ip());
        let (send, receive) = std::sync::mpsc::channel();
        owned(&mut sim, async move {
            let data = provider.open("d/data", OpenOptions::read_write());
            let data = data.await.expect("open");
            let mut entry = [0; 256];
            let read = data.read_at(at, &mut entry).await;
            moonpool_buggify::record!("s", id, [Location::kept("d/data", at..at + 256)]);
            let whole = read.is_ok() && entry == [7; 256];
            send.send(whole).expect("send");
        });
        let whole = receive.recv().expect("sent") && id == 5;
        found += u32::from(whole);
        let expected = if whole {
            damaged(&[])
        } else {
            damaged(&[("s", id)])
        };
        assert_eq!(
            view_of_holes(&sim).damaged,
            expected,
            "seed {seed}, {id}, {sector}"
        );
    }
    assert!(found > 0, "no seed has a record that reads whole");
}

/// A crash config where each unsynced sector is torn in some way.
fn tearing() -> crate::StorageConfiguration {
    crate::StorageConfiguration {
        clean_crash_probability: 0.0,
        ..crate::StorageConfiguration::fast_local()
    }
}

/// The repair of one hole past the end of the file extends it, and does not
/// end the hole of the next record.
#[test]
fn the_repair_of_one_hole_past_the_end_leaves_the_next() {
    use moonpool_buggify::record::Location;

    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let data = filled(&provider, "d/data", 1).await;
        moonpool_buggify::record!("s", 5, [Location::kept("d/data", SECTOR..2 * SECTOR)]);
        moonpool_buggify::record!("s", 6, [Location::kept("d/data", 2 * SECTOR..3 * SECTOR)]);
        moonpool_buggify::record!("s", 5, [("d/data", SECTOR..2 * SECTOR)]);
        put_sector(&data, 1).await;
        data.sync_all().await.expect("sync");
    });
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 6)]));
}

/// A truncation to the length that the file has changes nothing.
#[test]
fn a_truncation_that_cuts_nothing_leaves_a_hole() {
    use moonpool_buggify::record::Location;

    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let data = filled(&provider, "d/data", 1).await;
        moonpool_buggify::record!("s", 5, [Location::kept("d/data", SECTOR..2 * SECTOR)]);
        data.set_len(SECTOR).await.expect("cut");
    });
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
}

/// The file grows over a hole, and a crash tears the growth.
#[test]
fn a_crash_leaves_a_hole_that_the_file_grew_over() {
    use moonpool_buggify::record::Location;

    let mut lost = Vec::new();
    for seed in 0..40 {
        let mut sim = world(seed);
        sim.set_storage_config(tearing());
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let data = filled(&provider, "d/data", 1).await;
            moonpool_buggify::record!("s", 5, [Location::kept("d/data", SECTOR..2 * SECTOR)]);
            data.set_len(4 * SECTOR).await.expect("grow");
        });
        assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
        sim.simulate_crash_for_process(ip(), true);
        if view_of_holes(&sim).damaged != damaged(&[("s", 5)]) {
            lost.push(seed);
        }
    }
    assert!(lost.is_empty(), "the hole ended: {lost:?}");
}

/// A snapshot stands for others, and a crash took a part of its entry or all
/// of it: with it, the machine lost those others.
#[test]
fn a_snapshot_with_no_byte_left_still_stands_for_others() {
    use moonpool_buggify::record::{Location, Stands};

    for landed in [true, false] {
        let mut sim = world(11);
        sim.set_storage_config(tearing());
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let hint = filled(&provider, "d/hint", 1).await;
            let data = filled(&provider, "d/data", 1).await;
            let entry = Location::new("d/data", SECTOR..3 * SECTOR);
            let parts = [Location::new("d/hint", 0..SECTOR), entry];
            moonpool_buggify::record!("s", 5, parts, stands = Stands::For(0..9));
            put_sector(&hint, 0).await;
            hint.sync_all().await.expect("sync");
            if landed {
                put_sector(&data, 1).await;
                data.sync_all().await.expect("sync");
            }
        });
        sim.simulate_crash_for_process(ip(), true);
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let hint = provider.open("d/hint", OpenOptions::read_write());
            let hint = hint.await.expect("open");
            let entry = Location::kept("d/data", SECTOR..3 * SECTOR);
            let parts = [Location::new("d/hint", 0..SECTOR), entry];
            moonpool_buggify::record!("s", 5, parts, stands = Stands::AsBefore);
            put_sector(&hint, 0).await;
            hint.sync_all().await.expect("sync");
        });
        let shown = view_of_holes(&sim);
        assert_eq!(shown.damaged, damaged(&[("s", 5)]), "{landed}");
        assert_eq!(shown.spans.len(), 1, "a part landed: {landed}");
    }
}

/// A hole over a location of one byte.
#[test]
fn a_hole_can_be_one_byte() {
    use moonpool_buggify::record::Location;

    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        filled(&provider, "d/data", 1).await;
        moonpool_buggify::record!("s", 5, [Location::kept("d/data", 0..1)]);
    });
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
}

/// Another record starts in the torn padding of an entry, with a byte that the
/// padding can hold too. The entry reads whole.
#[test]
fn a_record_that_reads_whole_beside_another_is_no_hole() {
    use moonpool_buggify::record::Location;

    let mut wrong = Vec::new();
    let mut tried = 0;
    for first in [0_u8, 7] {
        for seed in 0..300 {
            let mut sim = world(seed);
            sim.set_storage_config(crate::StorageConfiguration {
                crash_lost_probability: 0.0,
                shorn_write_probability: 0.5,
                crash_latent_fault_probability: 0.3,
                ..tearing()
            });
            let provider = sim.storage_provider(ip());
            owned(&mut sim, async move {
                let data = filled(&provider, "d/data", 1).await;
                moonpool_buggify::record!("s", 5, [("d/data", SECTOR..2 * SECTOR)]);
                put_sector(&data, 1).await;
            });
            sim.simulate_crash_for_process(ip(), true);
            if has_key(&sim, "d/data", 1) {
                continue;
            }
            let provider = sim.storage_provider(ip());
            let (send, receive) = std::sync::mpsc::channel();
            owned(&mut sim, async move {
                let data = provider.open("d/data", OpenOptions::read_write());
                let data = data.await.expect("open");
                let mut entry = [0; 64];
                let read = data.read_at(SECTOR, &mut entry).await;
                let at = SECTOR + 64;
                moonpool_buggify::record!("s", 6, [("d/data", at..at + 64)]);
                let mut other = [9; 64];
                other[0] = first;
                if data.size().await.expect("size") >= at {
                    data.write_at(at, &other).await.expect("write");
                    data.sync_all().await.expect("sync");
                }
                let bytes = SECTOR..SECTOR + 128;
                moonpool_buggify::record!("s", 5, [Location::kept("d/data", bytes)]);
                send.send(read.is_ok() && entry == [7; 64]).expect("send");
            });
            if receive.recv().expect("sent") {
                tried += 1;
                if !view_of_holes(&sim).damaged.is_empty() {
                    wrong.push((first, seed));
                }
            }
        }
    }
    assert!(tried > 0);
    assert!(wrong.is_empty(), "of {tried}: {wrong:?}");
}

/// The entry beside a torn padding reads wrong for one boot, and right again
/// after it.
#[test]
fn a_hole_of_wrong_reads_ends_with_them() {
    use moonpool_buggify::record::Location;

    let mut shown = Vec::new();
    for seed in 0..100 {
        for passing in [false, true] {
            let mut sim = world(seed);
            sim.set_storage_config(crate::StorageConfiguration {
                crash_lost_probability: 0.0,
                shorn_write_probability: 0.5,
                ..tearing()
            });
            let provider = sim.storage_provider(ip());
            owned(&mut sim, async move {
                let data = filled(&provider, "d/data", 1).await;
                moonpool_buggify::record!("s", 5, [("d/data", SECTOR..2 * SECTOR)]);
                put_sector(&data, 1).await;
            });
            sim.simulate_crash_for_process(ip(), true);
            if has_key(&sim, "d/data", 1) {
                continue;
            }
            if passing {
                let mut world = sim.inner.write();
                let state = &mut world.storage.state;
                let id = state.path_to_file[&(ip(), "d/data".to_string())];
                let file = state.files.get_mut(&id).expect("file");
                file.image.corrupt_reads(SECTOR + 10..SECTOR + 12, 1);
            }
            let keep = || async {
                moonpool_buggify::record!("s", 5, [Location::kept("d/data", SECTOR..SECTOR + 64)]);
            };
            owned(&mut sim, keep());
            sim.simulate_crash_for_process(ip(), true);
            owned(&mut sim, keep());
            let provider = sim.storage_provider(ip());
            let (send, receive) = std::sync::mpsc::channel();
            owned(&mut sim, async move {
                let data = provider.open("d/data", OpenOptions::read_write());
                let data = data.await.expect("open");
                let mut entry = [0; 64];
                let read = data.read_at(SECTOR, &mut entry).await;
                send.send(read.is_ok() && entry == [7; 64]).expect("send");
            });
            if receive.recv().expect("sent") {
                shown.push((passing, seed, view_of_holes(&sim).damaged.is_empty()));
            }
        }
    }
    assert!(shown.iter().any(|(passing, ..)| *passing), "{shown:?}");
    assert!(shown.iter().all(|(.., clean)| *clean), "{shown:?}");
}

/// The code cuts the place of a hole off, deletes the file, or cuts it to
/// nothing: it holds the record there no longer, so damage on the hint costs
/// nothing.
#[test]
fn a_hole_that_the_code_cuts_off_is_no_copy() {
    use moonpool_buggify::record::Location;

    for way in 0..3 {
        let mut sim = world(11);
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let data = filled(&provider, "d/data", 2).await;
            let hint = filled(&provider, "d/hint", 1).await;
            let entry = Location::kept("d/data", SECTOR..2 * SECTOR);
            moonpool_buggify::record!("s", 5, [Location::new("d/hint", 0..SECTOR), entry]);
            put_sector(&hint, 0).await;
            hint.sync_all().await.expect("sync");
            match way {
                0 => data.set_len(SECTOR).await.expect("cut"),
                1 => provider.delete("d/data").await.expect("delete"),
                _ => drop(filled(&provider, "d/data", 2).await),
            }
            data.sync_all().await.expect("sync");
            provider.sync_dir("d").await.expect("sync the directory");
        });
        assert_eq!(view_of_holes(&sim), RecordView::default(), "{way}");
        sim.simulate_crash_for_process(ip(), true);
        assert_eq!(view_of_holes(&sim), RecordView::default(), "{way}");
        corrupt(&sim, "d/hint", 0);
        assert_eq!(view_of_holes(&sim), RecordView::default(), "{way}");
    }
}

/// The hole lies past the durable end of the file: the file grew and shrank
/// again before the sync, or the code wrote it again shorter.
#[test]
fn a_hole_past_the_durable_end_does_not_come_back_after_a_cut() {
    use moonpool_buggify::record::Location;

    for grows in [true, false] {
        let mut sim = world(11);
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let data = filled(&provider, "d/data", 1).await;
            let hint = filled(&provider, "d/hint", 1).await;
            let entry = Location::kept("d/data", SECTOR..2 * SECTOR);
            moonpool_buggify::record!("s", 5, [Location::new("d/hint", 0..SECTOR), entry]);
            put_sector(&hint, 0).await;
            hint.sync_all().await.expect("sync");
            if grows {
                data.set_len(4 * SECTOR).await.expect("grow");
                data.set_len(SECTOR).await.expect("cut");
                data.sync_all().await.expect("sync");
            } else {
                drop(filled(&provider, "d/data", 1).await);
            }
        });
        assert_eq!(view_of_holes(&sim), RecordView::default(), "{grows}");
        sim.simulate_crash_for_process(ip(), true);
        assert_eq!(view_of_holes(&sim), RecordView::default(), "{grows}");
    }
}

/// A sync does not end a hole past the end of the file that the code keeps.
#[test]
fn a_hole_past_the_end_stays_over_a_sync() {
    use moonpool_buggify::record::Location;

    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let data = filled(&provider, "d/data", 1).await;
        let hint = filled(&provider, "d/hint", 1).await;
        let entry = Location::kept("d/data", SECTOR..2 * SECTOR);
        moonpool_buggify::record!("s", 5, [Location::new("d/hint", 0..SECTOR), entry]);
        put_sector(&hint, 0).await;
        hint.sync_all().await.expect("sync");
        put_sector(&data, 0).await;
        data.sync_all().await.expect("sync");
    });
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
    sim.simulate_crash_for_process(ip(), true);
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
}

/// A later boot writes over the place of a hole with no record: as over a
/// record that landed, the code gave it away once all of it is written.
#[test]
fn a_write_with_no_record_ends_the_hole_under_it() {
    use moonpool_buggify::record::Location;

    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        drop(filled(&provider, "d/data", 3).await);
        let hint = filled(&provider, "d/hint", 1).await;
        let entry = Location::kept("d/data", 0..2 * SECTOR);
        moonpool_buggify::record!("s", 5, [Location::new("d/hint", 0..SECTOR), entry]);
        put_sector(&hint, 0).await;
        hint.sync_all().await.expect("sync");
    });
    for sector in 0..2 {
        sim.simulate_crash_for_process(ip(), true);
        assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let data = provider.open("d/data", OpenOptions::read_write());
            let data = data.await.expect("open");
            put_sector(&data, sector).await;
            data.sync_all().await.expect("sync");
        });
    }
    assert_eq!(view_of_holes(&sim), RecordView::default());
    sim.simulate_crash_for_process(ip(), true);
    assert_eq!(view_of_holes(&sim), RecordView::default());
}

/// The code writes over a hole while a sync of the file is on its way. That
/// sync does not hold the write, so a crash that takes the write back brings
/// the hole back.
#[test]
fn a_sync_in_flight_does_not_end_a_hole_under_a_later_write() {
    use moonpool_buggify::record::Location;

    let has_size = |sim: &SimWorld, bytes: u64| {
        let state = &sim.inner.read().storage.state;
        let id = state.path_to_file[&(ip(), "d/data".to_string())];
        state.files[&id].image.size() == bytes
    };
    let mut taken_back = 0;
    for seed in 0..40 {
        let mut sim = world(seed);
        sim.set_storage_config(tearing());
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            drop(filled(&provider, "d/data", 1).await);
            let hint = filled(&provider, "d/hint", 1).await;
            let entry = Location::kept("d/data", SECTOR..2 * SECTOR);
            moonpool_buggify::record!("s", 5, [Location::new("d/hint", 0..SECTOR), entry]);
            put_sector(&hint, 0).await;
            hint.sync_all().await.expect("sync");
        });
        sim.simulate_crash_for_process(ip(), true);
        let provider = sim.storage_provider(ip());
        let world = sim.downgrade();
        owned(&mut sim, async move {
            let data = provider.open("d/data", OpenOptions::read_write());
            let data = data.await.expect("open");
            put_other(&data, 0).await;
            sync_lasts(&world, 50);
            let mut sync = Box::pin(data.sync_all());
            std::future::poll_fn(|context| {
                assert!(sync.as_mut().poll(context).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            put_sector(&data, 1).await;
            sync.await.expect("sync");
        });
        sim.simulate_crash_for_process(ip(), true);
        if has_size(&sim, SECTOR) {
            taken_back += 1;
            assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]), "{seed}");
        }
    }
    assert!(taken_back > 0, "some crash takes the write back");
}

/// Make each sync of a disk of `world` last `millis`.
fn sync_lasts(world: &crate::WeakSimWorld, millis: u64) {
    let time = std::time::Duration::from_millis(millis);
    let mut config = tearing();
    config.sync_latency = crate::LatencyDistribution::Uniform {
        start: time,
        end: time,
    };
    let mut world = world.upgrade().expect("the world runs");
    world.set_storage_config(config);
}

/// A write with no record over a hole ends it also when the disk lost the
/// write: the code gave the place away.
#[test]
fn a_lost_write_with_no_record_ends_the_hole_under_it() {
    use moonpool_buggify::record::Location;

    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        drop(filled(&provider, "d/data", 2).await);
        let hint = filled(&provider, "d/hint", 1).await;
        let entry = Location::kept("d/data", 0..SECTOR);
        moonpool_buggify::record!("s", 5, [Location::new("d/hint", 0..SECTOR), entry]);
        put_sector(&hint, 0).await;
        hint.sync_all().await.expect("sync");
    });
    sim.simulate_crash_for_process(ip(), true);
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
    let mut config = crate::StorageConfiguration::fast_local();
    config.phantom_write_probability = 1.0;
    sim.set_storage_config(config);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let data = provider.open("d/data", OpenOptions::read_write());
        let data = data.await.expect("open");
        put_sector(&data, 0).await;
        data.sync_all().await.expect("sync");
    });
    sim.simulate_crash_for_process(ip(), true);
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[]));
}

/// The disk says that it wrote an entry and does not, and a crash tears the
/// sector. The bytes are the same before and after the crash, and they are not
/// the entry.
#[test]
fn a_torn_entry_that_never_reached_the_disk_is_a_hole() {
    use moonpool_buggify::record::Location;

    const HALF: u64 = SECTOR / 2;
    for seed in 0..40 {
        let mut sim = world(seed);
        sim.set_storage_config(tearing());
        let provider = sim.storage_provider(ip());
        let world = sim.downgrade();
        owned(&mut sim, async move {
            let data = filled(&provider, "d/data", 4).await;
            moonpool_buggify::record!("s", 4, [("d/data", SECTOR..SECTOR + HALF)]);
            let half = [7; SECTOR_BYTES / 2];
            data.write_at(SECTOR, &half).await.expect("write");
            let mut config = tearing();
            config.phantom_write_probability = 1.0;
            let mut world = world.upgrade().expect("the world runs");
            world.set_storage_config(config);
            moonpool_buggify::record!("s", 5, [("d/data", SECTOR + HALF..2 * SECTOR)]);
            data.write_at(SECTOR + HALF, &half).await.expect("write");
            world.set_storage_config(tearing());
        });
        sim.simulate_crash_for_process(ip(), true);
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let hint = filled(&provider, "d/hint", 1).await;
            let entry = Location::kept("d/data", SECTOR + HALF..2 * SECTOR);
            moonpool_buggify::record!("s", 5, [Location::new("d/hint", 0..SECTOR), entry]);
            put_sector(&hint, 0).await;
            hint.sync_all().await.expect("sync");
        });
        let found = view_of_holes(&sim).damaged;
        assert!(found.contains(&("s".into(), 5)), "seed {seed}: {found:?}");
    }
}

/// The code cuts the place of a hole off, and a crash takes the cut back: the
/// code holds the record there again.
#[test]
fn a_crash_that_takes_a_cut_back_brings_the_hole_back() {
    use moonpool_buggify::record::Location;

    let job = |provider: crate::SimStorageProvider| async move {
        let data = filled(&provider, "d/data", 2).await;
        let hint = filled(&provider, "d/hint", 1).await;
        let entry = Location::kept("d/data", SECTOR..2 * SECTOR);
        moonpool_buggify::record!("s", 5, [Location::new("d/hint", 0..SECTOR), entry]);
        put_sector(&hint, 0).await;
        hint.sync_all().await.expect("sync");
        data.set_len(SECTOR).await.expect("cut");
    };
    let sim = crashed(&tearing(), job, |sim| {
        let state = &sim.inner.read().storage.state;
        let id = state.path_to_file[&(ip(), "d/data".to_string())];
        state.files[&id].image.size() == 2 * SECTOR
    });
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
    corrupt(&sim, "d/hint", 0);
    assert_eq!(view_of_holes(&sim).damaged, damaged(&[("s", 5)]));
}

/// The code fills a hole, and later writes bytes of no record there: the
/// record is gone by its own act, and no crash makes a hole of it again.
#[test]
fn a_hole_that_was_filled_does_not_come_back() {
    use moonpool_buggify::record::Location;

    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        let data = filled(&provider, "d/data", 1).await;
        moonpool_buggify::record!("s", 5, [Location::kept("d/data", 0..2 * SECTOR)]);
        put_sector(&data, 0).await;
        data.sync_all().await.expect("sync");
        put_other(&data, 0).await;
        data.sync_all().await.expect("sync");
    });
    assert_eq!(view_of_holes(&sim), RecordView::default());
    sim.simulate_crash_for_process(ip(), true);
    assert_eq!(view_of_holes(&sim), RecordView::default());
}

/// The entry of a snapshot has no hint, and a crash tore all of it. Each open
/// declares it again as it was: it still stands for the others, also after
/// the simulator forgot what no disk shows, and only the last declaration
/// counts.
#[test]
fn a_snapshot_known_by_its_torn_entry_keeps_what_it_holds() {
    use moonpool_buggify::record::{Location, Stands};

    let job = |provider: crate::SimStorageProvider| async move {
        let data = filled(&provider, "d/data", 1).await;
        let entry = Location::new("d/data", SECTOR..2 * SECTOR);
        moonpool_buggify::record!("s", 5, [entry], stands = Stands::For(0..9));
        put_sector(&data, 1).await;
    };
    let mut sim = crashed(&tearing(), job, |sim| {
        let state = &sim.inner.read().storage.state;
        let id = state.path_to_file[&(ip(), "d/data".to_string())];
        state.files[&id].image.size() == SECTOR
    });
    for open in 0..3 {
        {
            let mut world = sim.inner.write();
            let state = &mut world.storage.state;
            let images = state.files.values().map(|file| &file.image);
            state.records.sweep(images);
        }
        owned(&mut sim, async move {
            let entry = Location::kept("d/data", SECTOR..2 * SECTOR);
            moonpool_buggify::record!("s", 5, [entry], stands = Stands::AsBefore);
        });
        let shown = view_of_holes(&sim);
        assert_eq!(shown.damaged, damaged(&[("s", 5)]), "{open}");
        assert_eq!(shown.spans.len(), 1, "{open}");
        let state = &sim.inner.read().storage.state;
        let id = state.path_to_file[&(ip(), "d/data".to_string())];
        assert_eq!(state.files[&id].image.keys().open_holes().count(), 1);
    }
}

/// A fault can ride on a write in the file of a hole: the hole stays under a
/// write beside it, and ends under one of another record over all of it.
#[test]
fn a_fault_on_a_write_beside_a_hole_sees_the_hole() {
    use moonpool_buggify::record::Location;

    let mut sim = world(11);
    let provider = sim.storage_provider(ip());
    owned(&mut sim, async move {
        filled(&provider, "d/data", 4).await;
        moonpool_buggify::record!("s", 5, [Location::kept("d/data", 0..2 * SECTOR)]);
        moonpool_buggify::record!("s", 6, [("d/data", 0..4 * SECTOR)]);
    });
    let six = {
        let records = &sim.inner.read().storage.state.records;
        *records.declarations.keys().max().expect("record 6")
    };
    for (bytes, expected) in [
        (SECTOR..4 * SECTOR, damaged(&[("s", 5)])),
        (0..4 * SECTOR, damaged(&[])),
    ] {
        let fault = Hypothesis {
            holes: crate::storage::sim::records::Holes::Damaged,
            rekey: Some(Rekey {
                path: "d/data".to_string(),
                bytes: bytes.clone(),
                keys: vec![(bytes.clone(), key_of(six, 0))],
            }),
            ..Hypothesis::default()
        };
        assert_eq!(view_of(&sim, &fault).damaged, expected, "{bytes:?}");
    }
}

/// The code writes other bytes over one location of a durable record, with no
/// sync, and its boot ends with the page cache on the disk. The other bytes are
/// durable from then on: a later crash takes nothing back, so it does not tear
/// the record, and damage in the other location costs no more than before.
#[test]
fn what_a_kill_leaves_on_the_disk_is_given_away_for_good() {
    for kills in [false, true] {
        let mut sim = world(11);
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let data = filled(&provider, "d/data", 2).await;
            let hint = filled(&provider, "d/hint", 2).await;
            let places = [("d/data", 0..SECTOR), ("d/hint", 0..SECTOR)];
            moonpool_buggify::record!("s", 5, places);
            for file in [&data, &hint] {
                put_sector(file, 0).await;
                file.sync_all().await.expect("sync");
            }
            put_other(&hint, 0).await;
            if !kills {
                hint.sync_all().await.expect("sync");
            }
        });
        corrupt(&sim, "d/data", 0);
        if kills {
            sim.simulate_kill_keep_cache_for_process(ip());
        }
        let before = view_of_holes(&sim);
        assert!(before.whole.is_empty(), "{kills}: {before:?}");
        sim.simulate_crash_for_process(ip(), true);
        assert_eq!(view_of_holes(&sim), before, "{kills}");
    }
}

/// The code writes other bytes over a part of a durable record or over all of
/// it, with no sync, and keeps the record. A crash takes the other bytes back:
/// the record is whole again.
#[test]
fn a_crash_that_gives_a_kept_record_its_bytes_back_ends_the_hole() {
    use moonpool_buggify::record::Location;

    for first in [0, 1] {
        let job = |provider: crate::SimStorageProvider| async move {
            let data = filled(&provider, "d/data", 2).await;
            moonpool_buggify::record!("s", 5, [("d/data", 0..2 * SECTOR)]);
            put_sector(&data, 0).await;
            put_sector(&data, 1).await;
            data.sync_all().await.expect("sync");
            for sector in first..2 {
                put_other(&data, sector).await;
            }
            moonpool_buggify::record!("s", 5, [Location::kept("d/data", 0..2 * SECTOR)]);
        };
        let config = crate::StorageConfiguration::fast_local();
        let is_back = |sim: &SimWorld| [0, 1].map(|at| id_at(sim, "d/data", at)) == [Some(5); 2];
        let sim = crashed(&config, job, is_back);
        assert_eq!(view_of_holes(&sim), RecordView::default(), "{first}");
        for sector in [0, 1] {
            let costs = price(&sim, "d/data", sector).damaged;
            assert_eq!(costs, damaged(&[("s", 5)]), "{first}");
        }
        let sim = crashed(&config, job, |sim| {
            !is_back(sim) && has_key(sim, "d/data", 0)
        });
        if first == 1 {
            let left = view_of_holes(&sim).damaged;
            assert_eq!(left, damaged(&[("s", 5)]), "the crash kept the other bytes");
        }
    }
}

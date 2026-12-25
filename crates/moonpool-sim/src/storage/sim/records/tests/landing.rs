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
    let price = Hypothesis::damage("d/data", 0..SECTOR);
    let view = sim.inner.read().storage.state.record_view(ip(), &price);
    assert_eq!(view.damaged, damaged(&[("s", 0)]));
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

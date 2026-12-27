//! Faults that the engine priced too low: it could then take more copies
//! than the rule allows, or it blamed the loss on the wrong side.

use super::*;

const SECTOR: u64 = SECTOR_SIZE as u64;

/// A machine that no shard and no guard names yet: a crash takes each name that is not
/// synced.
fn machine_of_no_shard() -> (SimWorld, ShardBook) {
    let mut sim = SimWorld::new();
    sim.set_storage_config(StorageConfiguration {
        unsynced_dir_entry_loss_probability: 1.0,
        ..StorageConfiguration::fast_local()
    });
    let book = ShardBook::new();
    let group = GroupConfig {
        faults: GroupFaults::Random,
        only: None,
    };
    book.add_group("nodes", &[ip(A)], &group);
    sim.set_shard_book(Some(book.clone()));
    (sim, book)
}

/// Whether the disk of A shows damage in its copy of `shard`.
fn is_lost_on_a(sim: &SimWorld, book: &ShardBook, shard: &str) -> bool {
    sim.refresh_shard_copies(None);
    book.knows_damaged(ip(A), shard)
}

fn is_on_a(sim: &SimWorld, path: &str) -> bool {
    let state = &sim.inner.read().storage.state;
    state.path_to_file.contains_key(&(ip(A), path.to_string()))
}

/// No shard names A yet, and a crash takes a name in a store that is claimed
/// for a family. A shard of the family that comes later starts with that loss.
/// A shard of no family pays nothing for it.
#[test]
fn a_family_store_of_no_shard_keeps_its_lost_name() {
    let (mut sim, book) = machine_of_no_shard();
    write_on_a(&mut sim, &[("d/meta", Said::Family)], true);
    write_on_a(&mut sim, LATE, false);
    crash_a(&mut sim, &book);
    assert!(!is_on_a(&sim, "d/late"), "the crash took the name");
    declare_on_a(&book, "t", None);
    assert!(!is_lost_on_a(&sim, &book, "t"), "no store of `t` lost it");
    declare_on_a(&book, "fam 1", None);
    assert!(is_lost_on_a(&sim, &book, "fam 1"), "its store lost a file");
    assert!(!is_lost_on_a(&sim, &book, "t"), "`t` still lost nothing");
}

/// The same for a whole directory of the family.
#[test]
fn a_family_directory_of_no_shard_that_a_crash_takes_costs_the_family() {
    let (mut sim, book) = machine_of_no_shard();
    write_in_new(&mut sim, &["new"], &[("new/meta", Said::Family)]);
    crash_a(&mut sim, &book);
    assert!(!is_on_a(&sim, "new/meta"), "the crash took the directory");
    declare_on_a(&book, "t", None);
    assert!(!is_lost_on_a(&sim, &book, "t"), "no store of `t` lost it");
    declare_on_a(&book, "fam 1", None);
    assert!(is_lost_on_a(&sim, &book, "fam 1"), "it lost its store");
    assert!(!is_lost_on_a(&sim, &book, "t"), "`t` still lost nothing");
}

/// No shard names A yet, and a crash brings an older file with no key back,
/// in a store that a record or a claim beside it names. The shard of the store
/// starts with that loss, and no other one does. A store that only a family
/// claims is not in the list: damage there costs every shard of the machine
/// until a shard of the family comes.
#[test]
fn an_older_file_with_no_key_costs_the_store_beside_it() {
    for (beside, owner) in [
        (&[("d/f", Said::Record(1))][..], Some("s")),
        (&[("d/f", Said::Claim)][..], Some("s")),
        (&[("e/f", Said::Record(1))][..], None),
    ] {
        for renamed in [false, true] {
            let (mut sim, book) = machine_of_no_shard();
            write_on_a(&mut sim, beside, true);
            write_on_a(&mut sim, &[("d/old", Said::Nothing)], true);
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                if renamed {
                    put_unnamed(&provider, "d/new", None).await;
                    provider.rename("d/new", "d/old").await.expect("rename");
                } else {
                    provider.delete("d/old").await.expect("delete");
                }
            });
            crash_a(&mut sim, &book);
            assert!(is_on_a(&sim, "d/old"), "it is back: {owner:?} {renamed}");
            for shard in ["t", "s"] {
                declare_on_a(&book, shard, None);
            }
            for shard in ["t", "s"] {
                assert_eq!(
                    is_lost_on_a(&sim, &book, shard),
                    owner == Some(shard),
                    "{shard}, renamed {renamed}, the store of {owner:?}"
                );
            }
        }
    }
}

/// A claim says that the file belongs to the shard. A store that repairs
/// nothing needs the last file it claimed, also when that one holds no record
/// yet: a crash that takes its name costs the copy, before and after it lands.
#[test]
fn the_last_claimed_file_of_a_store_that_repairs_nothing_costs_its_copy() {
    for (beside, needed) in [
        (&[][..], true),
        (&[("d/meta", Said::Claim)][..], false),
        (&[("d/f", Said::Record(1))][..], false),
        (&[("d/f", Said::Nothing)][..], true),
        (&[("e/f", Said::OtherClaim)][..], true),
    ] {
        for may_lose in [false, true] {
            let (mut sim, book) = world();
            sim.set_storage_config(StorageConfiguration {
                unsynced_dir_entry_loss_probability: 1.0,
                ..StorageConfiguration::fast_local()
            });
            if may_lose {
                declare_no_repairs(&book);
                for machine in [B, C] {
                    write_on(&mut sim, machine, &[("d/only", Said::Claim)], true);
                }
            } else {
                declare_on_a(&book, "s", Some(false));
            }
            write_on_a(&mut sim, beside, true);
            write_on_a(&mut sim, &[("d/only", Said::Claim)], false);
            sim.simulate_crash_for_process(ip(A), true);
            let case = format!("{}, may lose {may_lose}", beside.len());
            assert_eq!(is_on_a(&sim, "d/only"), needed && !may_lose, "{case}");
            assert_eq!(is_lost_on_a(&sim, &book, "s"), needed && may_lose, "{case}");
        }
    }
}

/// Record 1 is durable in two sectors of `d/f` on A, and record 2 in another
/// file. A writes record 1 again with two writes, the first one in the cache
/// and the second one on its way. Then the engine decides a crash of A. B lost
/// record 2 when `b_lost`.
fn half_in_flight(b_lost: bool) -> (SimWorld, Arc<std::sync::Mutex<Vec<Flight>>>) {
    let (mut sim, _book) = world();
    for machine in [B, C] {
        write_record(&mut sim, machine, "d/f", Some(1), true);
        write_record(&mut sim, machine, "d/two", Some(2), true);
    }
    write_record(&mut sim, A, "d/two", Some(2), true);
    if b_lost {
        sim.corrupt_process_file_bytes(ip(B), "d/two", 0..512)
            .expect("corrupt");
    }
    let open = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (flights, provider) = (Arc::clone(&open), sim.storage_provider(ip(A)));
    owned(&mut sim, A, async move {
        let file = provider
            .open("d/f", OpenOptions::create_write())
            .await
            .expect("open");
        moonpool_buggify::record!("s", 1, [("d/f", 0..2 * SECTOR)]);
        file.write_at(0, &[7; 1024]).await.expect("write");
        file.sync_all().await.expect("sync");
        provider.sync_dir("d").await.expect("sync dir");
        moonpool_buggify::record!("s", 1, [("d/f", 0..2 * SECTOR)]);
        file.write_at(0, &[8; 512]).await.expect("the first half");
        let mut second: Flight =
            Box::pin(async move { file.write_at(SECTOR, &[8; 512]).await.map(|_| ()) });
        std::future::poll_fn(|context| {
            assert!(second.as_mut().poll(context).is_pending(), "on its way");
            std::task::Poll::Ready(())
        })
        .await;
        flights.lock().expect("one thread").push(second);
    });
    drop(sim.take_storage_fault_records());
    assert!(sim.admit_fault(&Fault::Reboot(ip(A))).is_ok());
    sim.decide_kill(ip(A));
    (sim, open)
}

type Flight = std::pin::Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>;

/// The second write lands and the disk corrupts it. The crash can still take
/// the first one back: the record is then torn, and the damage on its bytes
/// costs the whole copy. So the fault strikes only where the rule affords the
/// copy.
#[test]
fn a_corrupted_write_under_a_decided_crash_costs_the_copy_that_the_crash_can_tear() {
    for b_lost in [false, true] {
        let (mut sim, _open) = half_in_flight(b_lost);
        sim.set_storage_config(StorageConfiguration {
            write_corruption_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        while sim.has_pending_events() {
            sim.step();
        }
        let strikes = sim.take_storage_fault_records().len();
        assert_eq!(strikes > 0, !b_lost, "B lost record 2: {b_lost}");
    }
}

/// The disk judges a fault on the write that lands, and the crash of the
/// machine is decided. The engine reads the disk for that judgement: the write
/// still counts as one that the crash can tear, so the loss of the crash stays
/// the engine's own. A later call of the code that needs the copy explains the
/// breach then.
#[test]
fn a_write_that_the_disk_judges_stays_one_that_the_crash_can_tear() {
    let (mut sim, book) = world();
    declare_on_a(&book, "t", None);
    write_on_a(&mut sim, &[("e/t", Said::OtherRecord(1))], true);
    for machine in [A, B, C] {
        write_record(&mut sim, machine, "d/f", Some(1), true);
    }
    let provider = sim.storage_provider(ip(A));
    let open = Arc::new(std::sync::Mutex::new(Vec::new()));
    let flights = Arc::clone(&open);
    owned(&mut sim, A, async move {
        let file = provider.open("d/f", OpenOptions::read_write()).await;
        let file = file.expect("open");
        moonpool_buggify::record!("s", 1, [("d/f", 0..512)]);
        let mut write: Flight =
            Box::pin(async move { file.write_at(0, &[8; 512]).await.map(|_| ()) });
        std::future::poll_fn(|context| {
            assert!(write.as_mut().poll(context).is_pending(), "on its way");
            std::task::Poll::Ready(())
        })
        .await;
        flights.lock().expect("one thread").push(write);
    });
    assert!(sim.admit_fault(&Fault::Reboot(ip(A))).is_ok());
    // An error could make the code crash over a write of `t`, which has one
    // copy: each error is refused, after the engine read the disk.
    sim.set_storage_config(StorageConfiguration {
        write_eio_probability: 1.0,
        ..StorageConfiguration::fast_local()
    });
    while sim.has_pending_events() {
        sim.step();
    }
    assert!(sim.take_storage_fault_records().is_empty(), "no error");
    sim.refresh_shard_copies(None);
    declare_on_all(&book, "s", Keep::All, None);
    let broken = book.tick(at(1));
    assert_eq!(broken, Vec::new(), "the call did it");
}

/// Rot below a write on A, and then the rule gives the sector no more faults.
fn immune_over_rot(sim: &mut SimWorld) {
    let provider = sim.storage_provider(ip(A));
    owned(sim, A, async move {
        provider.create_dir_all("d").await.expect("mkdir");
        put_synced(&provider, "d/f", None).await;
    });
    sim.corrupt_process_file_bytes(ip(A), "d/f", 0..512)
        .expect("rot");
    let focus = crate::storage::FaultFocus::new().background(0.0);
    sim.set_fault_focus(ip(A), focus);
}

fn image_of_a<T>(sim: &SimWorld, read: impl FnOnce(&mut super::super::FileImage) -> T) -> T {
    let state = &mut sim.inner.write().storage.state;
    let id = state.path_to_file[&(ip(A), "d/f".to_string())];
    read(&mut state.files.get_mut(&id).expect("the file").image)
}

fn first_bytes(sim: &SimWorld) -> Vec<u8> {
    image_of_a(sim, |image| {
        let mut held = vec![0; 512];
        image.read(0, &mut held).expect("read");
        held
    })
}

/// A write heals rot on a sector that gets no more faults, its writeback
/// fails, and the code drops the cache. The rot does not come back: as in a
/// crash, the write landed.
#[test]
fn a_dropped_cache_brings_no_rot_back_on_an_immune_sector() {
    let (mut sim, _book) = world();
    immune_over_rot(&mut sim);
    let provider = sim.storage_provider(ip(A));
    owned(&mut sim, A, async move {
        let file = provider.open("d/f", OpenOptions::read_write()).await;
        let file = file.expect("open");
        file.write_at(0, &[9; 512]).await.expect("heal");
    });
    let stranded = image_of_a(&sim, |image| image.fail_writeback(true, &|_| 0.0));
    assert_eq!(stranded, vec![0], "the write is in the cache alone");
    let provider = sim.storage_provider(ip(A));
    owned(&mut sim, A, async move {
        let file = provider.open("d/f", OpenOptions::read_write()).await;
        file.expect("open").drop_cache().await.expect("drop");
    });
    assert_eq!(first_bytes(&sim), vec![9; 512]);
    assert!(image_of_a(&sim, |image| !image.has_damage()));
}

/// The code cuts rot off with no sync, on a sector that gets no more faults. A
/// crash does not bring the rot back: the cut stays.
#[test]
fn a_crash_brings_no_rot_back_with_a_cut_part_that_is_immune() {
    for latent in [false, true] {
        let (mut sim, _book) = world();
        sim.set_storage_config(StorageConfiguration {
            length_survives_crash_probability: 0.0,
            ..StorageConfiguration::fast_local()
        });
        if latent {
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                provider.create_dir_all("d").await.expect("mkdir");
                put_synced(&provider, "d/f", None).await;
            });
            image_of_a(&sim, |image| image.plant_latent(0));
            let focus = crate::storage::FaultFocus::new().background(0.0);
            sim.set_fault_focus(ip(A), focus);
        } else {
            immune_over_rot(&mut sim);
        }
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let file = provider.open("d/f", OpenOptions::read_write()).await;
            file.expect("open").set_len(0).await.expect("cut");
        });
        sim.simulate_crash_for_process(ip(A), true);
        assert!(
            image_of_a(&sim, |image| !image.has_damage()),
            "latent {latent}"
        );
        if image_of_a(&sim, |image| image.size()) > 0 {
            assert_eq!(first_bytes(&sim), vec![8; 512], "latent {latent}");
        }
    }
}

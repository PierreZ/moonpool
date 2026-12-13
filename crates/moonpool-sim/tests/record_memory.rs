//! What `record!` costs in memory: the keys on the bytes (a visible and a
//! durable copy) and the declarations the record book keeps.
//!
//! One store writes and syncs many records of 4 KiB, each declared with
//! `record!`, then the same writes with no declaration. The heap that the
//! world still holds after each is counted by this binary's allocator; the
//! difference, divided by the number of records, is the cost of one
//! record. It must stay a small share of the bytes it describes.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};

use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::{SimWorld, StorageConfiguration};

/// The live heap of the binary, in bytes.
static LIVE: AtomicIsize = AtomicIsize::new(0);

struct Counting;

// SAFETY: every call forwards to `System` with the same arguments; the
// counter only adds and subtracts the sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(size(layout), Ordering::Relaxed);
        // SAFETY: the caller's contract is `System`'s.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(size(layout), Ordering::Relaxed);
        // SAFETY: the caller's contract is `System`'s.
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn size(layout: Layout) -> isize {
    isize::try_from(layout.size()).expect("an allocation fits isize")
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const RECORDS: u64 = 2000;
const RECORD: u64 = 4096;

/// The heap a world holds after it wrote and synced `RECORDS` records,
/// declared with `record!` when `declare`.
fn held(declare: bool) -> isize {
    let mut sim = SimWorld::new_with_seed(1);
    sim.set_storage_config(StorageConfiguration::fast_local());
    let provider = sim.storage_provider("10.0.1.1".parse().expect("ip"));
    let before = LIVE.load(Ordering::Relaxed);
    sim.block_on(1, async move {
        provider.create_dir_all("d").await.expect("dir");
        let file = provider
            .open("d/log", OpenOptions::create_write())
            .await
            .expect("open");
        let bytes = vec![0x5A; usize::try_from(RECORD).expect("small")];
        for id in 0..RECORDS {
            let at = id * RECORD;
            if declare {
                // Two locations, as a journal's hint and entry.
                moonpool_sim::record!(
                    "s",
                    id,
                    [("d/log", at..at + 64), ("d/log", at + 64..at + RECORD)]
                );
            }
            file.write_at(at, &bytes).await.expect("write");
        }
        file.sync_all().await.expect("sync");
    });
    let after = LIVE.load(Ordering::Relaxed);
    drop(sim);
    after - before
}

#[test]
fn a_record_costs_a_small_share_of_its_bytes() {
    let plain = held(false);
    let declared = held(true);
    let per_record = (declared - plain) / isize::try_from(RECORDS).expect("small");
    let share = f64::from(i32::try_from(per_record).expect("small")) / 4096.0;
    eprintln!(
        "record! costs {per_record} bytes for each record of 4 KiB ({:.1}%)",
        share * 100.0
    );
    // Measured at 473 bytes (11.5%) when this test was written: about 160
    // for the keys (two runs, each kept visible and durable), the rest for
    // the declaration the book keeps while a key of it is on a disk.
    assert!(
        per_record < 600,
        "record! costs {per_record} bytes for each record of 4 KiB"
    );
}

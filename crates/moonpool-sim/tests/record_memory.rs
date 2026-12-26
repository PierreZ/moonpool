//! What a simulated disk costs in memory.
//!
//! A synced file is there one time, although the disk keeps a visible and a
//! durable image of it, and a quiet live run, such as one behind a web page,
//! does not grow with its age.
//!
//! What `record!` costs: the keys on the bytes (a visible and a
//! durable copy) and the declarations the record book keeps.
//!
//! One store writes and syncs many records of 4 KiB, each declared with
//! `record!`, then the same writes with no declaration. The heap that the
//! world still holds after each is counted by this binary's allocator; the
//! difference, divided by the number of records, is the cost of one
//! record. It must stay a small share of the bytes it describes.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};

use std::time::Duration;

use async_trait::async_trait;
use moonpool_core::{OpenOptions, StorageFile, StorageProvider, TimeProvider};
use moonpool_sim::{
    LiveStatus, Process, SimContext, SimWorld, SimulationBuilder, SimulationError,
    SimulationResult, StorageConfiguration, Workload,
};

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

/// One test at a time counts the heap.
static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
fn a_synced_file_is_in_memory_one_time() {
    let _one = ONE.lock().expect("no other test failed");
    let held = held(false);
    let written = isize::try_from(RECORDS * RECORD).expect("small");
    eprintln!("a file of {written} bytes costs {held} bytes");
    // Two images that share no page cost twice the file.
    assert!(
        held * 100 < written * 125,
        "a synced file of {written} bytes costs {held} bytes"
    );
}

#[test]
fn a_record_costs_a_small_share_of_its_bytes() {
    let _one = ONE.lock().expect("no other test failed");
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

/// The bytes of the file that a [`Ring`] writes over and over.
const RING: u64 = 1 << 20;

/// Fills a file, then writes one block of it and syncs, five times a second.
struct Ring;

#[async_trait]
impl Process for Ring {
    fn name(&self) -> &'static str {
        "ring"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let io = |error: std::io::Error| SimulationError::InvalidState(error.to_string());
        let file = ctx
            .storage()
            .open("ring", OpenOptions::create_write())
            .await
            .map_err(io)?;
        file.write_at(0, &vec![1; usize::try_from(RING).expect("small")])
            .await
            .map_err(io)?;
        file.sync_all().await.map_err(io)?;
        let mut round = 0_u64;
        while !ctx.shutdown().is_cancelled() {
            // A block that lies over two pages, with other bytes each time.
            let at = (round * 4096 + 2048) % (RING - 4096);
            let byte = u8::try_from(round % 251).expect("under 251");
            file.write_at(at, &[byte; 4096]).await.map_err(io)?;
            file.sync_all().await.map_err(io)?;
            round += 1;
            if ctx.time().sleep(Duration::from_millis(200)).await.is_err() {
                break;
            }
        }
        Ok(())
    }
}

/// Waits until the run is dropped.
struct Watch;

#[async_trait]
impl Workload for Watch {
    fn name(&self) -> &'static str {
        "watch"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

#[test]
fn a_quiet_live_run_does_not_grow() {
    const NODES: u64 = 3;
    let _one = ONE.lock().expect("no other test failed");
    let mut sim = SimulationBuilder::new()
        .processes(3, || Box::new(Ring))
        .workload(Watch)
        .capture_timeline(false)
        .set_iterations(1)
        .set_debug_seeds(vec![42])
        .live()
        .expect("a live run");
    // The tables of the assertions are there from now on: they are on the heap
    // when the explorer is not built in, and they are no part of a disk.
    let before = LIVE.load(Ordering::Relaxed);
    let clock = sim.clock();
    let disks = isize::try_from(NODES * RING).expect("small");
    let mut held = Vec::new();
    // Ten minutes: each node goes over its file about twelve times.
    for minute in (2..=10).step_by(2) {
        let until = Duration::from_secs(minute * 60);
        let status = sim.advance(&mut || clock.now() >= until);
        assert!(matches!(status, LiveStatus::Running), "{status:?}");
        held.push(LIVE.load(Ordering::Relaxed) - before);
    }
    eprintln!("disks of {disks} bytes cost {held:?} bytes, every two minutes");
    for held in held {
        assert!(
            held * 100 < disks * 125,
            "disks of {disks} bytes cost {held} bytes"
        );
    }
}

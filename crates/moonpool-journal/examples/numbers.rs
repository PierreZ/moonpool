//! The numbers of the bitcask store on the real filesystem, as Markdown:
//! what a commit costs, what a merge rewrites, how long an open takes as
//! the journal grows, and how much memory the keydir holds per key.
//!
//! Every file call goes through a counting wrapper around
//! `TokioStorageProvider`, so the sync and byte counts are exact, not
//! estimated. A global allocator that counts live heap bytes gives the
//! keydir's memory. Times are wall clock on this machine and this disk.
//!
//! 1. **Commits.** For a few batch shapes: durable writes, `fsync`s and
//!    directory syncs per commit, bytes written per commit, write
//!    amplification (bytes written over payload bytes), latency p50 and p99.
//! 2. **Merge.** A journal of 1 KiB records over many pairs, with 10%, 50%
//!    or 90% of its positions still live: what merging every old pair
//!    writes, per byte of live payload, and what it frees. Then the cost of
//!    one merge call with a small budget as the keydir grows.
//! 3. **Open.** A journal of N small records: the time of `Journal::open`
//!    (which syncs each file and drops its cached pages, then reads every
//!    hint record and the last batch's entries), the bytes it reads and its
//!    read calls.
//! 4. **Keydir.** The heap the open journal holds per live key.
//! 5. **Replay and scrub.** A journal of N small records: the bytes and the
//!    read calls of a `replay` of every position and of one whole `scrub`
//!    pass.
//! 6. **Stretches.** The same journal with one place for each key, and with
//!    stretches of 32, 64 and 128 KiB: the heap it holds, the time of an
//!    open, of the read of one old record, and what a commit reads.
//!
//! `--quick` runs small sizes; CI runs it that way, so the example stays
//! runnable. The numbers recorded in
//! `docs/benchmarks/journal-numbers.md` come from a full run in release
//! mode:
//!
//! ```text
//! cargo run --release -p moonpool-journal --example numbers
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use clap::Parser;
use hdrhistogram::Histogram;
use moonpool_core::{
    AlignedBuf, IoConstraints, LocalStorageFile, LocalStorageProvider, OpenOptions,
    TokioStorageProvider,
};
use moonpool_journal::{Batch, ID_SIZE, Journal, JournalConfig, JournalId};

type Error = Box<dyn std::error::Error>;
type Result<T> = std::result::Result<T, Error>;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;

// ---------------------------------------------------------------------------
// Live heap bytes, for the keydir's memory.

/// The system allocator, counting the bytes currently allocated.
struct CountingAlloc;

static LIVE_HEAP: AtomicUsize = AtomicUsize::new(0);
/// The most live heap bytes since [`reset_peak`].
static PEAK_HEAP: AtomicUsize = AtomicUsize::new(0);

/// Count `bytes` more live heap bytes.
fn grown(bytes: usize) {
    let live = LIVE_HEAP.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK_HEAP.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: every call forwards to `System` with the same layout and pointer;
// the counter is only a side effect.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract for `alloc` is passed on unchanged.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            grown(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract for `dealloc` is passed on unchanged.
        unsafe { System.dealloc(ptr, layout) };
        LIVE_HEAP.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller's contract for `realloc` is passed on unchanged.
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            LIVE_HEAP.fetch_sub(layout.size(), Ordering::Relaxed);
            grown(new_size);
        }
        new
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

fn live_heap() -> u64 {
    u64::try_from(LIVE_HEAP.load(Ordering::Relaxed)).unwrap_or(u64::MAX)
}

/// Forget the peak before now.
fn reset_peak() {
    PEAK_HEAP.store(LIVE_HEAP.load(Ordering::Relaxed), Ordering::Relaxed);
}

fn peak_heap() -> u64 {
    u64::try_from(PEAK_HEAP.load(Ordering::Relaxed)).unwrap_or(u64::MAX)
}

// ---------------------------------------------------------------------------
// A storage provider that counts what the journal asks of the disk.

/// What the journal asked of the disk since the counts were last taken.
#[derive(Clone, Copy, Debug, Default)]
struct Counts {
    /// Writes that return durable (`write_at_durable`: one
    /// `pwritev2(RWF_DSYNC)` on Tokio).
    durable_writes: u64,
    /// `sync_all` and `sync_data` calls on a file.
    fsyncs: u64,
    /// `sync_dir` calls.
    dir_syncs: u64,
    /// Bytes handed to every write call, durable or not.
    bytes_written: u64,
    /// Bytes read.
    bytes_read: u64,
    /// Read calls.
    reads: u64,
}

impl Counts {
    fn since(self, before: Self) -> Self {
        Self {
            durable_writes: self.durable_writes - before.durable_writes,
            fsyncs: self.fsyncs - before.fsyncs,
            dir_syncs: self.dir_syncs - before.dir_syncs,
            bytes_written: self.bytes_written - before.bytes_written,
            bytes_read: self.bytes_read - before.bytes_read,
            reads: self.reads - before.reads,
        }
    }

    /// Every call that waits for the device: a durable write or a sync.
    fn syncs(self) -> u64 {
        self.durable_writes + self.fsyncs + self.dir_syncs
    }
}

#[derive(Clone, Default)]
struct Counter(Rc<Cell<Counts>>);

impl Counter {
    fn get(&self) -> Counts {
        self.0.get()
    }

    fn add(&self, change: impl FnOnce(&mut Counts)) {
        let mut counts = self.0.get();
        change(&mut counts);
        self.0.set(counts);
    }

    fn wrote(&self, bytes: usize) {
        self.add(|c| c.bytes_written += bytes as u64);
    }

    fn read(&self, bytes: usize) {
        self.add(|c| {
            c.bytes_read += bytes as u64;
            c.reads += 1;
        });
    }
}

/// `TokioStorageProvider` with every file call counted.
#[derive(Clone)]
struct Counted {
    inner: TokioStorageProvider,
    counter: Counter,
}

/// A file of [`Counted`].
struct CountedFile {
    inner: <TokioStorageProvider as LocalStorageProvider>::File,
    counter: Counter,
}

impl LocalStorageProvider for Counted {
    type File = CountedFile;

    async fn open(&self, path: &str, options: OpenOptions) -> io::Result<CountedFile> {
        let inner = self.inner.open(path, options).await?;
        Ok(CountedFile {
            inner,
            counter: self.counter.clone(),
        })
    }

    async fn exists(&self, path: &str) -> io::Result<bool> {
        self.inner.exists(path).await
    }

    async fn delete(&self, path: &str) -> io::Result<()> {
        self.inner.delete(path).await
    }

    async fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.inner.rename(from, to).await
    }

    async fn create_dir_all(&self, path: &str) -> io::Result<()> {
        self.inner.create_dir_all(path).await
    }

    async fn list_dir(&self, path: &str) -> io::Result<Vec<String>> {
        self.inner.list_dir(path).await
    }

    async fn sync_dir(&self, path: &str) -> io::Result<()> {
        self.counter.add(|c| c.dir_syncs += 1);
        self.inner.sync_dir(path).await
    }
}

impl LocalStorageFile for CountedFile {
    async fn sync_all(&self) -> io::Result<()> {
        self.counter.add(|c| c.fsyncs += 1);
        self.inner.sync_all().await
    }

    async fn sync_data(&self) -> io::Result<()> {
        self.counter.add(|c| c.fsyncs += 1);
        self.inner.sync_data().await
    }

    fn constraints(&self) -> IoConstraints {
        self.inner.constraints()
    }

    fn is_direct_io(&self) -> bool {
        self.inner.is_direct_io()
    }

    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read_at(offset, buf).await?;
        self.counter.read(read);
        Ok(read)
    }

    async fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write_at(offset, buf).await?;
        self.counter.wrote(written);
        Ok(written)
    }

    async fn write_at_durable(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        self.counter.add(|c| c.durable_writes += 1);
        let written = self.inner.write_at_durable(offset, buf).await?;
        self.counter.wrote(written);
        Ok(written)
    }

    async fn read_at_aligned(
        &self,
        offset: u64,
        buf: AlignedBuf,
    ) -> io::Result<(usize, AlignedBuf)> {
        let (read, buf) = self.inner.read_at_aligned(offset, buf).await?;
        self.counter.read(read);
        Ok((read, buf))
    }

    async fn write_at_aligned(
        &self,
        offset: u64,
        buf: AlignedBuf,
    ) -> io::Result<(usize, AlignedBuf)> {
        let (written, buf) = self.inner.write_at_aligned(offset, buf).await?;
        self.counter.wrote(written);
        Ok((written, buf))
    }

    async fn write_at_durable_aligned(
        &self,
        offset: u64,
        buf: AlignedBuf,
    ) -> io::Result<(usize, AlignedBuf)> {
        self.counter.add(|c| c.durable_writes += 1);
        let (written, buf) = self.inner.write_at_durable_aligned(offset, buf).await?;
        self.counter.wrote(written);
        Ok((written, buf))
    }

    async fn size(&self) -> io::Result<u64> {
        self.inner.size().await
    }

    async fn set_len(&self, size: u64) -> io::Result<()> {
        self.inner.set_len(size).await
    }

    async fn allocate(&self, len: u64) -> io::Result<()> {
        self.inner.allocate(len).await
    }

    async fn drop_cache(&self) -> io::Result<()> {
        self.inner.drop_cache().await
    }
}

// ---------------------------------------------------------------------------

#[derive(Parser, Debug)]
#[command(about = "Measure the moonpool-journal bitcask store on the real filesystem")]
struct Args {
    /// Directory for the journals; it must be on the disk under test.
    #[arg(long, default_value = "target/journal-numbers")]
    path: PathBuf,
    /// Small sizes only: a smoke run that checks the example still works.
    #[arg(long)]
    quick: bool,
}

/// The sizes of one run.
struct Plan {
    commits: u64,
    merge_records: u64,
    merge_file: u64,
    merge_keys: Vec<u64>,
    open_keys: Vec<u64>,
    /// The commits of one small record each, and the calls that each cost of
    /// a stretch is measured over.
    small_commits: u64,
    calls: u64,
}

impl Plan {
    fn of(args: &Args) -> Self {
        if args.quick {
            Self {
                commits: 40,
                merge_records: 1024,
                merge_file: 128 * KIB,
                merge_keys: vec![10_000],
                open_keys: vec![1_000, 10_000],
                small_commits: 200,
                calls: 5,
            }
        } else {
            Self {
                commits: 2_000,
                merge_records: 32 * 1024,
                merge_file: 2 * MIB,
                merge_keys: vec![100_000, 1_000_000],
                open_keys: vec![10_000, 100_000, 1_000_000],
                small_commits: 20_000,
                calls: 1_000,
            }
        }
    }
}

struct Bench {
    root: PathBuf,
    counter: Counter,
    next_id: u128,
}

impl Bench {
    fn provider(&self) -> Counted {
        Counted {
            inner: TokioStorageProvider::new(),
            counter: self.counter.clone(),
        }
    }

    /// A fresh, empty directory under the root, and a new journal id.
    fn fresh(&mut self, name: &str) -> Result<(String, JournalId)> {
        let dir = self.root.join(name);
        remove_if_present(&dir)?;
        self.next_id += 1;
        Ok((
            dir.to_str().ok_or("path is not UTF-8")?.to_string(),
            JournalId(self.next_id),
        ))
    }

    async fn create(
        &mut self,
        name: &str,
        config: JournalConfig,
    ) -> Result<(Journal<Counted>, String, JournalId)> {
        let (dir, id) = self.fresh(name)?;
        let journal = Journal::<_>::create(self.provider(), &dir, id, config, b"meta=0").await?;
        Ok((journal, dir, id))
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    let plan = Plan::of(&args);
    std::fs::create_dir_all(&args.path)?;
    let mut bench = Bench {
        root: args.path.clone(),
        counter: Counter::default(),
        next_id: 0,
    };
    let mut out = String::new();
    writeln!(
        out,
        "# moonpool-journal numbers ({})\n",
        if args.quick { "quick" } else { "full" }
    )?;
    environment(&mut out, &args.path)?;
    commits(&mut out, &mut bench, &plan).await?;
    merges(&mut out, &mut bench, &plan).await?;
    merge_calls(&mut out, &mut bench, &plan).await?;
    opens(&mut out, &mut bench, &plan).await?;
    byte_keys(&mut out, &mut bench, &plan).await?;
    replays(&mut out, &mut bench, &plan).await?;
    stretches(&mut out, &mut bench, &plan).await?;
    print!("{out}");
    remove_if_present(&args.path)?;
    Ok(())
}

fn environment(out: &mut String, path: &Path) -> Result<()> {
    writeln!(out, "## Environment\n")?;
    writeln!(out, "| | |\n|---|---|")?;
    writeln!(
        out,
        "| path | `{}` ({}) |",
        path.display(),
        filesystem_type(path)?.unwrap_or_else(|| "unknown filesystem".into())
    )?;
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    writeln!(out, "| kernel | {} |", kernel.trim())?;
    let cpus = std::thread::available_parallelism().map_or(0, std::num::NonZero::get);
    writeln!(out, "| CPUs | {cpus} |")?;
    writeln!(
        out,
        "| build | {} |\n",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 1. Commits.

/// One batch shape of the commit table.
struct Shape {
    name: &'static str,
    records: u64,
    size: usize,
    set_meta: bool,
    config: JournalConfig,
}

impl Shape {
    /// `records` records of `size` bytes per commit, default files, no
    /// metainfo.
    fn plain(name: &'static str, records: u64, size: usize) -> Self {
        Self {
            name,
            records,
            size,
            set_meta: false,
            config: JournalConfig::default(),
        }
    }
}

async fn commits(out: &mut String, bench: &mut Bench, plan: &Plan) -> Result<()> {
    let shapes = [
        Shape::plain("1 × 128 B", 1, 128),
        Shape::plain("1 × 4 KiB", 1, 4096),
        Shape::plain("64 × 128 B", 64, 128),
        Shape::plain("64 × 4 KiB", 64, 4096),
        Shape {
            name: "1 × 4 KiB + metainfo",
            set_meta: true,
            ..Shape::plain("", 1, 4096)
        },
        Shape {
            name: "1 × 4 KiB, roll every 64 KiB",
            config: JournalConfig {
                max_file_size: 64 * KIB,
                ..JournalConfig::default()
            },
            ..Shape::plain("", 1, 4096)
        },
    ];
    writeln!(out, "## Commits\n")?;
    writeln!(
        out,
        "{} commits per shape, one journal, back to back. Counts are per commit. \
         Write amplification is bytes written over payload bytes.\n",
        plan.commits
    )?;
    writeln!(
        out,
        "| batch | durable writes | fsyncs | dir syncs | bytes written | write amplification | p50 µs | p99 µs | max µs |"
    )?;
    writeln!(out, "|---|---|---|---|---|---|---|---|---|")?;
    for shape in &shapes {
        let (mut journal, _dir, _) = bench.create("commits", shape.config.clone()).await?;
        let payload = vec![0xA5_u8; shape.size];
        let mut histogram = Histogram::<u64>::new_with_bounds(1, 3_600_000_000, 3)?;
        let before = bench.counter.get();
        for commit in 0..plan.commits {
            let mut batch = Batch::new();
            for record in 0..shape.records {
                batch.put(
                    commit * shape.records + record,
                    commit,
                    [0; ID_SIZE],
                    payload.clone(),
                );
            }
            if shape.set_meta {
                batch.set_meta(format!("meta={commit}"));
            }
            let started = Instant::now();
            journal.commit(batch).await?;
            histogram.saturating_record(u64::try_from(started.elapsed().as_micros())?.max(1));
        }
        let counts = bench.counter.get().since(before);
        let payload_bytes = plan.commits * shape.records * shape.size as u64;
        writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            shape.name,
            ratio(counts.durable_writes, plan.commits),
            ratio(counts.fsyncs, plan.commits),
            ratio(counts.dir_syncs, plan.commits),
            ratio(counts.bytes_written, plan.commits),
            ratio(counts.bytes_written, payload_bytes),
            histogram.value_at_quantile(0.50),
            histogram.value_at_quantile(0.99),
            histogram.max(),
        )?;
    }
    writeln!(out)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 2. Merge.

/// The payload bytes of each record of the merge table.
const MERGE_RECORD: u64 = 1024;

/// Records per commit while the merge table's journal is built.
const MERGE_BATCH: u64 = 64;

/// Records of [`MERGE_RECORD`] bytes at positions `0..records`,
/// [`MERGE_BATCH`] per commit, then every position `p` with
/// `p % 10 < dead_tenths` cleared: one tombstone per ten positions.
async fn fragmented(
    bench: &mut Bench,
    config: JournalConfig,
    records: u64,
    dead_tenths: u64,
) -> Result<(Journal<Counted>, String)> {
    let (mut journal, dir, _) = bench.create("merge", config).await?;
    let payload = vec![0x5A_u8; usize::try_from(MERGE_RECORD)?];
    for first in (0..records).step_by(usize::try_from(MERGE_BATCH)?) {
        let mut batch = Batch::new();
        for position in first..first + MERGE_BATCH {
            batch.put(position, position, [0; ID_SIZE], payload.clone());
        }
        journal.commit(batch).await?;
    }
    let mut batch = Batch::new();
    for base in (0..records).step_by(10) {
        batch.clear(base..base + dead_tenths, 1);
    }
    journal.commit(batch).await?;
    Ok((journal, dir))
}

async fn merges(out: &mut String, bench: &mut Bench, plan: &Plan) -> Result<()> {
    writeln!(out, "## Merge\n")?;
    writeln!(
        out,
        "{} records of {} B, {} per commit, files rolling at {} KiB; then the dead \
         positions are cleared (one tombstone per run of dead positions) and \
         `merge` is called, with a budget of one file, until every pair that \
         was sealed before the merge is gone. Write amplification is every \
         byte the merge wrote (entries, hint records, metainfo) over the \
         payload bytes it copied.\n",
        plan.merge_records,
        MERGE_RECORD,
        MERGE_BATCH,
        plan.merge_file / KIB,
    )?;
    writeln!(
        out,
        "| live | pairs merged | calls | payload copied | bytes written | write amplification | syncs | bytes read | read calls | disk before | disk after | time ms |"
    )?;
    writeln!(out, "|---|---|---|---|---|---|---|---|---|---|---|---|")?;
    let config = JournalConfig {
        max_file_size: plan.merge_file,
        ..JournalConfig::default()
    };
    for dead_tenths in [9_u64, 5, 1] {
        let (mut journal, dir) =
            fragmented(bench, config.clone(), plan.merge_records, dead_tenths).await?;
        let pairs = journal.pairs();
        let sealed: Vec<u64> = pairs[..pairs.len() - 1].to_vec();
        let disk_before = dir_bytes(Path::new(&dir))?;
        let before = bench.counter.get();
        let started = Instant::now();
        let mut calls = 0_u64;
        let mut copied = 0_u64;
        while journal.pairs().iter().any(|n| sealed.contains(n)) {
            let merge = journal.merge(plan.merge_file).await?;
            calls += 1;
            copied += u64::from(merge.copied);
            if !merge.damaged.is_empty() || calls > 100_000 {
                return Err(format!("merge stopped: {merge:?}").into());
            }
        }
        let elapsed = started.elapsed();
        let counts = bench.counter.get().since(before);
        // Only what the merge copied: live keys already in the active pair
        // are not rewritten.
        let live_bytes = copied * MERGE_RECORD;
        writeln!(
            out,
            "| {}% | {} | {calls} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            100 - dead_tenths * 10,
            sealed.len(),
            mebibytes(live_bytes),
            mebibytes(counts.bytes_written),
            ratio(counts.bytes_written, live_bytes),
            counts.syncs(),
            mebibytes(counts.bytes_read),
            counts.reads,
            mebibytes(disk_before),
            mebibytes(dir_bytes(Path::new(&dir))?),
            elapsed.as_millis(),
        )?;
    }
    writeln!(out)?;
    Ok(())
}

/// Merge calls timed on each journal of the merge-call table.
const MERGE_CALLS: u64 = 50;

/// The budget of each of those calls.
const MERGE_CALL_BUDGET: u64 = 64 * KIB;

/// What one merge call with a small budget costs as the keydir grows: a
/// journal of N live records of 64 B, 1,024 per commit, files rolling at
/// 2 MiB, then [`MERGE_CALLS`] calls of [`MERGE_CALL_BUDGET`].
async fn merge_calls(out: &mut String, bench: &mut Bench, plan: &Plan) -> Result<()> {
    const RECORD: usize = 64;
    const BATCH: u64 = 1024;
    writeln!(
        out,
        "## Merge calls on a large keydir
"
    )?;
    writeln!(
        out,
        "A journal of N live records of {RECORD} B, {BATCH} per commit, files \
         rolling at 2 MiB, then {MERGE_CALLS} `merge` calls with a budget of \
         {} KiB each: the cost of one call, which copies about the same \
         entries whatever N is.\n",
        MERGE_CALL_BUDGET / KIB,
    )?;
    writeln!(
        out,
        "| keys | pairs | copied per call | µs per call | bytes read per call | read calls per call |"
    )?;
    writeln!(out, "|---|---|---|---|---|---|")?;
    let config = JournalConfig {
        max_file_size: 2 * MIB,
        ..JournalConfig::default()
    };
    let payload = vec![0x3C_u8; RECORD];
    for &keys in &plan.merge_keys {
        let (mut journal, _dir, _) = bench.create("merge-calls", config.clone()).await?;
        for first in (0..keys).step_by(usize::try_from(BATCH)?) {
            let mut batch = Batch::new();
            for position in first..(first + BATCH).min(keys) {
                batch.put(position, position, [0; ID_SIZE], payload.clone());
            }
            journal.commit(batch).await?;
        }
        let pairs = journal.pairs().len();
        let before = bench.counter.get();
        let started = Instant::now();
        let mut copied = 0_u64;
        for _ in 0..MERGE_CALLS {
            let merge = journal.merge(MERGE_CALL_BUDGET).await?;
            copied += u64::from(merge.copied);
            if !merge.damaged.is_empty() {
                return Err(format!("merge stopped: {merge:?}").into());
            }
        }
        let micros = started.elapsed().as_micros() / u128::from(MERGE_CALLS);
        let counts = bench.counter.get().since(before);
        writeln!(
            out,
            "| {keys} | {pairs} | {} | {micros} | {} | {} |",
            copied / MERGE_CALLS,
            mebibytes(counts.bytes_read / MERGE_CALLS),
            ratio(counts.reads, MERGE_CALLS),
        )?;
    }
    writeln!(out)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 3 and 4. Open time and keydir memory.

async fn opens(out: &mut String, bench: &mut Bench, plan: &Plan) -> Result<()> {
    const RECORD: usize = 64;
    const BATCH: u64 = 1024;
    let mut memory = String::new();
    writeln!(out, "## Open\n")?;
    writeln!(
        out,
        "A journal of N records of {RECORD} B, {BATCH} per commit, default files \
         (64 MiB), closed and opened again. The open syncs each file, drops its \
         cached pages, reads every hint record and the last batch's entries.\n"
    )?;
    writeln!(
        out,
        "| keys | data + hint files | pairs | open ms | µs per 1,000 keys | bytes read | read calls |"
    )?;
    writeln!(out, "|---|---|---|---|---|---|---|")?;
    writeln!(memory, "## Keydir memory\n")?;
    writeln!(
        memory,
        "Live heap bytes of the process after the open, minus before it, with \
         the journal held: the keydir and the pair table. The peak is the most \
         that the open held at once.\n"
    )?;
    writeln!(
        memory,
        "| keys | heap held by the open journal | bytes per key | peak during the open |"
    )?;
    writeln!(memory, "|---|---|---|---|")?;
    let payload = vec![0x3C_u8; RECORD];
    for &keys in &plan.open_keys {
        let (mut journal, dir, id) = bench.create("open", JournalConfig::default()).await?;
        for first in (0..keys).step_by(usize::try_from(BATCH)?) {
            let mut batch = Batch::new();
            for position in first..(first + BATCH).min(keys) {
                batch.put(position, position, [0; ID_SIZE], payload.clone());
            }
            journal.commit(batch).await?;
        }
        drop(journal);
        let disk = dir_bytes(Path::new(&dir))?;

        let heap_before = live_heap();
        reset_peak();
        let before = bench.counter.get();
        let started = Instant::now();
        let (journal, _recovery) =
            Journal::<_>::open(bench.provider(), &dir, id, JournalConfig::default())
                .await?
                .ok_or("the journal is gone")?;
        let elapsed = started.elapsed();
        let counts = bench.counter.get().since(before);
        let held = live_heap().saturating_sub(heap_before);
        let peak = peak_heap().saturating_sub(heap_before);
        if journal.positions().count() as u64 != keys {
            return Err("the open lost keys".into());
        }
        let micros = u64::try_from(elapsed.as_micros())?;
        writeln!(
            out,
            "| {keys} | {} | {} | {} | {} | {} | {} |",
            mebibytes(disk),
            journal.pairs().len(),
            elapsed.as_millis(),
            ratio(micros * 1000, keys),
            mebibytes(counts.bytes_read),
            counts.reads,
        )?;
        writeln!(
            memory,
            "| {keys} | {} | {} | {} |",
            mebibytes(held),
            ratio(held, keys),
            mebibytes(peak)
        )?;
        drop(journal);
    }
    writeln!(out)?;
    writeln!(memory)?;
    out.push_str(&memory);
    Ok(())
}

/// The byte key of `position`, `len` bytes: the position in decimal, zero
/// padded to `len`, so byte order is the order of the positions.
fn byte_key(position: u64, len: usize) -> Vec<u8> {
    format!("{position:0len$}").into_bytes()
}

/// Open time and keydir memory for a journal of byte keys, as [`opens`]
/// measures them for `u64` keys: keys of 16 bytes (inline in the hint
/// record) and of 64 bytes (in the batch's key area).
async fn byte_keys(out: &mut String, bench: &mut Bench, plan: &Plan) -> Result<()> {
    const RECORD: usize = 64;
    const BATCH: u64 = 1024;
    let keys = *plan.open_keys.iter().max().ok_or("no key count")?;
    writeln!(
        out,
        "## Byte keys
"
    )?;
    writeln!(
        out,
        "The open table for a journal of {keys} byte keys of {RECORD} B records, \
         {BATCH} per commit: keys of 16 bytes fit in the hint record, keys of \
         64 bytes go to the batch's key area. Heap is measured as for the \
         keydir above.
"
    )?;
    writeln!(
        out,
        "| key bytes | data + hint files | open ms | bytes read | heap held | bytes per key |"
    )?;
    writeln!(out, "|---|---|---|---|---|---|")?;
    let payload = vec![0x3C_u8; RECORD];
    for len in [16_usize, 64] {
        let (dir, id) = bench.fresh("bytes")?;
        let mut journal = Journal::<_, Vec<u8>>::create(
            bench.provider(),
            &dir,
            id,
            JournalConfig::default(),
            b"",
        )
        .await?;
        for first in (0..keys).step_by(usize::try_from(BATCH)?) {
            let mut batch = Batch::new();
            for position in first..(first + BATCH).min(keys) {
                batch.put(
                    byte_key(position, len),
                    position,
                    [0; ID_SIZE],
                    payload.clone(),
                );
            }
            journal.commit(batch).await?;
        }
        drop(journal);
        let disk = dir_bytes(Path::new(&dir))?;
        let heap_before = live_heap();
        let before = bench.counter.get();
        let started = Instant::now();
        let (journal, _recovery) =
            Journal::<_, Vec<u8>>::open(bench.provider(), &dir, id, JournalConfig::default())
                .await?
                .ok_or("the journal is gone")?;
        let elapsed = started.elapsed();
        let counts = bench.counter.get().since(before);
        let held = live_heap().saturating_sub(heap_before);
        if journal.keys().count() as u64 != keys {
            return Err("the open lost keys".into());
        }
        writeln!(
            out,
            "| {len} | {} | {} | {} | {} | {} |",
            mebibytes(disk),
            elapsed.as_millis(),
            mebibytes(counts.bytes_read),
            mebibytes(held),
            ratio(held, keys),
        )?;
        drop(journal);
    }
    writeln!(out)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 5. Replay and scrub.

async fn replays(out: &mut String, bench: &mut Bench, plan: &Plan) -> Result<()> {
    const RECORD: usize = 64;
    const BATCH: u64 = 1024;
    writeln!(out, "## Replay and scrub\n")?;
    writeln!(
        out,
        "A journal of N records of {RECORD} B, {BATCH} per commit, default files \
         (64 MiB), opened again. Then `replay(..)` reads every position, and \
         `scrub` is called with a budget of 1 MiB until it ends a pass. The \
         scrub counts include its syncs and its reads of the metainfo, the \
         file headers and every hint record.\n"
    )?;
    writeln!(
        out,
        "| keys | replay ms | replay bytes read | replay read calls | scrub calls | scrub ms | scrub bytes read | scrub read calls |"
    )?;
    writeln!(out, "|---|---|---|---|---|---|---|---|")?;
    let payload = vec![0x3C_u8; RECORD];
    for &keys in &plan.open_keys {
        let (mut journal, dir, id) = bench.create("replay", JournalConfig::default()).await?;
        for first in (0..keys).step_by(usize::try_from(BATCH)?) {
            let mut batch = Batch::new();
            for position in first..(first + BATCH).min(keys) {
                batch.put(position, position, [0; ID_SIZE], payload.clone());
            }
            journal.commit(batch).await?;
        }
        drop(journal);
        let (mut journal, _recovery) =
            Journal::<_>::open(bench.provider(), &dir, id, JournalConfig::default())
                .await?
                .ok_or("the journal is gone")?;

        let before = bench.counter.get();
        let started = Instant::now();
        let entries = journal.replay(.., u64::MAX).await?.entries;
        let replay_ms = started.elapsed().as_millis();
        let replay = bench.counter.get().since(before);
        if entries.len() as u64 != keys || entries.iter().any(|(_, read)| read.is_err()) {
            return Err("the replay lost keys".into());
        }
        drop(entries);

        let before = bench.counter.get();
        let started = Instant::now();
        let mut calls = 0_u64;
        loop {
            let scrub = journal.scrub(MIB).await?;
            calls += 1;
            if !scrub.damaged.is_empty() {
                return Err(format!("the scrub found damage: {scrub:?}").into());
            }
            if scrub.pass_done {
                break;
            }
        }
        let scrub_ms = started.elapsed().as_millis();
        let scrub = bench.counter.get().since(before);
        writeln!(
            out,
            "| {keys} | {replay_ms} | {} | {} | {calls} | {scrub_ms} | {} | {} |",
            mebibytes(replay.bytes_read),
            replay.reads,
            mebibytes(scrub.bytes_read),
            scrub.reads,
        )?;
    }
    writeln!(out)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 6. Stretches.

/// What one call cost, over many calls.
struct Cost {
    micros: Histogram<u64>,
    counts: Counts,
}

impl Cost {
    fn new() -> Result<Self> {
        Ok(Self {
            micros: Histogram::new(3)?,
            counts: Counts::default(),
        })
    }

    fn add(&mut self, started: Instant, counts: Counts) -> Result<()> {
        self.micros
            .record(u64::try_from(started.elapsed().as_micros())?)?;
        self.counts.reads += counts.reads;
        self.counts.bytes_read += counts.bytes_read;
        Ok(())
    }

    /// The cells of a table: p50 and p99, read calls, bytes read.
    fn cells(&self) -> String {
        let calls = self.micros.len();
        format!(
            "{} | {} | {} | {}",
            self.micros.value_at_quantile(0.5),
            self.micros.value_at_quantile(0.99),
            ratio(self.counts.reads, calls),
            mebibytes(self.counts.bytes_read / calls.max(1)),
        )
    }
}

/// The journal of [`opens`] and one of small commits, each with one place for
/// each key and with stretches of a few sizes.
async fn stretches(out: &mut String, bench: &mut Bench, plan: &Plan) -> Result<()> {
    let keys = *plan.open_keys.iter().max().ok_or("no key count")?;
    writeln!(out, "## Stretches\n")?;
    writeln!(
        out,
        "`JournalConfig::stretch` of 32, 64 and 128 KiB, and one place for each \
         key (`exact_index`), on the same journal opened again. Then {} calls of \
         each kind, one at a time: the read of one old record, a commit that \
         writes one old key again (it cuts an extent), and a commit that raises \
         the floor over the oldest batch.\n",
        plan.calls
    )?;
    for (records, per_commit, size) in [(keys, 1024, 64), (plan.small_commits, 1, 100)] {
        writeln!(
            out,
            "{records} records of {size} B, {per_commit} per commit:\n"
        )?;
        writeln!(
            out,
            "| index | heap held | bytes per key | open ms | old read p50 µs | p99 µs | read calls | bytes read |"
        )?;
        writeln!(out, "|---|---|---|---|---|---|---|---|")?;
        let mut commits = String::from(
            "| index | cut p50 µs | p99 µs | read calls | bytes read | floor p50 µs | p99 µs | read calls | bytes read |\n|---|---|---|---|---|---|---|---|---|\n",
        );
        for stretch in [None, Some(32 * KIB), Some(64 * KIB), Some(128 * KIB)] {
            let shape = (records, per_commit, size);
            let (reads, writes) = stretch_rows(bench, plan, shape, stretch).await?;
            let name = stretch.map_or("one place for each key".into(), mebibytes);
            writeln!(out, "| {name} | {reads} |")?;
            writeln!(commits, "| {name} | {writes} |")?;
        }
        writeln!(out, "\n{commits}")?;
    }
    Ok(())
}

/// The two rows of [`stretches`], for its tables of reads and of commits:
/// `records` of `size` bytes, `per_commit` in each commit, with stretches of `stretch` bytes (`None`: the exact index).
async fn stretch_rows(
    bench: &mut Bench,
    plan: &Plan,
    (records, per_commit, size): (u64, u64, usize),
    stretch: Option<u64>,
) -> Result<(String, String)> {
    let mut config = JournalConfig {
        exact_index: stretch.is_none(),
        ..JournalConfig::default()
    };
    config.stretch = stretch.unwrap_or(config.stretch);
    let payload = vec![0x3C_u8; size];
    let (mut journal, dir, id) = bench.create("stretch", config.clone()).await?;
    for first in (0..records).step_by(usize::try_from(per_commit)?) {
        let mut batch = Batch::new();
        for position in first..(first + per_commit).min(records) {
            batch.put(position, position, [0; ID_SIZE], payload.clone());
        }
        journal.commit(batch).await?;
    }
    drop(journal);

    let heap_before = live_heap();
    let started = Instant::now();
    let (mut journal, _recovery) = Journal::<_>::open(bench.provider(), &dir, id, config)
        .await?
        .ok_or("the journal is gone")?;
    let open_ms = started.elapsed().as_millis();
    let held = live_heap().saturating_sub(heap_before);

    // Old keys in a scattered order. The first half is for the floor, and the
    // last tenth stays out: its writes are the newest, not old.
    let old = |call: u64| records / 2 + call.wrapping_mul(0x9E37_79B1) % (records * 2 / 5);
    let (mut read, mut cut, mut floor) = (Cost::new()?, Cost::new()?, Cost::new()?);
    for call in 0..plan.calls {
        let before = bench.counter.get();
        let started = Instant::now();
        journal.read(old(call)).await?;
        read.add(started, bench.counter.get().since(before))?;
    }
    for call in 0..plan.calls {
        let key = old(plan.calls + call);
        let mut batch = Batch::new();
        batch.put(key, key, [1; ID_SIZE], payload.clone());
        let before = bench.counter.get();
        let started = Instant::now();
        journal.commit(batch).await?;
        cut.add(started, bench.counter.get().since(before))?;
    }
    for call in 1..=plan.calls.min(records / 2 / per_commit) {
        let mut batch = Batch::new();
        batch.truncate_prefix(call * per_commit);
        let before = bench.counter.get();
        let started = Instant::now();
        journal.commit(batch).await?;
        floor.add(started, bench.counter.get().since(before))?;
    }
    let reads = format!(
        "{} | {} | {open_ms} | {}",
        mebibytes(held),
        ratio(held, records),
        read.cells(),
    );
    Ok((reads, format!("{} | {}", cut.cells(), floor.cells())))
}

// ---------------------------------------------------------------------------

/// `a / b` with one decimal.
fn ratio(a: u64, b: u64) -> String {
    if b == 0 {
        return "-".into();
    }
    // Rounded to the nearest tenth.
    let tenths = (u128::from(a) * 20 + u128::from(b)) / (u128::from(b) * 2);
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// Bytes as KiB or MiB with one decimal.
fn mebibytes(bytes: u64) -> String {
    if bytes < MIB {
        format!("{} KiB", ratio(bytes, KIB))
    } else {
        format!("{} MiB", ratio(bytes, MIB))
    }
}

/// The bytes of every file directly in `dir`.
fn dir_bytes(dir: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(dir)? {
        let metadata = entry?.metadata()?;
        if metadata.is_file() {
            total += metadata.len();
        }
    }
    Ok(total)
}

/// The filesystem type of the mount holding `path`, from `/proc/mounts`;
/// `None` off Linux.
fn filesystem_type(path: &Path) -> Result<Option<String>> {
    let path = path.canonicalize()?;
    let Ok(mounts) = std::fs::read_to_string("/proc/mounts") else {
        return Ok(None);
    };
    let mut best: Option<(usize, String)> = None;
    for line in mounts.lines() {
        let mut fields = line.split_whitespace();
        let (Some(_device), Some(mount), Some(kind)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let len = Path::new(mount).components().count();
        if path.starts_with(mount) && best.as_ref().is_none_or(|(longest, _)| len >= *longest) {
            best = Some((len, kind.to_string()));
        }
    }
    Ok(best.map(|(_, kind)| kind))
}

fn remove_if_present(dir: &Path) -> Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

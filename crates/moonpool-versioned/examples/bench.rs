//! A small benchmark of the versioned store on the real filesystem, through
//! `TokioStorageProvider`, under sustained overwrites. It measures; it
//! changes nothing.
//!
//! Each version is one batch of `--batch` puts on keys drawn uniformly from
//! `--keys` keys, with values of `--value` bytes. The horizon follows the
//! last version at a distance of `--window` versions, so the store holds
//! that much history and no more; a commit runs every `--commit-every`
//! versions. Every `--scan-every` versions, a scan of 100 pairs from a random
//! key reads a random version in the oldest tenth of the window.
//!
//! The report gives p50, p99 and max of `apply`, `commit` and the old scan,
//! and the file's size over time: once the window is full, the size must
//! stop growing.
//!
//! Run it in release mode, on the disk under test (the default directory is
//! under `target/`, never `/tmp`, which can be tmpfs):
//!
//! ```text
//! cargo run --release -p moonpool-versioned --example bench -- \
//!     --versions 20000 --keys 20000 --batch 20 --window 2000
//! ```

use std::error::Error;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use moonpool_core::TokioStorageProvider;
use moonpool_versioned::{Batch, Config, StoreId, Version, VersionedStore};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The flags, each `--name value`.
struct Args {
    dir: PathBuf,
    versions: u64,
    keys: u64,
    batch: u64,
    value: usize,
    window: u64,
    commit_every: u64,
    scan_every: u64,
}

impl Args {
    fn parse() -> Result<Self> {
        let mut args = Self {
            dir: PathBuf::from("target/versioned-bench"),
            versions: 20_000,
            keys: 20_000,
            batch: 20,
            value: 100,
            window: 2_000,
            commit_every: 10,
            scan_every: 10,
        };
        let mut it = std::env::args().skip(1);
        while let Some(flag) = it.next() {
            let value = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
            match flag.as_str() {
                "--dir" => args.dir = PathBuf::from(value),
                "--versions" => args.versions = value.parse()?,
                "--keys" => args.keys = value.parse()?,
                "--batch" => args.batch = value.parse()?,
                "--value" => args.value = value.parse()?,
                "--window" => args.window = value.parse()?,
                "--commit-every" => args.commit_every = value.parse()?,
                "--scan-every" => args.scan_every = value.parse()?,
                _ => return Err(format!("unknown flag {flag}").into()),
            }
        }
        Ok(args)
    }
}

/// A fixed pseudo-random stream (splitmix64): the same run every time.
struct Draw(u64);

impl Draw {
    fn next(&mut self, below: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % below
    }
}

fn key(k: u64) -> Vec<u8> {
    format!("key-{k:010}").into_bytes()
}

/// p50, p99 and max of `samples`, in microseconds.
fn summary(name: &str, samples: &mut [Duration]) {
    if samples.is_empty() {
        return;
    }
    samples.sort_unstable();
    // The sample at `per_mille` of the sorted list, rounded down.
    let at = |per_mille: usize| samples[(samples.len() - 1) * per_mille / 1000].as_micros();
    println!(
        "  {name:<8} n={:<7} p50={:>8} us  p99={:>8} us  max={:>8} us",
        samples.len(),
        at(500),
        at(990),
        at(1000)
    );
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse()?;
    if args.dir.exists() {
        std::fs::remove_dir_all(&args.dir)?;
    }
    let dir = args.dir.to_string_lossy().into_owned();
    let provider = TokioStorageProvider::new();
    let mut store =
        VersionedStore::create(provider, &dir, StoreId(0xBE_4C), Config::default()).await?;
    let value = vec![0xAB_u8; args.value];
    let mut draw = Draw(1);
    let (mut apply, mut commit, mut scan) = (Vec::new(), Vec::new(), Vec::new());
    let mut space = Vec::new();
    let every = (args.versions / 10).max(1);
    for version in 1..=args.versions {
        let mut batch = Batch::new();
        for _ in 0..args.batch {
            batch.put(key(draw.next(args.keys)), value.clone());
        }
        let start = Instant::now();
        store.apply(version, &batch).await?;
        apply.push(start.elapsed());
        if version > args.window {
            store.set_horizon(version - args.window)?;
        }
        if version % args.commit_every == 0 {
            let start = Instant::now();
            store.commit().await?;
            commit.push(start.elapsed());
        }
        if version % args.scan_every == 0 {
            let oldest = store.horizon().max(1);
            let tenth = (version - oldest) / 10 + 1;
            let at: Version = oldest + draw.next(tenth);
            let from = key(draw.next(args.keys));
            let start = Instant::now();
            let page = store.scan(from.., at, 100).await?;
            scan.push(start.elapsed());
            std::hint::black_box(page);
        }
        if version % every == 0 {
            let bytes = std::fs::metadata(args.dir.join("versioned"))?.len();
            space.push((version, bytes));
        }
    }
    println!(
        "{} versions, {} puts each on {} keys, values of {} bytes, window {}, commit every {}",
        args.versions, args.batch, args.keys, args.value, args.window, args.commit_every
    );
    summary("apply", &mut apply);
    summary("commit", &mut commit);
    summary("old scan", &mut scan);
    println!("  file size over time:");
    for (version, bytes) in space {
        println!("    version {version:>8}: {:>8} KiB", bytes >> 10);
    }
    std::fs::remove_dir_all(&args.dir)?;
    Ok(())
}

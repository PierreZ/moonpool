//! The versioned store on the real filesystem, through
//! `TokioStorageProvider`: the same store the simulation crashes, run the way
//! production would run it. It checks every answer against a model and
//! panics on the first wrong one.
//!
//! 1. **Write.** Twenty batches overwrite the same keys, one version each;
//!    a commit every five versions makes them durable.
//! 2. **Read history.** `get` and a scan in pages give the state at any
//!    version of the window, not only at a commit.
//! 3. **Restart.** A reopen finds the last committed version; the caller
//!    replays the batches after it from its own log (here, a `Vec`).
//! 4. **Horizon.** The caller moves the horizon: a read below it is refused
//!    with a typed error, never answered with partial data.
//! 5. **Rot.** Every page past the two headers is damaged behind the store's
//!    back. The open reports the damage; it does not guess.
//! 6. **Rebuild.** The caller rebuilds the store with `create_at` from a scan
//!    at one version, and the store answers again.
//!
//! Run with `cargo run -p moonpool-versioned --example history`.

use std::collections::BTreeMap;
use std::error::Error;
use std::os::unix::fs::FileExt;

use moonpool_core::TokioStorageProvider;
use moonpool_versioned::{Batch, Config, OpenError, ReadError, StoreId, Version, VersionedStore};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
type Store = VersionedStore<TokioStorageProvider>;

const ID: StoreId = StoreId(0x0005_70DE);
const KEYS: u64 = 40;
const VERSIONS: Version = 20;

fn config() -> Config {
    Config::default()
}

fn key(k: u64) -> Vec<u8> {
    format!("key-{k:03}").into_bytes()
}

/// The batch of `version`: it overwrites a third of the keys, clears one.
fn batch(version: Version) -> Batch {
    let mut batch = Batch::new();
    for k in (version % 3..KEYS).step_by(3) {
        batch.put(key(k), format!("v{version}-k{k}").into_bytes());
    }
    batch.clear(key(version % KEYS));
    batch
}

/// The state at each version, built the simple way.
fn model() -> BTreeMap<Version, BTreeMap<Vec<u8>, Vec<u8>>> {
    let mut states = BTreeMap::new();
    let mut state = BTreeMap::new();
    for version in 1..=VERSIONS {
        for k in (version % 3..KEYS).step_by(3) {
            state.insert(key(k), format!("v{version}-k{k}").into_bytes());
        }
        state.remove(&key(version % KEYS));
        states.insert(version, state.clone());
    }
    states
}

/// A full scan at `version`, in pages of 7 pairs.
async fn scan_all(store: &mut Store, version: Version) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut out = Vec::new();
    let mut from = Vec::new();
    loop {
        let page = store.scan(from.clone().., version, 7).await?;
        out.extend(page.entries);
        match page.next {
            Some(next) => from = next,
            None => return Ok(out),
        }
    }
}

/// Every version from the horizon to the last one reads as the model.
async fn check(
    store: &mut Store,
    states: &BTreeMap<Version, BTreeMap<Vec<u8>, Vec<u8>>>,
) -> Result<()> {
    for version in store.horizon().max(1)..=store.applied_version() {
        let want = &states[&version];
        let got = scan_all(store, version).await?;
        assert!(
            got.iter().eq(want
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<Vec<_>>()
                .iter()),
            "a scan at version {version} answers the model"
        );
        for k in [0, 7, KEYS - 1] {
            assert_eq!(
                store.get(&key(k), version).await?.as_ref(),
                want.get(&key(k)),
                "get at version {version}"
            );
        }
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let root =
        std::env::temp_dir().join(format!("moonpool-versioned-example-{}", std::process::id()));
    let dir = root.join("kv").to_string_lossy().into_owned();
    let provider = TokioStorageProvider::new();
    let states = model();

    println!("1. write {VERSIONS} versions, commit every 5");
    let mut store = Store::create(provider.clone(), &dir, ID, config()).await?;
    for version in 1..=VERSIONS {
        store.apply(version, &batch(version)).await?;
        if version % 5 == 0 && version < VERSIONS {
            store.commit().await?;
        }
    }
    println!(
        "  applied {}, durable {}",
        store.applied_version(),
        store.durable_version()
    );

    println!("2. read every version of the window");
    check(&mut store, &states).await?;
    println!("  every version from 1 to {VERSIONS} reads as the model");

    println!("3. restart: the open finds the last commit, the caller replays");
    drop(store);
    let (mut store, recovery) = Store::open(provider.clone(), &dir, ID, config())
        .await?
        .ok_or("the store is gone")?;
    println!(
        "  opened: {recovery:?}, replay from {}",
        store.replay_from()
    );
    assert_eq!(recovery.durable_version, 15, "the last commit was at 15");
    for version in recovery.durable_version + 1..=VERSIONS {
        store.apply(version, &batch(version)).await?;
    }
    store.commit().await?;
    check(&mut store, &states).await?;

    println!("4. move the horizon to 12");
    store.set_horizon(12)?;
    match store.get(&key(1), 11).await {
        Err(ReadError::BelowHorizon { version, horizon }) => {
            println!("  version {version} refused: below the horizon {horizon}");
        }
        other => return Err(format!("a read below the horizon answered {other:?}").into()),
    }
    match store.get(&key(1), VERSIONS + 1).await {
        Err(ReadError::NotApplied { version, applied }) => {
            println!("  version {version} refused: the last one applied is {applied}");
        }
        other => return Err(format!("a read past the last version answered {other:?}").into()),
    }
    check(&mut store, &states).await?;
    store.commit().await?;
    // The healthy copy the caller would fetch from a peer.
    let image = scan_all(&mut store, VERSIONS).await?;
    drop(store);

    println!("5. rot every page past the headers");
    let path = root.join("kv").join("versioned");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)?;
    let page = config().page_size as u64;
    let len = file.metadata()?.len();
    for at in (2 * page..len).step_by(usize::try_from(page)?) {
        let mut byte = [0_u8];
        file.read_exact_at(&mut byte, at + 100)?;
        file.write_all_at(&[byte[0] ^ 0xFF], at + 100)?;
    }
    file.sync_all()?;
    match Store::open(provider.clone(), &dir, ID, config()).await {
        Err(OpenError::Damaged(reason)) => println!("  the open reports damage: {reason}"),
        other => return Err(format!("the open of a rotted store gave {other:?}").into()),
    }

    println!("6. rebuild from a scan at version {VERSIONS}");
    std::fs::remove_file(&path)?;
    let mut store = Store::create_at(provider, &dir, ID, config(), VERSIONS, image).await?;
    assert_eq!(store.horizon(), VERSIONS);
    check(&mut store, &states).await?;
    store.check_invariants().await?;
    println!("  the rebuilt store reads as the model at {VERSIONS}");

    std::fs::remove_dir_all(&root)?;
    Ok(())
}

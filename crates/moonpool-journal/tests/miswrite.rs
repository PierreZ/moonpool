//! One wrong write of a metainfo copy: no open after it goes back to an
//! older metainfo.
//!
//! The device reports success for one write and puts the bytes on the other
//! copy, or nowhere, and the page cache holds the bytes that were meant. The metainfo holds the caller's promises (a vote), so
//! the value that a commit or an open gave must be there at the next open,
//! after one fault.

#[path = "support/device.rs"]
#[expect(dead_code, reason = "this test makes no wrong read")]
mod device;

use std::path::{Path, PathBuf};
use std::rc::Rc;

use device::{Cache, Faults, FaultyProvider, Miswrite, Writes};
use moonpool_core::TokioStorageProvider;
use moonpool_journal::{BLOCK, Batch, CommitError, Durable, Journal, JournalConfig, JournalId};

const JOURNAL: JournalId = JournalId(7);

/// The bytes of one copy, and where each copy starts.
const COPY: usize = 2 * BLOCK;
const COPIES: [usize; 2] = [0, 16 * BLOCK];

/// Where the device puts the one wrong write: on a copy, over the end of
/// copy A, or nowhere.
const WRONG: [Miswrite; 4] = [
    Miswrite::At(COPIES[0] as u64),
    Miswrite::At(COPIES[1] as u64),
    Miswrite::At(BLOCK as u64),
    Miswrite::Nowhere,
];

const CACHES: [Cache; 3] = [Cache::Kept, Cache::Dropped, Cache::Coarse];

type Store = Journal<FaultyProvider, u64>;

/// The real file system, with the metainfo write numbered `target` of this
/// provider done wrong.
fn miswriting(target: u64, wrong: Miswrite, cache: Cache) -> FaultyProvider {
    FaultyProvider {
        inner: TokioStorageProvider::new(),
        faults: Faults {
            writes: Some(Writes {
                name: "/meta",
                count: Rc::default(),
                target,
                wrong,
                always: false,
                cache,
                cached: Rc::default(),
            }),
            ..Faults::default()
        },
    }
}

fn sound() -> FaultyProvider {
    FaultyProvider {
        inner: TokioStorageProvider::new(),
        faults: Faults::default(),
    }
}

async fn open(provider: FaultyProvider, dir: &str, case: &str) -> Store {
    let opened = Store::open(provider, dir, JOURNAL, JournalConfig::small()).await;
    let opened = opened.unwrap_or_else(|error| panic!("{case}: refused: {error}"));
    opened.expect("the journal exists").0
}

async fn vote(journal: &mut Store, vote: &str) {
    let mut batch = Batch::new();
    batch.set_meta(vote);
    journal.commit(batch).await.expect("commit");
}

/// A new directory with a journal whose metainfo is "vote=1".
async fn journal_in(root: &Path, name: &str) -> String {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("dir");
    let dir = dir.to_str().expect("UTF-8").to_string();
    let config = JournalConfig::small();
    let created = Store::create(sound(), &dir, JOURNAL, config, b"vote=1").await;
    drop(created.expect("create"));
    dir
}

/// The bytes of the two copies on the disk.
fn copies(dir: &str) -> [Vec<u8>; 2] {
    let file = std::fs::read(Path::new(dir).join("meta")).expect("read");
    COPIES.map(|at| file[at..at + COPY].to_vec())
}

/// Run `test` in an empty directory of its own.
fn in_directory(name: &str, test: impl AsyncFnOnce(PathBuf)) {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("journal-miswrite-{name}-{}", std::process::id()));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    runtime.block_on(test(root.clone()));
    std::fs::remove_dir_all(&root).expect("remove");
}

/// The write of copy B that lands on copy A leaves copy A damaged and the
/// old value, valid, in copy B.
#[test]
fn a_commit_with_one_wrong_write_keeps_its_metainfo() {
    in_directory("commit", async |root| {
        for (target, cache) in CACHES.iter().flat_map(|cache| [(0, *cache), (1, *cache)]) {
            for wrong in WRONG {
                let case = format!("write {target}, {wrong:?}, {cache:?}");
                let dir = journal_in(&root, &case).await;
                let mut journal = open(miswriting(target, wrong, cache), &dir, &case).await;
                vote(&mut journal, "vote=2").await;
                drop(journal);
                let journal = open(sound(), &dir, &case).await;
                assert_eq!(journal.meta(), b"vote=2", "{case}");
            }
        }
    });
}

/// The creation writes both copies at once, and the device loses that write.
#[test]
fn a_creation_with_one_lost_write_leaves_both_copies_whole() {
    in_directory("create", async |root| {
        let whole = journal_in(&root, "whole").await;
        let whole = copies(&whole);
        for cache in CACHES {
            let case = format!("{cache:?}");
            let dir = root.join(&case);
            std::fs::create_dir_all(&dir).expect("dir");
            let dir = dir.to_str().expect("UTF-8");
            let mut provider = miswriting(0, Miswrite::Nowhere, cache);
            provider.faults.writes.as_mut().expect("writes").name = "/meta.tmp";
            let config = JournalConfig::small();
            let created = Store::create(provider, dir, JOURNAL, config, b"vote=1").await;
            drop(created.expect("create"));
            assert!(copies(dir) == whole, "{case}");
        }
    });
}

/// With no fault, the read back costs no write.
#[test]
fn a_commit_on_a_sound_device_writes_each_copy_once() {
    in_directory("sound", async |root| {
        let dir = journal_in(&root, "sound").await;
        let provider = miswriting(u64::MAX, Miswrite::Nowhere, Cache::Kept);
        let writes = provider.faults.writes.clone().expect("writes");
        let mut journal = open(provider, &dir, "sound").await;
        assert_eq!(writes.count.get(), 0);
        vote(&mut journal, "vote=2").await;
        assert_eq!(writes.count.get(), 2);
    });
}

/// A crash cut the update after copy A, so the open writes copy B from it.
/// The caller acts on the value that this open gives.
#[test]
fn an_open_with_one_wrong_write_keeps_the_metainfo_it_gave() {
    in_directory("open", async |root| {
        for (wrong, cache) in WRONG.iter().flat_map(|wrong| CACHES.map(|c| (*wrong, c))) {
            let case = format!("{wrong:?}, {cache:?}");
            let dir = journal_in(&root, &case).await;
            let meta = Path::new(&dir).join("meta");
            let before = std::fs::read(&meta).expect("read");
            let mut journal = open(sound(), &dir, &case).await;
            vote(&mut journal, "vote=2").await;
            drop(journal);
            let mut cut = std::fs::read(&meta).expect("read");
            let copy_b = COPIES[1]..COPIES[1] + COPY;
            cut[copy_b.clone()].copy_from_slice(&before[copy_b]);
            std::fs::write(&meta, cut).expect("write");

            let journal = open(miswriting(0, wrong, cache), &dir, &case).await;
            assert_eq!(journal.meta(), b"vote=2", "{case}");
            drop(journal);
            let journal = open(sound(), &dir, &case).await;
            assert_eq!(journal.meta(), b"vote=2", "{case}");
        }
    });
}

/// The scrub finds one damaged copy, and its own write goes wrong.
#[test]
fn a_scrub_with_one_wrong_write_leaves_both_copies_whole() {
    in_directory("scrub", async |root| {
        for damaged in COPIES {
            for wrong in WRONG {
                let case = format!("copy at {damaged}, {wrong:?}");
                let dir = journal_in(&root, &case).await;
                let meta = Path::new(&dir).join("meta");
                let whole = copies(&dir);
                let mut journal = open(miswriting(0, wrong, Cache::Kept), &dir, &case).await;
                let mut rotted = std::fs::read(&meta).expect("read");
                rotted[damaged + 100] ^= 1;
                std::fs::write(&meta, rotted).expect("write");
                let found = journal.scrub(1 << 20).await.expect("scrub");
                assert!(found.meta_repaired > 0, "{case}: {found:?}");
                drop(journal);
                assert!(copies(&dir) == whole, "{case}");
            }
        }
    });
}

/// A device that keeps no write at all: the commit says so.
#[test]
fn a_device_that_keeps_no_write_fails_the_commit() {
    in_directory("never", async |root| {
        let dir = journal_in(&root, "never").await;
        let mut provider = miswriting(0, Miswrite::Nowhere, Cache::Kept);
        provider.faults.writes.as_mut().expect("writes").always = true;
        let mut journal = open(provider, &dir, "never").await;
        let mut batch = Batch::new();
        batch.set_meta("vote=2");
        let error = journal.commit(batch).await.expect_err("nothing is kept");
        let unknown = matches!(
            error,
            CommitError::Io {
                durable: Durable::Unknown,
                ..
            }
        );
        assert!(unknown, "{error}");
        let mut batch = Batch::new();
        batch.set_meta("vote=3");
        let error = journal.commit(batch).await.expect_err("poisoned");
        assert!(matches!(error, CommitError::Poisoned), "{error}");
        drop(journal);
        let journal = open(sound(), &dir, "never").await;
        assert_eq!(journal.meta(), b"vote=1");
    });
}

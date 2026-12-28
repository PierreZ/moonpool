//! One wrong read over a disk that is whole: the journal reads again before
//! it calls anything damaged.
//!
//! The device answers one read of an open, a replay and a scrub with wrong bytes and
//! reports success, as a misdirected read does. The test does this for every
//! read in turn, with bytes that are garbage and with zeros, the bytes of a
//! place that was never written.

#[path = "support/device.rs"]
#[expect(dead_code, reason = "this test makes no wrong write")]
mod device;

use std::path::Path;
use std::rc::Rc;

use device::{Faults, FaultyProvider, Reads, Wrong};
use moonpool_core::TokioStorageProvider;
use moonpool_journal::{Batch, ID_SIZE, Journal, JournalConfig, JournalId, Recovery};

const JOURNAL: JournalId = JournalId(7);

/// The keys of the journal under test: short ones and long ones.
fn keys() -> Vec<Vec<u8>> {
    (0..12_u8)
        .map(|index| {
            let len = if index % 3 == 0 { 100 } else { 8 };
            let mut key = vec![b'k'; len];
            key[0] = index;
            key
        })
        .collect()
}

fn payload(key: &[u8]) -> Vec<u8> {
    vec![key[0] ^ 0xC3; 3_000 + usize::from(key[0])]
}

/// Fill a journal of several pairs in `dir`, one batch for each key.
async fn fill(dir: &str) {
    let mut journal = Journal::<_, Vec<u8>>::create(
        TokioStorageProvider::new(),
        dir,
        JOURNAL,
        JournalConfig::small(),
        b"meta",
    )
    .await
    .expect("create");
    for key in keys() {
        let mut batch = Batch::new();
        batch.put(key.clone(), 0, [key[0]; ID_SIZE], payload(&key));
        journal.commit(batch).await.expect("commit");
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create the copy");
    for entry in std::fs::read_dir(from).expect("list") {
        let entry = entry.expect("entry");
        std::fs::copy(entry.path(), to.join(entry.file_name())).expect("copy");
    }
}

/// Open the journal in `dir`, read every key and scrub it once, with one
/// wrong read. Returns what the open says and how many reads were made.
async fn open_and_read(dir: &str, target: u64, wrong: Wrong) -> (Recovery<Vec<u8>>, u64) {
    let reads = Reads {
        count: Rc::default(),
        target,
        wrong,
    };
    let provider = FaultyProvider {
        inner: TokioStorageProvider::new(),
        faults: Faults {
            reads: Some(reads.clone()),
            ..Faults::default()
        },
    };
    let case = format!("read {target} gives {wrong:?}");
    let (mut journal, recovery) =
        Journal::<_, Vec<u8>>::open(provider, dir, JOURNAL, JournalConfig::small())
            .await
            .unwrap_or_else(|error| panic!("{case}: refused: {error}"))
            .expect("the journal exists");
    for key in keys() {
        let entry = journal.read(&key).await;
        let entry = entry.unwrap_or_else(|error| panic!("{case}: {error}"));
        assert_eq!(entry.payload, payload(&key), "{case}");
    }
    loop {
        let found = journal.scrub(1 << 20).await;
        let found = found.unwrap_or_else(|error| panic!("{case}: scrub: {error}"));
        assert!(found.damaged.is_empty(), "{case}: {found:?}");
        assert_eq!(found.stale, 0, "{case}: {found:?}");
        if found.pass_done {
            break;
        }
    }
    (recovery, reads.count.get())
}

#[test]
fn one_wrong_read_is_no_damage() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("journal-misread-{}", std::process::id()));
        let whole = root.join("whole");
        std::fs::create_dir_all(&whole).expect("dir");
        fill(whole.to_str().expect("UTF-8")).await;
        let mut total = 1;
        for wrong in [Wrong::Garbage, Wrong::Zeros, Wrong::LastBlock] {
            let mut target = 0;
            while target < total {
                let dir = root.join(format!("{wrong:?}-{target}"));
                copy_dir(&whole, &dir);
                let (recovery, reads) =
                    open_and_read(dir.to_str().expect("UTF-8"), target, wrong).await;
                let case = format!("read {target} gives {wrong:?}: {recovery:?}");
                assert!(recovery.corrupt.is_empty(), "{case}");
                assert_eq!(recovery.headers_damaged, 0, "{case}");
                assert!(!recovery.meta_repaired, "{case}");
                assert_eq!(recovery.last_batch, 12, "{case}");
                total = total.max(reads);
                std::fs::remove_dir_all(&dir).expect("remove the copy");
                target += 1;
            }
        }
        std::fs::remove_dir_all(&root).expect("remove");
        assert!(
            total > 20,
            "the open, the replay and the scrub made {total} reads"
        );
    });
}

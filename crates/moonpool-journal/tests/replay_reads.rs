//! What a replay reads when keys that follow each other lie far apart in the
//! files, as when many writers interleave: each stretch once. And what a
//! commit reads that takes whole extents away: no stretch at all.

#[path = "support/device.rs"]
#[expect(dead_code, reason = "this test makes no wrong write")]
mod device;

use std::path::Path;
use std::rc::Rc;

use device::{Faults, FaultyProvider, Reads, Wrong};
use moonpool_core::TokioStorageProvider;
use moonpool_journal::{Batch, ID_SIZE, Journal, JournalConfig, JournalId};

/// More writers than the journal keeps expanded stretches.
const WRITERS: u64 = 32;
const EACH: u64 = 256;

#[test]
fn a_replay_of_interleaved_writers_reads_each_stretch_once() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("journal-replay-reads-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("dir");
        let reads = Reads {
            count: Rc::default(),
            target: u64::MAX,
            wrong: Wrong::Zeros,
        };
        let provider = FaultyProvider {
            inner: TokioStorageProvider::new(),
            faults: Faults {
                reads: Some(reads.clone()),
                writes: None,
            },
        };
        let config = JournalConfig {
            stretch: 4096,
            ..JournalConfig::default()
        };
        let dir = root.join("journal");
        let dir = dir.to_str().expect("UTF-8");
        let mut journal = Journal::<_, u64>::create(provider, dir, JournalId(7), config, b"")
            .await
            .expect("create");
        // Each writer fills a part of its own, one key in turn: key by key,
        // the next key is `EACH` writes further in the files.
        for writer in 0..EACH / 16 {
            for turn in 0..WRITERS {
                let mut batch = Batch::new();
                for at in 0..16 {
                    let key = (writer * 16 + at) * WRITERS + turn;
                    batch.put(key, 0, [0; ID_SIZE], vec![1; 64]);
                }
                journal.commit(batch).await.expect("commit");
            }
        }
        let batches = WRITERS * EACH / 16;
        for limit in [u64::MAX, 64 << 10] {
            let before = reads.count.get();
            let (mut keys, mut parts, mut from) = (0, 0, Some(0));
            while let Some(first) = from {
                let part = journal.replay(first.., limit).await.expect("replay");
                assert!(part.entries.iter().all(|(_, entry)| entry.is_ok()));
                keys += part.entries.len() as u64;
                parts += 1;
                from = part.next;
            }
            assert_eq!(keys, WRITERS * EACH);
            let made = reads.count.get() - before;
            // One for each batch, and the stretches at a border, which two
            // parts of the replay share: one of each writer.
            let most = batches + parts * WRITERS;
            assert!(
                made <= most,
                "limit {limit}: {made} reads of {batches} batches, {parts} parts"
            );
        }
        std::fs::remove_dir_all(&root).expect("remove");
    });
}

/// The reads of one commit that raises the floor, and of one that clears,
/// each over whole extents. With `exact`, one place for each key.
async fn reads_of_whole_extents(root: &Path, exact: bool) -> [u64; 2] {
    let reads = Reads {
        count: Rc::default(),
        target: u64::MAX,
        wrong: Wrong::Zeros,
    };
    let provider = FaultyProvider {
        inner: TokioStorageProvider::new(),
        faults: Faults {
            reads: Some(reads.clone()),
            writes: None,
        },
    };
    let config = JournalConfig {
        stretch: 4096,
        exact_index: exact,
        ..JournalConfig::default()
    };
    let dir = root.join(format!("exact-{exact}"));
    let dir = dir.to_str().expect("UTF-8");
    let mut journal = Journal::<_, u64>::create(provider, dir, JournalId(8), config, b"")
        .await
        .expect("create");
    // A batch takes one block, so each one is a stretch and an extent.
    for first in (0..256).step_by(16) {
        let mut batch = Batch::new();
        for key in first..first + 16 {
            batch.put(key, 0, [0; ID_SIZE], vec![1; 64]);
        }
        journal.commit(batch).await.expect("commit");
    }
    let mut floor = Batch::new();
    floor.truncate_prefix(64);
    let mut clear = Batch::new();
    clear.clear(128..192, 0);
    let mut made = [0; 2];
    for (made, batch) in made.iter_mut().zip([floor, clear]) {
        let before = reads.count.get();
        journal.commit(batch).await.expect("commit");
        *made = reads.count.get() - before;
    }
    assert_eq!(journal.positions().count(), 128);
    made
}

#[test]
fn a_commit_that_takes_whole_extents_reads_no_stretch() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("journal-whole-extents-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("dir");
        let sparse = reads_of_whole_extents(&root, false).await;
        let exact = reads_of_whole_extents(&root, true).await;
        // A commit that raises the floor reads its metainfo back.
        assert_eq!(sparse, exact);
        assert_eq!(sparse[1], 0, "a clear");
        std::fs::remove_dir_all(&root).expect("remove");
    });
}

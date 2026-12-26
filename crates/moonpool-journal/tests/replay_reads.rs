//! What a replay reads when keys that follow each other lie far apart in the
//! files, as when many writers interleave: each stretch once.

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
            // One of the hint records and one of the entries for each batch,
            // and some that two parts of the replay share.
            let most = 4 * batches + 4 * parts * WRITERS;
            assert!(
                made <= most,
                "limit {limit}: {made} reads of {batches} batches, {parts} parts"
            );
        }
        std::fs::remove_dir_all(&root).expect("remove");
    });
}

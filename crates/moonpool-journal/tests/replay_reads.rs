//! What a replay reads when keys that follow each other lie far apart in the
//! files, as when many writers interleave: each stretch once. What it reads when
//! each key was written alone, also beside another family of keys: many stretches
//! with each read. And what a commit reads that takes whole extents away: no
//! stretch at all. And what one step of a scrub reads: no more in a journal of
//! many files.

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

/// A disk that counts its reads.
fn counted() -> (Reads, FaultyProvider) {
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
    (reads, provider)
}

#[test]
fn a_replay_of_interleaved_writers_reads_each_stretch_once() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("journal-replay-reads-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("dir");
        let (reads, provider) = counted();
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

/// The number of the first read of a replay of keys that were written one by
/// one, and how many reads it makes. The read number `target` comes back wrong.
async fn reads_of_one_by_one(root: &Path, target: u64) -> [u64; 2] {
    let (mut reads, mut provider) = counted();
    reads.target = target;
    provider.faults.reads = Some(reads.clone());
    let dir = root.join(format!("wrong-{target}"));
    let dir = dir.to_str().expect("UTF-8");
    let config = JournalConfig::default();
    let mut journal = Journal::<_, u64>::create(provider, dir, JournalId(9), config, b"")
        .await
        .expect("create");
    // Each batch takes one block of each file: a stretch holds eight.
    for key in 0..ONE_BY_ONE {
        let mut batch = Batch::new();
        batch.put(key, 0, [0; ID_SIZE], key.to_le_bytes().to_vec());
        journal.commit(batch).await.expect("commit");
    }
    let before = reads.count.get();
    let all = journal.replay(.., u64::MAX).await.expect("replay");
    let values = all.entries.into_iter().map(|(key, entry)| {
        let entry = entry.expect("intact");
        (key, entry.payload)
    });
    assert!(values.eq((0..ONE_BY_ONE).map(|key| (key, key.to_le_bytes().to_vec()))));
    [before, reads.count.get() - before]
}

/// The keys of [`reads_of_one_by_one`].
const ONE_BY_ONE: u64 = 256;

/// A disk that does one hundred operations each second gives a page of old
/// records in time only when their count does not follow the count of keys: not
/// on a disk that reads well, and not when one read comes back wrong.
#[test]
fn a_replay_of_keys_written_one_by_one_reads_many_stretches_at_once() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("journal-one-by-one-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("dir");
        let [before, clean] = reads_of_one_by_one(&root, u64::MAX).await;
        // The hint records of 32 stretches in one run, and the entries in one.
        assert!(clean <= 3, "{clean} reads of {ONE_BY_ONE} keys");
        for target in before..before + clean {
            let [_, made] = reads_of_one_by_one(&root, target).await;
            let at = target - before;
            assert_eq!(made, clean + 1, "read {at} of {clean} came back wrong");
        }
        std::fs::remove_dir_all(&root).expect("remove");
    });
}

/// A log that writes two families of keys in turn puts the hint records of one
/// a block apart. A replay of one family reads through the blocks of the other
/// one: a disk that does one hundred operations each second gives no call for
/// each block in time.
#[test]
fn a_replay_of_one_of_two_families_reads_many_stretches_at_once() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("journal-two-families-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("dir");
        let (reads, provider) = counted();
        // Each batch takes one block of each file, and is a stretch.
        let config = JournalConfig {
            stretch: 4096,
            ..JournalConfig::default()
        };
        let dir = root.join("journal");
        let dir = dir.to_str().expect("UTF-8");
        let mut journal = Journal::<_, u64>::create(provider, dir, JournalId(13), config, b"")
            .await
            .expect("create");
        let other = 1 << 32;
        for at in 0..ONE_BY_ONE {
            for key in [at, other + at] {
                let mut batch = Batch::new();
                batch.put(key, 0, [0; ID_SIZE], key.to_le_bytes().to_vec());
                journal.commit(batch).await.expect("commit");
            }
        }
        for family in [0, other] {
            let before = reads.count.get();
            let keys = family..family + ONE_BY_ONE;
            let all = journal
                .replay(keys.clone(), u64::MAX)
                .await
                .expect("replay");
            let made = reads.count.get() - before;
            let values = all
                .entries
                .into_iter()
                .map(|(key, entry)| (key, entry.expect("intact").payload));
            assert!(values.eq(keys.map(|key| (key, key.to_le_bytes().to_vec()))));
            // The hint records in two runs, and the entries in three.
            assert!(made <= 5, "{made} reads of {ONE_BY_ONE} keys");
        }
        std::fs::remove_dir_all(&root).expect("remove");
    });
}

/// The number of the first read of a merge of keys of 100 bytes, too long for
/// their hint records, and how many reads it makes. The last block of the read
/// number `target` comes back wrong.
async fn reads_of_long_keys(root: &Path, target: u64) -> [u64; 2] {
    let (mut reads, mut provider) = counted();
    reads.target = target;
    reads.wrong = Wrong::LastBlock;
    provider.faults.reads = Some(reads.clone());
    let dir = root.join(format!("wrong-{target}"));
    let dir = dir.to_str().expect("UTF-8");
    let (id, config) = (JournalId(12), JournalConfig::default());
    let made = provider.clone();
    let mut journal = Journal::<_, Vec<u8>>::create(made, dir, id, config.clone(), b"")
        .await
        .expect("create");
    let mut batch = Batch::new();
    for key in 0..100 {
        batch.put(vec![key; 100], 0, [0; ID_SIZE], vec![key; 8]);
    }
    journal.commit(batch).await.expect("commit");
    drop(journal);
    // The open ends the pair, so the merge takes it.
    let (mut journal, _) = Journal::<_, Vec<u8>>::open(provider, dir, id, config)
        .await
        .expect("open")
        .expect("a journal is there");
    let before = reads.count.get();
    let merged = journal.merge(u64::MAX).await.expect("merge");
    let made = reads.count.get() - before;
    assert_eq!(merged.copied, 100);
    for key in 0..100 {
        let entry = journal.read(vec![key; 100]).await.expect("live");
        assert_eq!(entry.payload, vec![key; 8]);
    }
    [before, made]
}

/// A long key lies beside the hint records. One wrong block of them names many
/// entries, and does not cost a read for each.
#[test]
fn a_merge_of_long_keys_reads_a_wrong_block_once_more() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("journal-long-keys-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("dir");
        let [before, clean] = reads_of_long_keys(&root, u64::MAX).await;
        for target in before..before + clean {
            let [_, made] = reads_of_long_keys(&root, target).await;
            let at = target - before;
            assert!(made <= clean + 1, "read {at} of {clean}: {made} reads");
        }
        std::fs::remove_dir_all(&root).expect("remove");
    });
}

/// The owner of the journal does nothing else while one step of a scrub runs, so
/// the reads of a step do not follow the count of the files.
#[test]
fn a_step_of_a_scrub_reads_no_more_in_a_journal_of_many_files() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("journal-scrub-reads-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("dir");
        let (reads, provider) = counted();
        let dir = root.join("journal");
        let dir = dir.to_str().expect("UTF-8");
        let config = JournalConfig::small();
        let mut journal = Journal::<_, u64>::create(provider, dir, JournalId(11), config, b"")
            .await
            .expect("create");
        for key in 0..256 {
            let mut batch = Batch::new();
            batch.put(key, 0, [0; ID_SIZE], vec![1; 3_000]);
            journal.commit(batch).await.expect("commit");
        }
        let files = journal.pairs().len();
        assert!(files >= 16, "{files} pairs");
        let (mut steps, mut most, mut done) = (0, 0, false);
        while !done {
            let before = reads.count.get();
            let step = journal.scrub(0).await.expect("scrub");
            done = step.pass_done;
            most = most.max(reads.count.get() - before);
            steps += 1;
        }
        assert!(steps >= 256, "{steps} steps: each one checks one batch");
        // The metainfo, the reserve, the headers of one pair and one batch.
        assert!(most <= 8, "{most} reads in a step, {files} pairs");
        std::fs::remove_dir_all(&root).expect("remove");
    });
}

/// The reads of one commit that raises the floor, and of one that clears,
/// each over whole extents. With `exact`, one place for each key.
async fn reads_of_whole_extents(root: &Path, exact: bool) -> [u64; 2] {
    let (reads, provider) = counted();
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

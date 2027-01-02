//! A block that does not read for some reads of a scrub, with a wrong byte in
//! the padding of an entry. The zeros that stand for the block that does not
//! read are not the zeros that the commit wrote, so the scrub still counts the
//! damage: when the first read of the padding fails and the entry reads again,
//! and when the first read shows the wrong byte and the read that checks it
//! again fails.

#[path = "support/device.rs"]
#[expect(dead_code, reason = "this test makes no wrong write")]
mod device;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use device::{BadBlock, Faults, FaultyProvider, Reads, Wrong};
use moonpool_core::TokioStorageProvider;
use moonpool_journal::{BLOCK, Batch, ID_SIZE, Journal, JournalConfig, JournalId};

const JOURNAL: JournalId = JournalId(7);

/// Fill a journal in `dir` with one small entry in each batch, so that the
/// rest of each block of the data file is padding.
async fn fill(dir: &str) {
    let mut journal = Journal::<_, u64>::create(
        TokioStorageProvider::new(),
        dir,
        JOURNAL,
        JournalConfig::small(),
        b"",
    )
    .await
    .expect("create");
    for key in 1..=6_u64 {
        let mut batch = Batch::new();
        batch.put(key, 0, [1; ID_SIZE], vec![7; 100]);
        journal.commit(batch).await.expect("commit");
    }
}

/// The data file of the journal in `dir`.
fn data_file(dir: &Path) -> PathBuf {
    let mut data = std::fs::read_dir(dir)
        .expect("list")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "data"));
    let first = data.next().expect("a data file");
    assert!(data.next().is_none(), "one pair");
    first
}

/// Set the last byte of the padding of the third batch, and return the
/// number of its block.
fn damage_padding(dir: &Path) -> u64 {
    let path = data_file(dir);
    let mut bytes = std::fs::read(&path).expect("read");
    let mut batches = bytes
        .chunks(BLOCK)
        .enumerate()
        .skip(1)
        .filter(|(_, block)| block.iter().any(|byte| *byte != 0))
        .map(|(number, _)| number);
    let number = batches.nth(2).expect("a third batch");
    let last = (number + 1) * BLOCK - 1;
    assert_eq!(bytes[last], 0, "padding");
    bytes[last] = 1;
    std::fs::write(&path, bytes).expect("write");
    u64::try_from(number).expect("a block number")
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create the copy");
    for entry in std::fs::read_dir(from).expect("list") {
        let entry = entry.expect("entry");
        std::fs::copy(entry.path(), to.join(entry.file_name())).expect("copy");
    }
}

/// Open the journal in `dir` and scrub it once, with data block `block` bad
/// for the reads `bad`. Returns whether the pass found damage, and how many
/// reads were made.
async fn scrub_once(dir: &str, block: u64, bad: std::ops::Range<u64>) -> (bool, u64) {
    let reads = Reads {
        count: Rc::default(),
        target: u64::MAX,
        wrong: Wrong::Zeros,
    };
    let provider = FaultyProvider {
        inner: TokioStorageProvider::new(),
        faults: Faults {
            reads: Some(reads.clone()),
            bad: Some(BadBlock {
                name: ".data",
                block: Rc::new(Cell::new(block)),
                from: bad.start,
                until: bad.end,
            }),
            ..Faults::default()
        },
    };
    let case = format!("block {block} bad for reads {bad:?}");
    let (mut journal, _) = Journal::<_, u64>::open(provider, dir, JOURNAL, JournalConfig::small())
        .await
        .unwrap_or_else(|error| panic!("{case}: refused: {error}"))
        .expect("the journal exists");
    let mut found_damage = false;
    loop {
        let found = journal.scrub(1 << 20).await;
        let found = found.unwrap_or_else(|error| panic!("{case}: scrub: {error}"));
        found_damage |= found.stale > 0 || !found.damaged.is_empty();
        if found.pass_done {
            break;
        }
    }
    (found_damage, reads.count.get())
}

#[test]
fn a_padding_that_stops_reading_stays_damaged() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("journal-bad-padding-{}", std::process::id()));
        let whole = root.join("whole");
        std::fs::create_dir_all(&whole).expect("dir");
        fill(whole.to_str().expect("UTF-8")).await;
        let block = damage_padding(&whole);
        let mut total = 1;
        let mut from = 0;
        while from <= total {
            // Bad for good, and bad for one read and its retry in halves.
            for until in [u64::MAX, from + 2] {
                let dir = root.join(format!("from-{from}-{until}"));
                copy_dir(&whole, &dir);
                let bad = from..until;
                let (found, reads) = scrub_once(dir.to_str().expect("UTF-8"), block, bad).await;
                assert!(
                    found,
                    "block {block} bad for reads {from}..{until}: no damage found"
                );
                total = total.max(reads);
                std::fs::remove_dir_all(&dir).expect("remove the copy");
            }
            from += 1;
        }
        std::fs::remove_dir_all(&root).expect("remove");
    });
}

//! The journal page's scenario (`src/journal.rs`), for many seeds: each act
//! ends as the page says, on the real `moonpool-journal`. The recorded run
//! of the page, `website/site/src/runs/journal.json`, is written here, never
//! by hand: the first seed whose run tells the story of the page.

use std::fs;
use std::path::PathBuf;

use moonpool_wasm_demo::journal::{JournalRun, JournalRunConfig, journal, journal_json};

/// The seeds that every check runs.
const SEEDS: u64 = 64;

fn play(seed: u64) -> JournalRun {
    journal(&JournalRunConfig { seed })
}

#[test]
fn every_act_ends_as_the_page_says() {
    for seed in 1..=SEEDS {
        let r = play(seed);
        // Bitcask: several pairs, overwrites leave dead entries, the
        // keydir points at one entry per live position.
        assert!(
            r.before.files.iter().filter(|f| f.kind == "data").count() >= 2,
            "seed {seed}: one pair"
        );
        assert!(
            r.writes.len() > r.before.keydir.len(),
            "seed {seed}: no dead entry"
        );
        // Merge: the oldest pairs go, every live position stays.
        assert!(
            r.merge.pairs_removed >= 1,
            "seed {seed}: the merge deleted nothing"
        );
        let live = |s: &moonpool_wasm_demo::journal::Snapshot| {
            s.keydir
                .iter()
                .map(|w| (w.position, w.version))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            live(&r.before),
            live(&r.merge.after),
            "seed {seed}: the merge changed the data"
        );
        // Crash: whole or absent, never half; an acknowledged batch is whole.
        assert!(
            r.crash.open_error.is_none(),
            "seed {seed}: {:?}",
            r.crash.open_error
        );
        assert!(
            matches!(r.crash.verdict.as_str(), "whole" | "absent"),
            "seed {seed}: {}",
            r.crash.verdict
        );
        assert!(
            !r.crash.acknowledged || r.crash.verdict == "whole",
            "seed {seed}: an acknowledged batch is gone"
        );
        // Rot: the read names the position and its version and marks it
        // corrupt, so the scrub does not report it again; written again, it
        // reads back.
        assert!(r.rot.named, "seed {seed}: {}", r.rot.read);
        assert!(
            r.rot.others_read,
            "seed {seed}: another entry did not read back"
        );
        assert_eq!(
            r.rot.after_read, "corrupt",
            "seed {seed}: the read did not mark the rot"
        );
        assert!(
            !r.rot.scrub_damaged.contains(&r.rot.position),
            "seed {seed}: the scrub reported a damage the read had found"
        );
        assert!(r.rot.repaired, "seed {seed}: the entry did not read back");
        // Twins: the hint record and the metainfo come back.
        assert_eq!(
            r.twins.rebuilt, 1,
            "seed {seed}: the hint record was not rebuilt"
        );
        assert!(
            r.twins.meta_repaired,
            "seed {seed}: the metainfo was not repaired"
        );
        assert!(
            r.twins.all_read,
            "seed {seed}: a position did not read back"
        );
    }
}

/// The story of the page: the merge deletes two pairs or more, the crash
/// cuts a commit after two disk events or more, before it returns, and the
/// open drops the batch, the rot
/// has three batches after it, and the scrub writes the rebuilt hint record
/// back.
fn tells_the_story(r: &JournalRun) -> bool {
    r.merge.pairs_removed >= 2
        && !r.crash.acknowledged
        && r.crash.verdict == "absent"
        && r.crash.events >= 2
        && r.rot.later_batches >= 3
        && r.twins.scrub_hints_repaired == 1
}

#[test]
fn the_page_run_is_recorded() {
    let seed = (1..1000)
        .find(|&s| tells_the_story(&play(s)))
        .expect("in 1000 seeds, one tells the story of the page");
    let fresh = format!("{}\n", journal_json(&format!(r#"{{"seed": {seed}}}"#)));
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../website/site/src/runs/journal.json");
    if fs::read_to_string(&path).unwrap_or_default() != fresh {
        fs::write(&path, &fresh).expect("write the recorded run of the journal page");
        panic!(
            "stale recorded run, now written again (commit it): {}",
            path.display()
        );
    }
}

#[test]
fn one_seed_gives_the_same_bytes() {
    assert_eq!(
        journal_json(r#"{"seed": 5}"#),
        journal_json(r#"{"seed": 5}"#)
    );
    assert!(journal_json(r#"{"seed": "x"}"#).contains("error"));
}

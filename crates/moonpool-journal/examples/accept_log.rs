//! A Paxos acceptor's durable state on the real filesystem, through
//! `TokioStorageProvider`: the same journal the simulation example crashes,
//! run the way production would run it.
//!
//! 1. **Write.** The acceptor stores each accept at its Paxos slot (the
//!    journal's position) with the ballot as its identity, in whatever order
//!    accepts arrive: a lagging acceptor fills old slots while new ones come
//!    in, and a higher ballot re-accepts a slot in place. Its promise is the
//!    journal's metainfo.
//! 2. **Restart.** Reopening runs the recovery scan; the acceptor replays
//!    every slot and rebuilds its state.
//! 3. **Rot.** One acknowledged accept is damaged on disk, behind the
//!    journal's back. Reading it does not return wrong bytes and does not
//!    truncate: it reports the slot damaged, with the ballot its persist
//!    record kept far from the entry, so the acceptor knows exactly what to
//!    fetch from a peer.
//! 4. **Repair.** The acceptor writes the peer's copy at the same slot, and
//!    a reopen comes back clean.
//! 5. **Compact.** Slots below 7 are chosen and applied, so the acceptor
//!    raises the floor past them. Every open started a new file pair, as in
//!    bitcask; `merge` copies the live slots of the old pairs into the
//!    active one and deletes the old pairs, until the pairs that were old
//!    at the start are gone.
//! 6. **Scrub.** A hint record rots behind the journal's back while it runs.
//!    Nothing reads it until the next open, when its entry may have rotted
//!    too. `scrub` reads the whole journal back from the device and rebuilds
//!    the hint from its intact entry, so the next open finds nothing to
//!    repair.
//!
//! Run with `cargo run -p moonpool-journal --example accept_log`.

use std::error::Error;
use std::os::unix::fs::FileExt;

use moonpool_core::TokioStorageProvider;
use moonpool_journal::{Batch, ID_SIZE, Id, Journal, JournalConfig, JournalId, ReadError, Region};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const ACCEPTOR: JournalId = JournalId(0xACCE_9708);

fn ballot_id(ballot: u64) -> Id {
    let mut id = [0; ID_SIZE];
    id[..8].copy_from_slice(&ballot.to_le_bytes());
    id
}

fn ballot_of(id: &Id) -> u64 {
    u64::from_le_bytes(id[..8].try_into().expect("eight bytes"))
}

fn config() -> JournalConfig {
    JournalConfig::default()
}

async fn open(dir: &str) -> Result<Journal<TokioStorageProvider>> {
    let provider = TokioStorageProvider::new();
    match Journal::<_>::open(provider.clone(), dir, ACCEPTOR, config()).await? {
        Some((journal, recovery)) => {
            println!("  opened: {recovery:?}");
            Ok(journal)
        }
        None => Ok(Journal::<_>::create(provider, dir, ACCEPTOR, config(), b"promise=0").await?),
    }
}

/// Flip the last byte of `region` on disk, behind the journal's back.
fn rot(region: &Region) -> Result<()> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&region.path)?;
    let at = region.bytes.end - 1;
    let mut byte = [0_u8];
    file.read_exact_at(&mut byte, at)?;
    file.write_all_at(&[byte[0] ^ 0xFF], at)?;
    file.sync_all()?;
    Ok(())
}

/// Every slot and what it holds, as the acceptor rebuilds its state.
/// Returns the damaged slots with the ballots their records kept.
async fn replay(journal: &mut Journal<TokioStorageProvider>) -> Result<Vec<(u64, u64)>> {
    let mut damaged = Vec::new();
    for (slot, read) in journal.replay(.., u64::MAX).await?.entries {
        match read {
            Ok(entry) => println!(
                "  slot {slot}: ballot {} value {:?}",
                ballot_of(&entry.id),
                String::from_utf8_lossy(&entry.payload)
            ),
            Err(ReadError::Damaged { id, .. }) => {
                println!(
                    "  slot {slot}: DAMAGED, accepted at ballot {}: fetch it from a peer",
                    ballot_of(&id)
                );
                damaged.push((slot, ballot_of(&id)));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(damaged)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let root =
        std::env::temp_dir().join(format!("moonpool-journal-example-{}", std::process::id()));
    let dir = root.join("acceptor");
    let dir = dir
        .to_str()
        .ok_or("temporary path is not UTF-8")?
        .to_string();

    println!("1. write: accepts in arrival order, a promise in the metainfo");
    let mut journal = open(&dir).await?;
    let mut batch = Batch::new();
    batch
        .put(7, 7, ballot_id(3), "set x=7")
        .put(9, 9, ballot_id(3), "set y=9")
        .set_meta("promise=3");
    journal.commit(batch).await?;
    // A lagging acceptor catches up on older slots, and a new leader
    // re-accepts slot 9 at a higher ballot.
    let mut batch = Batch::new();
    batch
        .put(4, 4, ballot_id(2), "set w=4")
        .put(9, 9, ballot_id(5), "set y=10")
        .set_meta("promise=5");
    journal.commit(batch).await?;
    drop(journal);

    println!("2. restart and replay");
    let mut journal = open(&dir).await?;
    println!("  promise: {}", String::from_utf8_lossy(journal.meta()));
    assert_eq!(journal.meta(), b"promise=5");
    assert!(
        replay(&mut journal).await?.is_empty(),
        "every accept reads back"
    );
    let slots: Vec<u64> = journal.positions().map(|(slot, _)| slot).collect();
    assert_eq!(slots, [4, 7, 9]);

    println!("3. rot: slot 7's bytes are damaged on disk");
    let layout = journal.layout(7).await?.ok_or("slot 7 is live")?;
    drop(journal);
    rot(&layout.entry)?;
    let mut journal = open(&dir).await?;
    let damaged = replay(&mut journal).await?;
    assert_eq!(damaged, [(7, 3)], "slot 7 is damaged, its ballot known");

    println!("4. repair from a peer, then reopen");
    let mut batch = Batch::new();
    batch.put(7, 7, ballot_id(3), "set x=7");
    journal.commit(batch).await?;
    drop(journal);
    let mut journal = open(&dir).await?;
    assert!(replay(&mut journal).await?.is_empty(), "repaired");

    println!("5. compact: raise the floor past the applied slots, then merge");
    let mut batch = Batch::new();
    batch.truncate_prefix(7);
    journal.commit(batch).await?;
    println!("  pairs before: {:?}", journal.pairs());
    // Not until `merge.done`: live data larger than one pair is never in
    // the active pair alone, and that loop would copy it for ever.
    let active = *journal.pairs().last().ok_or("an active pair")?;
    while journal.pairs()[0] < active {
        let merge = journal.merge(1 << 20).await?;
        println!(
            "  merge: copied {} slots ({} bytes), removed {} pairs",
            merge.copied, merge.bytes, merge.pairs_removed
        );
        assert!(merge.damaged.is_empty(), "nothing is damaged");
    }
    println!("  pairs after: {:?}", journal.pairs());
    assert_eq!(journal.pairs().len(), 1, "only the active pair is left");
    let slots: Vec<u64> = journal.positions().map(|(slot, _)| slot).collect();
    assert_eq!(slots, [7, 9], "slot 4 is below the floor");
    // One more accept, so the merged slots are not the newest batch.
    let mut batch = Batch::new();
    batch.put(11, 11, ballot_id(5), "set z=11");
    journal.commit(batch).await?;

    println!("6. scrub: a hint record rots while the journal runs");
    let layout = journal.layout(9).await?.ok_or("slot 9 is live")?;
    rot(&layout.record)?;
    let mut repaired = 0;
    loop {
        let scrub = journal.scrub(1 << 20).await?;
        println!(
            "  scrub: {} batches, {} bytes read, {} hints rebuilt",
            scrub.batches, scrub.bytes_read, scrub.hints_repaired
        );
        assert!(scrub.damaged.is_empty(), "every entry is intact");
        repaired += scrub.hints_repaired;
        if scrub.pass_done {
            break;
        }
    }
    assert_eq!(repaired, 1, "the rotted hint record is rebuilt");
    drop(journal);
    let provider = TokioStorageProvider::new();
    let (mut journal, recovery) = Journal::<_>::open(provider, &dir, ACCEPTOR, config())
        .await?
        .ok_or("the journal is gone")?;
    println!("  reopened: {recovery:?}");
    assert_eq!(recovery.rebuilt, 0, "the scrub left nothing to rebuild");
    assert!(
        replay(&mut journal).await?.is_empty(),
        "every slot reads back"
    );

    std::fs::remove_dir_all(&root)?;
    Ok(())
}

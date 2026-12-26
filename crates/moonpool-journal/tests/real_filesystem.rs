//! The journal over `TokioStorageProvider` on the real filesystem, where its
//! batches, headers and metainfo move to the kernel in their own aligned
//! buffers (the zero-copy path) rather than through a bounce buffer.
//!
//! The simulation proves the commit protocol; this pins only that the owned
//! transfers carry exactly the bytes the journal encoded, buffered and with
//! direct I/O (where the filesystem under the target directory offers it),
//! across rolls to new file pairs and a reopen.

use moonpool_core::{DirectIo, OpenOptions, StorageProvider, TokioStorageProvider};
use moonpool_journal::{Batch, ID_SIZE, Journal, JournalConfig, JournalId, State};

/// A payload whose period (251, a prime) lines up with no block, so a
/// misplaced or stale sector cannot read back equal by accident.
fn payload(position: u64, len: usize) -> Vec<u8> {
    (0..len)
        .map(|at| {
            u8::try_from((at + usize::try_from(position).expect("small")) % 251).expect("fits")
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn committed_bytes_read_back_after_a_reopen() -> Result<(), Box<dyn std::error::Error>> {
    // Under the target directory, not `/tmp`, which can be tmpfs (no
    // direct I/O there).
    let root = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("journal-real-fs-{}", std::process::id()));
    let provider = TokioStorageProvider::new();
    // `Required` where the filesystem offers direct I/O: `Optional` alone
    // would fall back to buffered I/O without a word, and hide a file the
    // journal cannot open directly.
    std::fs::create_dir_all(&root)?;
    let probe = root.join("probe");
    std::fs::write(&probe, [0_u8; 4096])?;
    let offers_direct_io = provider
        .open(
            probe.to_str().ok_or("path is not UTF-8")?,
            OpenOptions::read_write().direct_io(DirectIo::Required),
        )
        .await
        .is_ok();
    let mut cases = vec![
        ("direct", DirectIo::Optional),
        ("buffered", DirectIo::Disabled),
    ];
    if offers_direct_io {
        cases.push(("required", DirectIo::Required));
    }
    for (name, direct_io) in cases {
        let dir = root.join(name);
        let dir = dir.to_str().ok_or("path is not UTF-8")?;
        let config = JournalConfig {
            direct_io,
            ..JournalConfig::small()
        };
        let id = JournalId(11);
        let mut journal =
            Journal::<_>::create(provider.clone(), dir, id, config.clone(), b"m0").await?;
        // Lengths around and across block boundaries; enough commits that
        // the small configuration rolls onto new pairs.
        let lens = [1, 4095, 4096, 4097, 12_000, 30_000];
        let mut position = 0_u64;
        for round in 0..6_u8 {
            let mut batch = Batch::new();
            for &len in &lens[..=usize::from(round) % lens.len()] {
                batch.put(position, position, [round; ID_SIZE], payload(position, len));
                position += 1;
            }
            batch.set_meta(vec![round; 7]);
            journal.commit(batch).await?;
        }

        let rolled = journal.pairs().len();
        assert!(rolled > 1, "{name}: no roll");
        drop(journal);
        let (mut journal, recovery) = Journal::<_>::open(provider.clone(), dir, id, config)
            .await?
            .ok_or("the journal is gone")?;
        assert!(recovery.corrupt.is_empty(), "{name}: {recovery:?}");
        assert_eq!(journal.meta(), [5_u8; 7], "{name}: the last metainfo");
        let mut expected = 0_u64;
        for round in 0..6_usize {
            for &len in &lens[..=round % lens.len()] {
                assert_eq!(journal.state(expected), State::Live);
                let entry = journal.read(expected).await?;
                assert_eq!(entry.payload, payload(expected, len), "{name}: {expected}");
                expected += 1;
            }
        }
        assert_eq!(expected, position);
        let replayed = journal.replay(.., u64::MAX).await?.entries;
        assert_eq!(replayed.len(), usize::try_from(position)?);
        for (at, entry) in replayed {
            assert_eq!(entry?.key, at, "{name}");
        }
    }
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

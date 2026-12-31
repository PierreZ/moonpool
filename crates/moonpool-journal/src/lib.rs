//! A write-ahead journal that implements CLSTORE, the local storage layer of
//! *Protocol-Aware Recovery for Consensus-Based Storage* (Alagappan et al.,
//! FAST '18), laid out like [bitcask](https://github.com/basho/bitcask).
//!
//! The journal **detects** damage, **tells a crash apart from corruption**,
//! and **names** what was damaged. A replication layer can then repair the
//! damaged entry from its peers. It does not have to truncate the log.
//!
//! A plain log that finds a bad checksum usually truncates there. That is
//! correct for a write that a crash cut at the tail. It is wrong for an
//! acknowledged entry that rotted: truncation can erase committed data
//! across the whole cluster. This journal keeps the identity of every entry
//! twice: in the entry's own header, and in a **hint record** in another
//! file (bitcask's hint file, CLSTORE's persist record). When the entry
//! fails its checksum, the hint proves that it was written and says which
//! entry it was.
//!
//! The journal uses only moonpool's local provider traits
//! ([`LocalStorageProvider`](moonpool_core::LocalStorageProvider)), which
//! every `Send` provider also implements. The same code runs over
//! `TokioStorageProvider` in production, over `CompioStorageProvider` on a
//! thread-per-core runtime, and over the simulator's `SimStorageProvider` in
//! tests. Over a `Send` provider the journal and its futures are `Send`. It
//! knows no protocol: an entry is a **key**, a **stamp** and an opaque
//! [`Id`], all three chosen by the caller. The key is a `u64` position
//! (`Journal<P>`, the default) or bytes (`Journal<P, Vec<u8>>`, up to
//! [`MAX_KEY`]): a log or a key-value store. The stamp is a `u64` the
//! caller gives with every write, as bitcask keeps a timestamp: a time, a
//! logical clock, a versionstamp. The journal stores it and returns it, and
//! never makes one up or compares two. A Paxos acceptor stores its ballot
//! in the [`Id`], a Raft log stores its term.
//!
//! # Quick example
//!
//! Create a journal, commit one batch, reopen it and read the entry back.
//!
//! ```rust
//! use moonpool_core::TokioStorageProvider;
//! use moonpool_journal::{Batch, ID_SIZE, Journal, JournalConfig, JournalId, State};
//!
//! #[tokio::main(flavor = "current_thread")]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let root = std::env::temp_dir().join(format!("moonpool-journal-doc-{}", std::process::id()));
//!     let dir = root.join("wal");
//!     let dir = dir.to_str().ok_or("path is not UTF-8")?;
//!     let provider = TokioStorageProvider::new();
//!     let journal_id = JournalId(7);
//!
//!     // `create` writes the first metainfo; `open` returns `None` when
//!     // there is no journal in the directory.
//!     let mut journal =
//!         Journal::<_>::create(provider.clone(), dir, journal_id, JournalConfig::default(), b"vote=none")
//!             .await?;
//!
//!     // Positions go in any order; each put is (key, stamp, id, payload).
//!     // The metainfo lands after the entries.
//!     let ballot = [3_u8; ID_SIZE];
//!     let mut batch = Batch::new();
//!     batch.put(9, 1, ballot, "set y=9").put(4, 2, ballot, "set x=4").set_meta("vote=3");
//!     journal.commit(batch).await?;
//!     drop(journal);
//!
//!     // Opening runs recovery and reports what it found and repaired.
//!     let (mut journal, recovery) = Journal::<_>::open(provider, dir, journal_id, JournalConfig::default())
//!         .await?
//!         .ok_or("the journal is gone")?;
//!     assert!(recovery.corrupt.is_empty());
//!     assert_eq!(journal.meta(), b"vote=3");
//!     assert_eq!(journal.state(4), State::Live);
//!     let entry = journal.read(9).await?;
//!     assert_eq!((entry.stamp, entry.payload.as_slice()), (1, &b"set y=9"[..]));
//!
//!     std::fs::remove_dir_all(&root)?;
//!     Ok(())
//! }
//! ```
//!
//! # Features
//!
//! - **Keys in any order.** [`Batch::put`] writes any key at or above the
//!   floor, in any order, with gaps and overwrites. A lagging replica fills
//!   old positions while new ones arrive. Entries are appended in arrival
//!   order, so the writes stay sequential, and the **keydir** in memory
//!   leads each key to its latest entry. Keys compare as their bytes on
//!   disk, as in bitcask: a `u64` is its 8 bytes big-endian, so byte order
//!   is numeric order, and a journal of positions pays nothing in memory
//!   for keys it does not use ([`Key`]).
//! - **Memory by runs of keys, not by key.** The entries of the active
//!   pair's last stretch (about [`JournalConfig::stretch`] bytes) have one
//!   place each in memory. When a stretch closes, its live entries become
//!   **extents**: one for each run of keys that follow one another, with the
//!   count and the bytes of the run. Positions written in order take one
//!   extent for a whole stretch; positions in no order take one each. Byte
//!   keys keep one place each. A read of
//!   an old key first reads the stretch's hint records, then the entry; the
//!   last few stretches read stay in memory. [`JournalConfig::exact_index`]
//!   keeps one place for each key instead.
//! - **A stamp on every write.** [`Batch::put`] and [`Batch::clear`] take a
//!   `u64` stamp, which [`Entry`], [`State::Corrupt`] and
//!   [`ReadError::Damaged`] return. A merge keeps it; a damaged entry still reports it.
//! - **A batch is whole or absent.** After a crash, an open finds every
//!   write of a committed batch or none of them.
//! - **Tombstones and a floor.** [`Batch::clear`] removes any range of
//!   keys, with any bounds, unbounded at the end too (a Raft suffix
//!   truncation). [`Batch::truncate_prefix`] raises the floor, a key, and
//!   the journal deletes from the front the file pairs that hold nothing
//!   live.
//! - **Metainfo.** The caller's node-unique state (a promise, a vote, a
//!   format marker) is up to [`META_MAX`] bytes, kept in two copies in its
//!   own file. Both are read back before a commit answers, and before an
//!   open that repaired one gives the value (from the device, where the file
//!   system has direct I/O), so one fault after that never brings an older
//!   one back. [`Journal::peek_meta`] reads it from a closed journal without
//!   recovery, and gives no such promise.
//! - **Damage is evidence.** [`State::Corrupt`], [`ReadError::Damaged`] and
//!   the evidence variants of [`OpenError`] ([`OpenError::is_evidence`])
//!   report damage with the identity of the lost entry. [`Recovery`] lists
//!   what opening found and repaired.
//! - **Giving a journal up.** [`destroy`] deletes a journal so that a crash
//!   in the middle never leaves one that opens with fewer batches.
//! - **Fault aiming.** [`Journal::layout`] gives the file and the byte
//!   range of a key's hint record, its copy in the key area if it is long,
//!   and its entry. A test uses them to aim
//!   a storage fault at one structure.
//! - **Durable writes, no copy.** Each file is written with one
//!   [`write_at_durable`](moonpool_core::StorageFile::write_at_durable)
//!   (`pwritev2(RWF_DSYNC)` on Linux), from block-aligned
//!   [`AlignedBuf`](moonpool_core::AlignedBuf)s that the commit encodes in
//!   place, through the zero-copy [`BlockFile`](moonpool_core::BlockFile)
//!   writes.
//! - **Files grow ahead.** The active data and hint files grow by steps of
//!   zeros, written durable, before the batches reach them: about the
//!   file's size so far, from an eighth of [`JournalConfig::grow_step`]
//!   (256 KiB) up to all of it. A batch then lands in space the file already
//!   holds: its durable write moves no file size and allocates no block, so
//!   it syncs the batch's blocks alone, not the inode and the allocation
//!   metadata too. On the bench's disk this halves the latency of a small
//!   commit. A write of more than a quarter of a step appends instead:
//!   zeros under it would cost about what they save. Hint records never
//!   append: their blocks are on the disk before any entry is.
//! - **Crash hints.** A commit names its moments with
//!   [`hint!`](moonpool_buggify::hint!): the entries durable and the hints
//!   not written, the batch durable and the metainfo stale, a new file pair
//!   written before its directory is synced, the files grown before the
//!   batch is written. In production these are no-ops.
//!   In a simulation the simulator may reboot the process there.
//!
//! - **Merge.** [`Journal::merge`] copies the live entries of the oldest
//!   pairs into the active pair, as one batch, then deletes each pair that
//!   holds nothing live, once the metainfo that lets it go is durable:
//!   bitcask's merge. Each call goes on from a cursor in the oldest pair, so
//!   it costs the stretches it passes, not the keydir. A stretch is about
//!   [`JournalConfig::stretch`] bytes of entries whose hint records are read
//!   together. The copies of a call lie in key order, after the largest one.
//!   [`Journal::needs_merge`] says when it is worth its writes, and the
//!   active pair is then closed first when at least half of the bytes are in
//!   it. A
//!   damaged entry is reported ([`Merge::damaged`]) and keeps its pair. A
//!   copy keeps its original payload CRC, and the commit refuses bytes that
//!   changed in memory since the merge read them
//!   ([`CommitError::CopyChanged`]).
//! - **Scrub.** [`Journal::scrub`] reads the journal back from the device,
//!   a byte budget per call: it rewrites a damaged metainfo or file header
//!   copy from the value the open holds, writes a damaged reserve again,
//!   rebuilds a damaged hint record from its entry, cuts the active files at the
//!   last batch when what they hold past it is damaged, and reports a damaged
//!   live entry ([`Scrub::damaged`]),
//!   before a second fault on the same twin makes the next open refuse.
//!
//! # Feature flags
//!
//! `compio-providers` runs the tests and the `backends` example over
//! `CompioStorageProvider`; the journal itself needs no backend. It depends
//! on `moonpool-core` with `default-features = false`, so it pulls in no
//! production provider. Add `moonpool-core` with the `tokio-providers`
//! feature to run it on a real filesystem.
//!
//! # Files
//!
//! ```text
//! <dir>/meta                       metainfo copy A (blocks 0-1) and copy B (blocks 16-17)
//! <dir>/<N, 20 digits>.data        the entries of pair N, appended
//! <dir>/<N, 20 digits>.hint        their hint records and key areas, appended
//! <dir>/reserve                    filler, given back when the disk is full
//! ```
//!
//! As in bitcask, every open starts a new pair (unless no batch went into
//! the last one) and a pair rolls to the next once its data file passes [`JournalConfig::max_file_size`]. Only the
//! newest pair is written. Block 0 of each file holds a copy of the pair's
//! **header**: the journal, the pair's number, and the **fence** of the pair
//! before it (its last batch and where its two files end). A sealed pair
//! therefore ends where the next header says, and a pair that is missing
//! from the middle is found.
//!
//! - A **hint record** is [`RECORD_SIZE`] (128) bytes: kind, range bounds,
//!   batch, index and count in the batch, the key's length and CRC, the
//!   payload length, the caller's stamp, the [`Id`], the entry's offset and
//!   CRC, the key itself when it is at most [`INLINE_KEY`] (56) bytes, and a
//!   CRC of its own. A batch's hint records fill whole blocks (32 to a
//!   block); a longer key goes to the batch's **key area** right after
//!   them, in write order.
//! - An **entry** is a 72-byte header that repeats the hint's identity,
//!   then the key, then the payload. The header has its own CRC, and holds
//!   the payload's CRC and the journal's **sequence stamp**: the low 32
//!   bits of the metainfo `seq` it was written under. So every key is
//!   stored twice, as every identity is: a damaged copy in the key area is
//!   rebuilt from the entry, and the scrub writes it back.
//! - A **tombstone** is a hint record and an entry whose key bytes are the
//!   range's start then its end, with a flag per bound (excluded,
//!   unbounded).
//! - The **metainfo** holds the caller's bytes, the floor as key bytes, the
//!   **high-water mark** (the last batch the metainfo proves durable) and
//!   the first pair that is kept. Each copy is two blocks.
//!
//! Every CRC is seeded with the journal's id, so the bytes of another
//! journal never read as valid. Every batch starts on a fresh [`BLOCK`] in
//! both files, so a commit never writes a sector that holds acknowledged
//! data.
//!
//! # Committing
//!
//! ```text
//! write(entries) durable; write(hint records) durable;
//! [if the batch sets the metainfo or raises the floor: copy A durable; copy B durable]
//! ```
//!
//! A hint record is written only once every entry of its batch is durable,
//! so one intact hint proves the whole batch. The metainfo is written only
//! after the batch, so a crash can leave a batch durable without its
//! metainfo, but never the metainfo without its batch. The caller may put in
//! the metainfo anything that is true only once the batch is on disk. Pairs
//! below the oldest one that holds a live position are deleted once the
//! metainfo that lets them go is durable, and the directory is synced: no
//! crash brings one back.
//!
//! A failed commit poisons the journal: [`CommitError::Io`] says through
//! [`Durable`] whether the batch may be on disk anyway, and the caller
//! reopens. A commit future dropped before it returns (a timeout, a losing
//! `select!` branch) is a failed commit too.
//!
//! A full disk is no failure. A batch that does not fit answers
//! [`CommitError::NoSpace`]: what was written of it is cut off again, and
//! the journal still takes commits. A floor raise alone needs no room, and
//! frees the pairs below it. An open needs none either: the new pair takes
//! the space of the reserve, a file of 32 KiB, and a pair takes a batch only
//! while the reserve is there.
//!
//! # Recovery
//!
//! Opening first syncs each file and drops its cached pages, so it reads only
//! what the device holds: a commit that failed because the kernel could not
//! write its pages back (fsyncgate) leaves them marked clean in the page
//! cache, where a restart without a power loss would otherwise read them as
//! written. Then it reads the hint files, pair by pair, and rebuilds the
//! keydir: a window at a time ([`JournalConfig::hint_window`]) where the
//! next pair's header says what the pair holds, and the last pair's whole,
//! to see what follows a damaged batch. A file that a crash left ending inside a block (an unsynced
//! growth the file system kept up to a sector) is read to its end, then as
//! zeros: the records before that end were written. It reads an entry only in a batch with a damaged hint, and every entry
//! of the last pair's last batch (a batch an earlier open already fenced was
//! checked then).
//!
//! A batch is **witnessed** when something other than its own damaged parts
//! proves it durable: an intact hint record of it, a damaged one beside an
//! entry header that was written (a commit writes its hints once its entries
//! are durable), a later batch, the fence of the next pair, or the
//! metainfo's high-water mark. A crash in a commit
//! can damage only the last batch, before anything witnesses it.
//!
//! | Entry | Hint record | Verdict |
//! |---|---|---|
//! | intact | valid | live |
//! | intact | damaged | live; the hint is rebuilt from the entry, and written back unless its block holds the good hint of a damaged entry |
//! | payload damaged, header intact | valid, or the batch witnessed | [`State::Corrupt`]: reported, never dropped |
//! | damaged | damaged, batch witnessed | [`OpenError::DoubleFault`]: refuse to open |
//! | any part damaged | damaged, last batch not witnessed | torn by a crash: the batch is dropped whole |
//!
//! A sealed pair whose batches end before its fence, or a log that ends
//! before the high-water mark, is [`OpenError::LostBatch`]; a batch the
//! fence, a later batch or one of its own hint records proves (any record,
//! in any of its hint blocks), with its first hint and first entry both
//! damaged, is [`OpenError::DoubleFault`]. An intact entry stamped
//! later than the metainfo proves that the metainfo lost an update
//! ([`OpenError::MetaUpdateLost`]). A medium error reads as damaged bytes
//! (CLSTORE's treatment of EIO). A file or a metainfo damaged beyond its
//! twin is [`OpenError::BadFile`] or [`OpenError::MetaLost`]. An intact
//! metainfo or header written by another version of the crate is not
//! damage: it is [`OpenError::UnsupportedVersion`], because each checksum
//! covers the version field.
//!
//! The one batch that may still be dropped after it was acknowledged is the
//! last one, when all its hints read back as zeros, one of its entries is
//! damaged and nothing else witnesses it: its bytes then look exactly like a
//! commit that a crash cut before it wrote the hints.
//!
//! # From bitcask
//!
//! | bitcask (`basho/bitcask`, Erlang) | here |
//! |---|---|
//! | `N.bitcask.data`, `N.bitcask.hint` | `N.data`, `N.hint`: same split, one record per entry in each |
//! | keydir: one entry in memory for each key | the keydir: one place for each key of the last stretch, one extent for each run of older keys |
//! | keys are bytes, compared as bytes | the same; a `u64` key is 8 bytes big-endian, kept as a `u64` in memory |
//! | a 32-bit timestamp in each entry and hint, set by bitcask | a `u64` stamp in each entry and hint, set by the caller: a time, a logical clock, a versionstamp |
//! | the key in the hint record, any length | keys up to 56 bytes in the hint record, longer ones in the batch's key area; every key also in its entry |
//! | `delete` writes a tombstone for one key | [`Batch::clear`] writes one tombstone for a range of keys |
//! | `wrap_write_file` at `max_file_size` | a roll at [`JournalConfig::max_file_size`] |
//! | a new write file at each open | the same, and its header fences the last pair |
//! | hint file CRC over the whole file | a CRC per hint record: one damaged hint names one entry |
//! | `fold_keys` falls back to the data file | the same, per hint record |
//! | CRC errors skipped (up to 20) | never skipped: a damaged entry is reported or refuses the open |
//! | tombstone dropped once no older file is left | a pair is deleted only after every older one |
//! | `merge/3`: fold the input files, copy what the keydir points at | [`Journal::merge`]: read the oldest pair's hint records back from a cursor kept between calls, copy what the keydir points at into the active pair as one batch; refuse when both copies of a live entry are damaged |
//! | a merge copy keeps the timestamp | the copy keeps the caller's stamp |
//! | merge files written beside the writer | one owner: the copies are a batch, whole or absent |
//! | `prefix` merge drops tombstones | always the oldest pairs: tombstones are dropped |
//! | a merge write computes a new CRC over the copy | the copy keeps its original payload CRC, checked against the bytes written |
//! | no scrub | [`Journal::scrub`]: each copy repaired from its twin |
//!
//! # Examples and tests
//!
//! - `examples/accept_log.rs`: a Paxos acceptor on the real filesystem finds
//!   one rotted accept, with its ballot, and repairs it; then raises the
//!   floor and merges its old pairs away, and scrubs a rotted hint record
//!   back before the next open.
//! - `examples/bench.rs`: commit throughput, latency percentiles and
//!   fairness on the real filesystem.
//! - `examples/numbers.rs`: syncs and bytes per commit, the write
//!   amplification of a merge, open time against size and keydir memory per
//!   key, counted exactly through a wrapping provider.
//! - `examples/backends.rs`: the same journal on Tokio and on compio.
//! - `tests/journal.rs`: one test per row of the recovery table, aimed with
//!   [`Journal::layout`], merge and scrub tests, plus crash loops under two
//!   fault models that also merge and scrub.
//! - `tests/index.rs`: the same random work on a journal with extents and on
//!   one with [`JournalConfig::exact_index`]: every answer is equal.
//! - `tests/merge_damage.rs`: random damage in random journals, judged
//!   against what the disk still holds.
//! - `moonpool-sim-examples/src/journal.rs`: the journal in a full
//!   simulation, crashed over and over, with a hash chain that a lost,
//!   repeated or reordered entry breaks.

mod batch;
mod error;
mod extents;
mod format;
mod io;
mod journal;
mod key;
mod meta;
mod pair;
mod records;
mod recover;
mod reserve;
mod runs;
mod stretch;

pub use batch::Batch;
pub use error::{CommitError, Durable, OpenError, ReadError};
pub use format::{BLOCK, ID_SIZE, INLINE_KEY, Id, MAX_BATCH_RECORDS, META_MAX, RECORD_SIZE};
pub use journal::{
    Answer, COPY_FLIP, Entry, Journal, JournalConfig, JournalId, Layout, MERGE_BATCH,
    MERGE_DEAD_PERCENT, Merge, Recovery, Region, Replay, SMALL_PAIRS, Scrub, ScrubError, State,
    destroy,
};
pub use key::{Key, MAX_KEY};

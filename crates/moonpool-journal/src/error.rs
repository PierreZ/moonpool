//! What can go wrong: operating errors, and evidence of damage the journal
//! will not guess about.

use std::io;

/// Why a journal could not be created or opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// The storage provider failed. Opening again is how a caller retries.
    #[error("journal I/O failed: {0}")]
    Io(#[from] io::Error),

    /// The configuration cannot describe a journal.
    #[error("invalid journal configuration: {0}")]
    InvalidConfig(&'static str),

    /// `create` found a journal already there.
    #[error("a journal already exists in this directory")]
    AlreadyExists,

    /// A hint record and its entry are both damaged in a batch that
    /// something proves durable: nothing identifies what was there.
    /// CLSTORE refuses rather than guess.
    #[error("double fault in batch {batch}: hint {index} and its entry are both damaged")]
    DoubleFault {
        /// The batch.
        batch: u64,
        /// The write's index within its batch.
        index: u16,
    },

    /// A batch the log must contain is gone: a later batch exists without
    /// it, or the metainfo proves it was durable and the log ends before it.
    #[error("batch {batch} is missing")]
    LostBatch {
        /// The first batch missing.
        batch: u64,
    },

    /// Both metainfo copies are damaged, or the meta file is missing while
    /// file pairs exist. The metainfo is node-unique: no peer can restore it.
    #[error("both metainfo copies are lost")]
    MetaLost,

    /// The metainfo lost an update: an intact entry of `batch` was written
    /// under a metainfo update (`stamp`, the low 32 bits of its `seq`) that
    /// is later than the one that reads back (`seq`). The caller's
    /// node-unique state went back, so the journal refuses rather than hand
    /// it out.
    #[error("the metainfo (seq {seq}) is older than batch {batch}, stamped {stamp}")]
    MetaUpdateLost {
        /// The metainfo's `seq`, low 32 bits.
        seq: u32,
        /// The stamp the entry holds.
        stamp: u32,
        /// The batch of the entry.
        batch: u64,
    },

    /// A file of a pair is unusable at file granularity: missing, no valid
    /// header copy, or a header that names another file or breaks the chain
    /// of pairs. CLSTORE refuses on file-system metadata faults.
    #[error("file {name} is unusable: {reason}")]
    BadFile {
        /// The file's name.
        name: String,
        /// What is wrong with it.
        reason: &'static str,
    },

    /// The bytes are intact but another version of this crate wrote them:
    /// the magic and the checksum hold, and the format version is not the
    /// one this build reads. Each checksum covers the version field, so
    /// damage never reads as another version.
    #[error(
        "the journal was written in format version {found}; this build reads version {supported}"
    )]
    UnsupportedVersion {
        /// The format version on disk.
        found: u16,
        /// The format version this build reads and writes.
        supported: u16,
    },

    /// The directory holds another journal's files.
    #[error("the directory holds journal {found:#x}")]
    WrongJournal {
        /// The identity found on disk.
        found: u128,
    },

    /// An intact record holds a key this journal's key type has no value
    /// for (a byte key of another length than 8 in a `u64` journal): the
    /// directory was written by a journal of another key type.
    #[error("batch {batch} holds a key of {len} bytes that this key type cannot read")]
    WrongKeyType {
        /// The batch of the record.
        batch: u64,
        /// The length of its key.
        len: usize,
    },
}

impl OpenError {
    /// Whether the open refused on evidence of damage: what the journal
    /// will not guess about. A caller rebuilds from its peers.
    #[must_use]
    pub fn is_evidence(&self) -> bool {
        matches!(
            self,
            Self::DoubleFault { .. }
                | Self::LostBatch { .. }
                | Self::MetaLost
                | Self::MetaUpdateLost { .. }
                | Self::BadFile { .. }
        )
    }
}

/// Whether a failed write's effect may have reached the disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Durable {
    /// No byte of the batch was issued to the disk (the commit failed
    /// before its first write): the batch is known absent, and stays absent
    /// after a reopen.
    No,
    /// Some write was issued: the batch may be durable anyway. Neither
    /// outcome may be assumed; reopen and read what the disk holds.
    Unknown,
}

/// Why a commit failed. A failure of the storage ([`Io`](Self::Io)) poisons
/// the journal; after any other, nothing of the batch is on the disk and
/// the journal goes on.
#[derive(Debug, thiserror::Error)]
pub enum CommitError<K: std::fmt::Debug = u64> {
    /// A key below the floor (after this batch's own truncation).
    #[error("key {key:?} is below the floor {floor:?}")]
    BelowFloor {
        /// The key asked for.
        key: K,
        /// The floor it is below.
        floor: K,
    },
    /// A key, or a bound of a clear, is longer than
    /// [`JournalConfig::max_key_len`](crate::JournalConfig::max_key_len).
    #[error("a key of {len} bytes exceeds the limit")]
    KeyTooLarge {
        /// Its length.
        len: usize,
    },
    /// The caller's metainfo exceeds [`META_MAX`](crate::META_MAX).
    #[error("metainfo of {len} bytes exceeds the limit")]
    MetaTooLarge {
        /// Its length.
        len: usize,
    },
    /// The batch holds more than [`MAX_BATCH_RECORDS`](crate::MAX_BATCH_RECORDS)
    /// writes, or more bytes than a file can address.
    #[error("the batch is too large")]
    BatchTooLarge,
    /// The disk has no room for the batch. What was written of it is cut off
    /// again, so the batch is absent and stays absent after a reopen, and the
    /// journal is not poisoned: free space, then commit again. A batch of a
    /// floor raise alone
    /// ([`Batch::truncate_prefix`](crate::Batch::truncate_prefix)) needs no
    /// room, and deletes the pairs that hold nothing above the floor.
    #[error("the disk has no room for the batch: {error}")]
    NoSpace {
        /// The provider's error.
        error: io::Error,
    },
    /// The storage provider failed.
    #[error("journal write failed ({durable:?}): {error}")]
    Io {
        /// The provider's error.
        error: io::Error,
        /// Whether the batch may be on disk.
        durable: Durable,
    },
    /// A [`merge`](crate::Journal::merge) refused to write a copy: its
    /// bytes no longer match the payload CRC of the original entry, read
    /// and checked a moment before, so they changed in memory. Nothing of
    /// the batch was written (a roll before it may have started a new,
    /// empty pair), the originals stay live and the journal is not
    /// poisoned: merge again. Memory that flips bits is worth a look.
    #[error("the merge copy of key {key:?} changed in memory; the batch was not written")]
    CopyChanged {
        /// The key of the copy.
        key: K,
    },
    /// The hint record of a live key and its entry are both damaged, and the
    /// batch or the merge needs one of them: nothing on this node says what
    /// was there. Nothing of the batch was written and the journal is not
    /// poisoned, but the next open refuses with
    /// [`OpenError::DoubleFault`]. Rebuild the journal from peers, as after
    /// [`ScrubError::DoubleFault`](crate::ScrubError::DoubleFault).
    ///
    /// A batch needs the identity of a live entry that it overwrites or
    /// clears, and of the entries stored beside it. A batch that overwrites
    /// or clears every lost key named so far goes through.
    #[error("double fault at key {key:?}: its hint record and its entry are both damaged")]
    DoubleFault {
        /// The live key that was lost.
        key: K,
    },
    /// An earlier commit failed or was dropped: memory no longer matches the
    /// disk. Reopen.
    #[error("the journal is poisoned by an earlier failure; reopen it")]
    Poisoned,
}

/// Why a read returned no bytes.
#[derive(Debug, thiserror::Error)]
pub enum ReadError<K: std::fmt::Debug = u64> {
    /// The storage provider failed in a way that is not the medium (a
    /// medium error reads as damage, CLSTORE's treatment of EIO).
    #[error("journal read failed: {0}")]
    Io(#[from] io::Error),
    /// Nothing live under this key.
    #[error("nothing live at key {key:?}")]
    Empty {
        /// The key asked for.
        key: K,
    },
    /// The entry's bytes are damaged; its identity survived in its hint
    /// record or its entry header.
    #[error("the entry at key {key:?} is damaged")]
    Damaged {
        /// The key.
        key: K,
        /// The identity that survived.
        id: crate::Id,
        /// The stamp that survived.
        stamp: u64,
    },
    /// The entry and its hint record are both damaged: the key was written,
    /// and nothing on this node says what was there. The next open refuses
    /// with [`OpenError::DoubleFault`]. Rebuild the journal from peers, as
    /// after [`ScrubError::DoubleFault`](crate::ScrubError::DoubleFault).
    ///
    /// The key is live: a key that was never written, or was removed, answers
    /// [`Empty`](Self::Empty).
    #[error("double fault at key {key:?}: its hint record and its entry are both damaged")]
    DoubleFault {
        /// The key asked for.
        key: K,
    },
}

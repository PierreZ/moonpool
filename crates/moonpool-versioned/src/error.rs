//! What can go wrong: a version that cannot be answered, an entry that does
//! not fit, damage the store found and will not guess about, and the
//! failures of the storage.

use std::io;

use crate::Version;

/// The configuration cannot describe a store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid store configuration: {0}")]
pub struct ConfigError(pub &'static str);

/// A page that failed its checksum or did not decode, named by what its
/// parent knows of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Damage {
    /// The logical page.
    pub page: u64,
    /// The first key the page holds.
    pub lo: Vec<u8>,
    /// The key after the last one it holds; `None` when it holds every key
    /// above `lo`.
    pub hi: Option<Vec<u8>>,
    /// The first version that reads the page.
    pub from_version: Version,
    /// The version after the last one that reads it; `None` when it is in
    /// use at the last version.
    pub to_version: Option<Version>,
}

impl std::fmt::Display for Damage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "page {} (keys {:?}..{:?}, versions {}..{:?}) is damaged",
            self.page, self.lo, self.hi, self.from_version, self.to_version
        )
    }
}

/// Why a read gave no answer.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// The version is below the horizon: its history is gone.
    #[error("version {version} is below the horizon {horizon}")]
    BelowHorizon {
        /// The version asked for.
        version: Version,
        /// The oldest version the store answers.
        horizon: Version,
    },
    /// The version is above the last one applied.
    #[error("version {version} is not applied yet; the last one is {applied}")]
    NotApplied {
        /// The version asked for.
        version: Version,
        /// The last version applied.
        applied: Version,
    },
    /// A page the read needs is damaged. The store gives no partial answer.
    #[error("{0}")]
    Damaged(Damage),
    /// The storage failed.
    #[error("read failed: {0}")]
    Io(#[from] io::Error),
    /// An earlier write failed: memory no longer matches the disk. Reopen.
    #[error("the store is poisoned by an earlier failure; reopen it")]
    Poisoned,
}

/// Why a batch was not applied.
#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    /// The version is not above the last one applied.
    #[error("version {version} is not above the last one applied, {applied}")]
    NotIncreasing {
        /// The version given.
        version: Version,
        /// The last version applied.
        applied: Version,
    },
    /// `u64::MAX` is not a version: it marks an entry that is live.
    #[error("version u64::MAX is reserved")]
    ReservedVersion,
    /// A key is longer than [`Config::max_key`](crate::Config::max_key).
    #[error("a key of {len} bytes exceeds the limit of {max}")]
    KeyTooLarge {
        /// Its length.
        len: usize,
        /// The limit.
        max: usize,
    },
    /// A value is longer than [`Config::max_value`](crate::Config::max_value).
    #[error("a value of {len} bytes exceeds the limit of {max}")]
    ValueTooLarge {
        /// Its length.
        len: usize,
        /// The limit.
        max: usize,
    },
    /// A page the batch needs is damaged. The store is poisoned: rebuild it.
    #[error("{0}")]
    Damaged(Damage),
    /// The storage failed. The store is poisoned: reopen it.
    #[error("apply failed: {0}")]
    Io(#[from] io::Error),
    /// An earlier write failed: memory no longer matches the disk. Reopen.
    #[error("the store is poisoned by an earlier failure; reopen it")]
    Poisoned,
}

/// Why the horizon did not move.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum HorizonError {
    /// The horizon only moves forward.
    #[error("the horizon {horizon} does not go back to {version}")]
    Backward {
        /// The version given.
        version: Version,
        /// The horizon now.
        horizon: Version,
    },
    /// The horizon does not pass the last version applied.
    #[error("the horizon {version} would pass the last version applied, {applied}")]
    PastApplied {
        /// The version given.
        version: Version,
        /// The last version applied.
        applied: Version,
    },
    /// An earlier write failed: memory no longer matches the disk. Reopen.
    #[error("the store is poisoned by an earlier failure; reopen it")]
    Poisoned,
}

/// Why a commit failed.
#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    /// The storage failed. The store is poisoned: reopen it. Every version
    /// up to [`durable_version`](crate::VersionedStore::durable_version) is
    /// durable; the versions after it may be, or not.
    #[error("commit failed: {0}")]
    Io(#[from] io::Error),
    /// An earlier write failed: memory no longer matches the disk. Reopen.
    #[error("the store is poisoned by an earlier failure; reopen it")]
    Poisoned,
}

/// Why a store could not be created or opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// The storage failed. Opening again is how a caller retries.
    #[error("store I/O failed: {0}")]
    Io(#[from] io::Error),
    /// The configuration cannot describe a store.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// `create` found a store already there.
    #[error("a store already exists in this directory")]
    AlreadyExists,
    /// The store on disk was made by another id, page size or entry limit
    /// than the ones given.
    #[error("the store on disk does not match: {0}")]
    Mismatch(&'static str),
    /// Both headers are damaged, or neither one's record and map read back
    /// whole. The store reports it and does not guess: rebuild it.
    #[error("the store is damaged: {0}")]
    Damaged(String),
    /// An entry given to `create_at` was refused.
    #[error(transparent)]
    Entry(#[from] ApplyError),
}

/// A failure of the page store: damage, or the storage itself.
#[derive(Debug)]
pub(crate) enum Fault {
    Damaged(Damage),
    Io(io::Error),
}

impl From<Fault> for ReadError {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::Damaged(damage) => Self::Damaged(damage),
            Fault::Io(error) => Self::Io(error),
        }
    }
}

impl From<Fault> for ApplyError {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::Damaged(damage) => Self::Damaged(damage),
            Fault::Io(error) => Self::Io(error),
        }
    }
}

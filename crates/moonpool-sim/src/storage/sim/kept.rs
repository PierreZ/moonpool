//! What the engine read off each disk, kept until the disk changes.
//!
//! The engine reads whole disks: at each declaration that changes a term of
//! its shard, at each fault it judges, and several times a second of
//! simulated time. Few of these reads
//! find a change, so [`KeptReads`] answers a read again as long as nothing
//! that it takes changed. A [`Versioned`] value says that it changed by its
//! number, and [`DiskVersion`] holds the number of everything that the read
//! of one disk takes. A new field that such a read takes must stand there
//! too. To check it, the engine reads the disk again for one kept answer of
//! [`CHECKED`], and in the unit tests of the crate for each one.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use super::OperationId;
use super::records::{DiskIndex, Hypothesis, RecordView};
use super::state::{FileId, StorageState};
use crate::runner::shard::CopyMarks;
use crate::storage::RecordDamage;

/// One kept answer of this many is checked against a new read, in every
/// build.
const CHECKED: u64 = 64;

/// The number of one state of a value. No two states share one, so the same
/// number means the same value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Version(u64);

impl Version {
    pub(super) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// A value that takes a new [`Version`] each time the code may change it.
///
/// It has no `Default` and no `Clone`: a value that is moved out or copied
/// must not leave its number on another one.
#[derive(Debug)]
pub(crate) struct Versioned<T> {
    value: T,
    version: Version,
}

impl<T> Versioned<T> {
    pub(super) fn version(&self) -> Version {
        self.version
    }

    pub(super) fn into_inner(self) -> T {
        self.value
    }
}

impl<T> From<T> for Versioned<T> {
    fn from(value: T) -> Self {
        Self {
            value,
            version: Version::new(),
        }
    }
}

impl<T> Deref for Versioned<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for Versioned<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.version = Version::new();
        &mut self.value
    }
}

/// All that a read of a disk takes from the shard book.
#[derive(Debug, PartialEq, Eq)]
struct BookFacts {
    /// The shards with a copy on the machine, each with whether its code
    /// repairs damage.
    shards: Vec<(String, bool)>,
    guard: Option<String>,
    crashing: bool,
}

/// The names, the claims and the losses of every disk.
#[derive(Debug, PartialEq, Eq)]
struct NameVersions {
    files: Version,
    durable_files: Version,
    directories: Version,
    lost: Version,
    claims: Version,
    families: Version,
    given_up: Version,
    cut_files: Version,
    linked: Version,
}

/// All that a read of one disk takes: two reads with the same one give the
/// same answer.
#[derive(Debug, PartialEq, Eq)]
struct DiskVersion {
    book: BookFacts,
    names: NameVersions,
    failed: bool,
    kill_decided: bool,
    draining: bool,
    files: Vec<(FileId, Version)>,
    pending: Vec<(OperationId, Version)>,
    units: Vec<Version>,
    /// See [`RecordBook::version_of`](super::records::RecordBook::version_of).
    records: [Option<Version>; 2],
}

impl StorageState {
    fn disk_version(&self, ip: IpAddr) -> DiskVersion {
        let book = self.shards.as_ref();
        let of_disk = |pending: (&OperationId, IpAddr, Version)| {
            let (id, owner, version) = pending;
            (owner == ip).then_some((*id, version))
        };
        DiskVersion {
            book: BookFacts {
                shards: self
                    .machine_shards(ip)
                    .into_iter()
                    .map(|shard| {
                        let repairs = self.repairs_of(&shard);
                        (shard, repairs)
                    })
                    .collect(),
                guard: book.and_then(|book| book.guard_of(ip)),
                crashing: book.is_some_and(|book| book.crashing(ip)),
            },
            names: NameVersions {
                files: self.path_to_file.version(),
                durable_files: self.durable_paths.version(),
                directories: self.directories.version(),
                lost: self.lost_entries.version(),
                claims: self.claims.version(),
                families: self.families.version(),
                given_up: self.given_up.version(),
                cut_files: self.cut_files.version(),
                linked: self.linked.version(),
            },
            failed: self.failed_disks.contains(&ip),
            kill_decided: self.kill_decided.contains(&ip),
            draining: self.draining.contains(&ip),
            files: self
                .files
                .iter()
                .filter(|(_, file)| file.owner_ip == ip)
                .map(|(id, file)| (*id, file.version()))
                .collect(),
            pending: self
                .pending_ops
                .iter()
                .map(|(id, op)| (id, op.owner_ip, op.version()))
                .chain(
                    self.namespace_ops
                        .iter()
                        .map(|(id, op)| (id, op.owner_ip, op.version())),
                )
                .filter_map(of_disk)
                .collect(),
            units: self
                .units
                .iter()
                .filter(|unit| unit.is_of(ip))
                .map(Versioned::version)
                .collect(),
            records: self.records.version_of(ip),
        }
    }
}

impl super::StorageEngine {
    /// Read every disk, to check that what the engine keeps of it still
    /// holds. The tests do it around the changes of the storage, so that one
    /// change alone must show in the version.
    pub(crate) fn check_kept_reads(&self) {
        let state = &self.state;
        if state.shards.is_none() {
            return;
        }
        let machines: std::collections::BTreeSet<IpAddr> =
            state.files.values().map(|file| file.owner_ip).collect();
        for ip in machines {
            let marks = || state.copy_marks(ip);
            state.kept.get(state, ip, |disk| &mut disk.marks, marks);
            self.record_damage(ip);
        }
    }
}

/// What one disk showed at `version`.
#[derive(Debug)]
pub(super) struct DiskRead {
    version: DiskVersion,
    /// [`StorageState::copy_marks`].
    pub(super) marks: Option<Arc<CopyMarks>>,
    /// The disk before a fault, as a price reads it, and its view.
    pub(super) now: Option<Arc<(Hypothesis, RecordView)>>,
    /// [`record_damage`](super::StorageEngine::record_damage).
    pub(super) damage: Option<Arc<RecordDamage>>,
}

/// The last read of each disk.
#[derive(Debug, Default)]
pub(crate) struct KeptReads {
    reads: Mutex<BTreeMap<IpAddr, DiskRead>>,
    /// The index of the records of each disk (see `records/index.rs`).
    indexes: Mutex<BTreeMap<IpAddr, DiskIndex>>,
    /// How many answers were kept ones, or came from an index.
    answers: AtomicU64,
}

impl KeptReads {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<IpAddr, DiskRead>> {
        self.reads
            .lock()
            .expect("Mutex poisoned: prior task panicked")
    }

    pub(super) fn indexes(&self) -> MutexGuard<'_, BTreeMap<IpAddr, DiskIndex>> {
        self.indexes
            .lock()
            .expect("Mutex poisoned: prior task panicked")
    }

    /// Whether the answer that comes now is one to check against a new read.
    pub(super) fn is_checked(&self) -> bool {
        let answers = self.answers.fetch_add(1, Ordering::Relaxed);
        cfg!(test) || answers.is_multiple_of(CHECKED)
    }

    /// What `field` keeps for the disk of `ip`, from `read` when the disk
    /// changed since or nothing is kept.
    pub(super) fn get<T: PartialEq + std::fmt::Debug>(
        &self,
        state: &StorageState,
        ip: IpAddr,
        field: impl Fn(&mut DiskRead) -> &mut Option<Arc<T>>,
        read: impl Fn() -> T,
    ) -> Arc<T> {
        let version = state.disk_version(ip);
        let kept = self
            .lock()
            .get_mut(&ip)
            .filter(|kept| kept.version == version)
            .and_then(|kept| field(kept).clone());
        if let Some(value) = kept {
            if self.is_checked() {
                assert_eq!(*value, read(), "the kept read of the disk of {ip} is old");
            }
            return value;
        }
        // The lock is free during the read, which may ask for a kept one.
        let value = Arc::new(read());
        let mut reads = self.lock();
        if reads.get(&ip).is_none_or(|kept| kept.version != version) {
            reads.insert(
                ip,
                DiskRead {
                    version,
                    marks: None,
                    now: None,
                    damage: None,
                },
            );
        }
        if let Some(kept) = reads.get_mut(&ip) {
            *field(kept) = Some(Arc::clone(&value));
        }
        value
    }
}

//! Journal example: `moonpool-journal` under crash attrition and every
//! storage fault a disk can make.
//!
//! A single [`JournalNode`] owns a CLSTORE journal on its simulated disk. On
//! every boot it opens the journal (running the recovery scan), checks what
//! it reports against the ledger of acknowledged writes, and then commits
//! batches until attrition crashes it again: entries at positions in any
//! order (a lagging replica's fill-in), overwrites, tombstones, floor raises
//! and metainfo. The [`chain`](crate::journal_chain) node writes a hash chain
//! on the same disks.
//!
//! The disk runs `Chaos::Storage(Random)` with every family but a failed
//! disk: crash physics, lost directory entries, failed syncs, short
//! transfers, and also rot, EIO, misdirected and phantom writes, which
//! damage data a lone node has no second copy of. A [`JournalStrike`]
//! injector adds aimed double faults: it rots a hint record and its entry
//! in the last acknowledged batch (or every hint and the first entry of it,
//! or, for a batch wider than one hint block, its first hint block and its
//! first entry header), then crashes the node.
//!
//! A lone node cannot repair such damage, so the check is not "nothing is
//! lost". It is the **reporting oracle**: the journal never hides damage.
//! For each acknowledged `(position, id)`, after every open, one of these
//! holds:
//!
//! - the replay returns the exact payload;
//! - the replay returns `ReadError::Damaged` with that position and that id;
//! - the open refuses with an evidence variant of `OpenError`.
//!
//! A running journal may refuse too: strikes also damage both copies of a
//! write while the journal runs, before a read and before a commit. A read, a
//! commit or a merge then answers `DoubleFault` with a key. The judge accepts
//! it only when that key is live and the disk may have lost its hint record
//! and its entry; a commit that answers it must have changed nothing. The
//! node then rebuilds the journal from the ledger, as a replica does from its
//! peers.
//!
//! The journal must never return other bytes, an older id as the current
//! one, or nothing. For a write that was not acknowledged, absent, old and
//! new are all correct; a mixed payload is not, and neither is part of a
//! batch: a batch is whole or absent. A put of it that answers `DoubleFault`
//! is reported, not missing, but only when the disk shows both copies of the
//! write there damaged. One case is allowed to forget, on the
//! faulty disk only: the last batch, when nothing else proves it durable
//! (no metainfo change in its commit and no open since) and a strike rotted
//! its hint records. A crash in the middle of its commit leaves the same
//! bytes, so the journal drops it, and its positions may read as they were
//! before it.
//!
//! Now and then the node merges the oldest pairs or scrubs a stretch of the
//! journal instead of committing, with a random budget (`maintain`).
//! Neither changes what a position holds, so nothing is in flight and no
//! exception is added: a crash anywhere in them must keep every
//! acknowledged entry. After each, in the same life, the journal must hold
//! exactly the acknowledged positions, each read as its value or, on the
//! faulty disk, reported damaged under its acknowledged id. A merge must also
//! free what it promises: with no limit on its budget and no damage it leaves
//! none of the old pairs, and the directory then, as after every open, holds
//! the files of the live pairs and no other.
//!
//! On every seed the journal's [`COPY_FLIP`](moonpool_journal::COPY_FLIP)
//! site flips one bit of one merge copy between the merge's read and its
//! commit, as failing memory would. The merge must refuse the copy
//! (`CommitError::CopyChanged`) before it writes anything: the same check
//! that follows every merge then finds each acknowledged entry with its
//! exact value, on the honest disk too, and the next commit finds the
//! journal usable. A merge that gave the changed bytes a fresh checksum
//! would hand them out as the acknowledged value; one that wrote them under
//! the old checksum would report damage on the honest disk.
//!
//! What the node does with a report is a replication layer's job, played
//! from the ledger as a peer would: a damaged acknowledged entry is written
//! again, a damaged entry that was never acknowledged is cleared, and a
//! refused open makes the node rebuild its journal from the ledger.
//!
//! A failed sync is an operating error, not a verdict: the batch it covered
//! was never acknowledged. After a failed writeback (fsyncgate) the page
//! cache still holds bytes the disk never got, and a retried sync reports
//! success for them. Reading the device, not the cache, is the journal's
//! duty at every open, so the node does not protect it: on an I/O error it
//! draws between opening the journal again in place, dying with the page
//! cache kept ([`RebootKind::KillKeepCache`]) and losing power. (Until
//! November 2026 the node always lost power here. That hid a journal that
//! read a failed commit back from the cache: the simulation had found it,
//! and the node was changed instead of the journal.)
//!
//! # Three disks
//!
//! The reporting oracle cannot tell damage the disk made from damage the
//! journal made: with rot always possible, every report is plausible. So the
//! binary runs the node on three disks ([`Disk`]):
//!
//! - [`Disk::Faulty`]: every family but a failed disk, and the strikes. The
//!   reporting oracle above.
//! - [`Disk::Honest`]: only the families that never change bytes a sync
//!   reported durable ([`Disk::faults`]): crashes with their torn, lost and
//!   shorn sectors, failed writes, syncs and writebacks, short transfers, lost
//!   directory entries, slow disks. No strike. On this disk nothing explains
//!   damage, so the oracle is strict: every read returns its entry, nothing
//!   is reported damaged, an open never refuses, and the last batch is never
//!   dropped.
//! - [`Disk::Keyed`]: the honest disk's families and the [`KeyStrike`]s,
//!   which damage bytes picked from the records the journal declared
//!   (`JournalConfig::shard`). The simulator's count of that damage, in
//!   records, bounds the journal: no whole copy lost, no refused open, and
//!   damage reported only on the records it counts. The node also damages a
//!   write while the store runs: a merge refuses only a live write whose two
//!   copies the disk shows damaged.
//!
//! The journal declares its puts on every disk: after each commit, on the
//! honest and keyed disks, the bytes of each put carry the key of its
//! position.
//!
//! On half of the seeds the disk fills up now and then, on every one of the
//! three: see [`journal_space`](crate::journal_space).
//!
//! The ledger lives in the iteration's [`StateHandle`](moonpool_sim::StateHandle),
//! so it survives the reboots that the node's memory does not.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Range, RangeInclusive};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_journal::{
    BLOCK, CommitError, Durable, ID_SIZE, INLINE_KEY, Id, JournalConfig, JournalId, MERGE_BATCH,
    OpenError, RECORD_SIZE, Recovery,
};
use moonpool_journal::{Layout, Merge, ReadError, Region, Scrub, ScrubError, State};
use moonpool_sim::{
    FaultContext, FaultFocus, FaultInjector, OpenOptions, Process, RandomProvider, RebootKind,
    RecordCopy, RecordDamage, SimContext, SimulationResult, StorageFault, StorageFaultMask,
    StorageFile, StorageProvider, TimeProvider, Workload, assert_always, assert_reachable,
    assert_sometimes, assert_unreachable,
};

use crate::journal_edges::Edges;
use crate::journal_space::{Before, check_no_space, is_full, make_room};
use crate::journal_store::{Keys, Ops, Store, stamp_of};
use crate::support::{invalid_state, unless_shutdown};

/// The journal's directory on the node's disk.
const DIR: &str = "wal";

/// The shard the journal declares its puts in (`JournalConfig::shard`):
/// the simulator keeps a key on the bytes of each position.
pub(crate) const SHARD: &str = "journal";

/// The journal's identity.
const ID: JournalId = JournalId(0x006A_6F75_726E_616C);

/// The [`StateHandle`](moonpool_sim::StateHandle) key the ledger lives under.
const LEDGER: &str = "journal_ledger";

/// How long the workload keeps the run going; attrition stops at the
/// builder's `chaos_duration`, and the rest is a quiet tail.
pub const RUN_FOR: Duration = Duration::from_secs(40);

/// Positions are drawn in this window above the floor, in any order.
const WINDOW: u64 = 96;

/// Hint records in one hint block. A batch of more puts than this has its
/// hint records in more than one block: a [`JournalStrike`] can rot its
/// first block and leave records that still witness it.
const RECORDS_PER_BLOCK: usize = BLOCK / RECORD_SIZE;

/// The bytes of an entry's header, at its start.
const ENTRY_HEADER: u64 = 72;

/// The path of pair `number`'s hint file, as `moonpool-journal` names it.
fn hint_path(number: u64) -> String {
    format!("{DIR}/{number:020}.hint")
}

/// A count or offset as a disk offset.
pub(crate) fn u64_of(n: usize) -> u64 {
    u64::try_from(n).expect("a usize fits in a u64")
}

/// Pairs that roll every 64 KiB, so a run rolls over many pairs and the
/// floor deletes them.
pub(crate) fn config() -> JournalConfig {
    JournalConfig {
        shard: Some(SHARD.to_string()),
        ..JournalConfig::small()
    }
}

/// [`config`] with a stretch drawn for one opening: a few writes, or half of
/// a pair. The disk does not depend on it.
fn config_now(ctx: &SimContext) -> JournalConfig {
    JournalConfig {
        stretch: [1, 4 << 10, 32 << 10][ctx.random().random_range(0..3)],
        ..config()
    }
}

/// A value at a position.
pub(crate) type Value = (Id, Vec<u8>);

/// Values at positions.
pub(crate) type Positions = Vec<(u64, Value)>;

/// The batch in flight: any part of it may survive a crash.
#[derive(Clone, Default)]
pub(crate) struct Pending {
    pub(crate) puts: Vec<(u64, Value)>,
    pub(crate) clears: Vec<RangeInclusive<u64>>,
    pub(crate) floor: Option<u64>,
    pub(crate) meta: Option<Vec<u8>>,
    /// What a repair batch clears that nothing acknowledged: an entry
    /// reported damaged (its payload empty here) or the rest of a chain
    /// after it. Until the batch lands, each may read as before.
    pub(crate) cleared: Positions,
    /// The commit failed with `Durable::No`: the journal promised that
    /// nothing of it reached the disk.
    pub(crate) known_absent: bool,
}

impl Pending {
    /// Whether this batch, landed, leaves `position` empty: a dropped
    /// batch leaves it as it was, so only its clears and floor excuse an
    /// acknowledged position that reads as nothing.
    fn may_empty(&self, position: u64) -> bool {
        self.clears.iter().any(|r| r.contains(&position))
            || self.floor.is_some_and(|f| position < f)
    }

    /// The batch that commits it.
    pub(crate) fn batch(&self) -> Ops {
        let mut batch = Ops::new();
        for (position, (id, payload)) in &self.puts {
            batch.put(*position, *id, payload.clone());
        }
        for range in &self.clears {
            let (start, end) = (*range.start(), *range.end());
            // The same positions under every form of bound, drawn from the
            // range: the journal must read each back the same. (No
            // position lies between two neighbours, and the byte keys of
            // the example keep that: nothing else is ever written.)
            let excluded = std::ops::Bound::Excluded;
            let included = std::ops::Bound::Included;
            match (start ^ end) % 4 {
                // A clear to the last position, unbounded.
                _ if end == u64::MAX && start % 2 == 0 => batch.clear(start.., start),
                1 if start > 0 => batch.clear((excluded(start - 1), included(end)), end),
                2 if end < u64::MAX => batch.clear((included(start), excluded(end + 1)), start),
                3 if start > 0 && end < u64::MAX => {
                    batch.clear((excluded(start - 1), excluded(end + 1)), 0)
                }
                _ => batch.clear(range.clone(), u64::MAX),
            };
        }
        if let Some(floor) = self.floor {
            batch.truncate_prefix(floor);
        }
        if let Some(meta) = &self.meta {
            batch.set_meta(meta.clone());
        }
        batch
    }

    /// The value this batch leaves at `position`: its last put there. An
    /// earlier put at the same position is replaced and never lands.
    fn put_at(&self, position: u64) -> impl Iterator<Item = &Value> {
        self.puts
            .iter()
            .rev()
            .find(|(p, _)| *p == position)
            .map(|(_, v)| v)
            .into_iter()
    }
}

/// The last acknowledged batch, as far as the oracle needs it.
#[derive(Clone, Default)]
struct LastBatch {
    /// Something besides its own hints proves it durable (its commit
    /// changed the metainfo, or an open fenced it): two faults on it are
    /// evidence, never a crash.
    witnessed: bool,
    /// What each position it touched held before it: where it may read
    /// when the batch is voided.
    before: BTreeMap<u64, Option<Value>>,
}

impl LastBatch {
    /// This batch as the oracle of `disk` judges it. Only two faults on the
    /// last batch look like a crash in its commit: an honest disk makes
    /// none, and on the keyed disk two faults on one record cost the whole
    /// copy. Where the disk shows no such damage, nothing is voided.
    fn on(&self, disk: Disk, allowed: &Allowed) -> Self {
        Self {
            witnessed: self.witnessed || !disk.may_refuse(allowed),
            before: self.before.clone(),
        }
    }

    /// Whether `position` may read as `value` (`None`: nothing) because the
    /// last batch was voided: exactly as before it. (A commit that deletes
    /// pairs writes the metainfo, so it is witnessed and never voided.)
    fn may_read_as(&self, position: u64, value: Option<&Value>) -> bool {
        !self.witnessed
            && self
                .before
                .get(&position)
                .is_some_and(|before| before.as_ref() == value)
    }

    /// The value under `id` that `position` held before a dropped last
    /// batch.
    fn before_as(&self, position: u64, id: &Id) -> Option<&Value> {
        if self.witnessed {
            return None;
        }
        self.before
            .get(&position)
            .and_then(Option::as_ref)
            .filter(|(i, _)| i == id)
    }

    /// Whether `id` at `position` may be reported damaged because the last
    /// batch was voided and the entry before it is damaged.
    fn may_be_damaged_as(&self, position: u64, id: &Id) -> bool {
        !self.witnessed
            && self
                .before
                .get(&position)
                .is_some_and(|before| before.as_ref().is_some_and(|(i, _)| i == id))
    }
}

/// Where [`JournalStrike`] aims: the hint records and entries of the
/// last acknowledged batch.
#[derive(Clone)]
pub(crate) struct Target {
    /// Each put's hint and entry, in the batch's order.
    pub(crate) puts: Vec<Put>,
    /// The batch holds only puts, so `puts` names every hint of it.
    pub(crate) puts_only: bool,
}

/// Bytes of one file.
#[derive(Clone, Debug)]
pub(crate) struct Spot {
    pub(crate) path: String,
    pub(crate) bytes: std::ops::Range<u64>,
}

/// Where a put lives, as the journal declared it to the simulator: its
/// hint record and its entry, the two locations of its record.
#[derive(Clone, Debug)]
pub(crate) struct Put {
    pub(crate) record: Spot,
    pub(crate) entry: Spot,
}

impl Put {
    /// The put of a record copy of the journal's shard.
    fn of(copy: &RecordCopy) -> Option<Self> {
        let spot = |index: usize| {
            copy.locations.get(index).map(|(path, bytes)| Spot {
                path: path.clone(),
                bytes: bytes.clone(),
            })
        };
        // The hint record first and the entry last; a long key's copy in
        // the key area sits between them.
        Some(Self {
            record: spot(0)?,
            entry: spot(copy.locations.len().checked_sub(1)?)?,
        })
    }
}

/// The record copies of the journal's shard on this process's disk, by
/// position.
fn copies(ctx: &SimContext) -> BTreeMap<u64, RecordCopy> {
    copies_of(ctx, SHARD)
}

/// The record copies of `shard` on this process's disk, by record.
fn copies_of(ctx: &SimContext, shard: &str) -> BTreeMap<u64, RecordCopy> {
    ctx.storage()
        .record_copies()
        .unwrap_or_default()
        .into_iter()
        .filter(|copy| copy.shard == shard)
        .map(|copy| (copy.id, copy))
        .collect()
}

/// The newest copy of each record of `shard` that a journal of this process
/// declared, as far as this function saw it: call it after each write. A copy
/// that faults ruined leaves [`copies_of`], or an older one takes its place
/// there, but the journal still means the newest one.
pub(crate) fn newest_copies(ctx: &SimContext, shard: &str) -> BTreeMap<u64, RecordCopy> {
    let known = format!("newest_copies/{}/{shard}", ctx.my_ip());
    let mut newest: BTreeMap<u64, RecordCopy> = ctx.state().get(&known).unwrap_or_default();
    for (record, copy) in copies_of(ctx, shard) {
        let known = newest.entry(record).or_insert_with(|| copy.clone());
        if copy.declaration > known.declaration {
            *known = copy;
        }
    }
    ctx.state().publish(&known, newest.clone());
    newest
}

/// Whether both copies of the identity of a live write are damaged now, so
/// that a running journal may answer `DoubleFault` for its key of `key_len`
/// bytes. One is its hint record, and its key in the key area when it has one
/// there. The other is the header and the key of its entry. Where they are
/// comes from what the journal declared when it wrote them.
///
/// A place is damaged when a read of it surely shows damage, or when the
/// disk does not hold the record there: a crash kept the write of it from
/// the disk (a hint record that an open writes back after its fence), and
/// the bytes there are whatever was before, with no key of the record.
pub(crate) fn identity_lost(
    ctx: &SimContext,
    (shard, record): (&str, u64),
    key_len: usize,
) -> bool {
    let disk = ctx.storage();
    let holds = |path: &str, at: u64| {
        let found = disk.record_at(path, at).ok().flatten();
        found.is_some_and(|(of, id)| of == shard && id == record)
    };
    let bad = |path: &str, bytes: Range<u64>| {
        disk.reads_wrong(path, &bytes).unwrap_or(false) || !bytes.clone().all(|at| holds(path, at))
    };
    let newest = newest_copies(ctx, shard);
    let places = newest.get(&record).map(|copy| copy.locations.as_slice());
    places
        .and_then(<[_]>::split_last)
        .is_some_and(|((entry, at), hint)| {
            let identity = at.start..at.start + ENTRY_HEADER + u64_of(key_len);
            // The hint record, then the key in the key area. What follows them
            // to the end of their block is declared with them.
            let lens = [u64_of(RECORD_SIZE), u64_of(key_len)];
            let hint_bad = hint
                .iter()
                .zip(lens)
                .any(|((path, at), len)| bad(path, at.start..at.end.min(at.start + len)));
            hint_bad && bad(entry, identity)
        })
}

/// The [`StateHandle`](moonpool_sim::StateHandle) key of the strike's target.
const TARGET: &str = "journal_target";

/// The last acknowledged batch of whichever node runs, for the strike.
#[derive(Clone, Default)]
pub(crate) struct Targets(Arc<Mutex<Option<Target>>>);

impl Targets {
    /// The iteration's target slot, published on first use.
    pub(crate) fn shared(state: &moonpool_sim::StateHandle) -> Self {
        if let Some(targets) = state.get::<Self>(TARGET) {
            return targets;
        }
        let targets = Self::default();
        state.publish(TARGET, targets.clone());
        targets
    }

    /// Aim the next strike at `target`, or at nothing.
    pub(crate) fn set(&self, target: Option<Target>) {
        *self
            .0
            .lock()
            .expect("target lock poisoned: prior task panicked") = target;
    }

    fn take(&self) -> Option<Target> {
        self.0
            .lock()
            .expect("target lock poisoned: prior task panicked")
            .take()
    }
}

/// What the node has acknowledged, shared across its reboots.
#[derive(Clone, Default)]
pub struct Ledger(Arc<Mutex<LedgerState>>);

/// A write that a strike may damage while the store runs: where the copy of
/// `position` was when the node looked last. It may be dead since.
#[derive(Clone)]
struct Noted {
    position: u64,
    at: Layout,
}

#[derive(Default)]
struct LedgerState {
    acked: BTreeMap<u64, Value>,
    floor: u64,
    meta: Vec<u8>,
    pending: Option<Pending>,
    /// The number of the last batch in the journal when `pending` started.
    last_batch_before: u64,
    last: LastBatch,
    /// A rebuild from the ledger is under way: the disk holds part of it.
    rebuilding: bool,
    /// The node is writing damaged entries again: a crash, or an I/O
    /// error and the crash it brings, may cut it.
    rewriting: bool,
    /// Commits so far: each one's version makes its values unique.
    version: u64,
    /// What the keyed disk may show as damage.
    allowed: Allowed,
    /// The write that the next strike on the running store may damage.
    noted: Option<Noted>,
    /// The entry of a dead write whose two copies a strike damaged.
    lost_dead: Option<Region>,
    /// A live position that a strike damaged: the next batch may put the one
    /// beside it, which cuts the run of both.
    struck: Option<u64>,
}

impl LedgerState {
    /// An acknowledged batch: it is durable.
    fn ack(&mut self, pending: Pending) {
        let mut before = BTreeMap::new();
        for (position, _) in &pending.puts {
            before.insert(*position, self.acked.get(position).cloned());
        }
        for range in pending.clears.iter().filter(|r| !r.is_empty()) {
            // `BTreeMap::range` panics on an empty inclusive range.
            for (position, value) in self.acked.range(range.clone()) {
                before.insert(*position, Some(value.clone()));
            }
        }
        self.last = LastBatch {
            // The commit writes the metainfo only when it changes it or
            // raises the floor: a floor at or below the one in force
            // writes nothing more than the batch.
            witnessed: pending.meta.is_some() || pending.floor.is_some_and(|f| f > self.floor),
            before,
        };
        // A put at `u64::MAX` that an earlier batch made durable: a clear
        // of this batch must hide it in an older pair.
        let held_last = self.acked.contains_key(&u64::MAX);
        for (position, value) in pending.puts {
            self.acked.insert(position, value);
        }
        for range in pending.clears {
            if held_last && range.contains(&u64::MAX) {
                assert_reachable!("journal edge: a clear removes an earlier put at u64::MAX");
            }
            self.acked.retain(|p, _| !range.contains(p));
        }
        if let Some(floor) = pending.floor {
            if floor > self.floor {
                assert_reachable!("the node raised its floor");
            }
            self.floor = self.floor.max(floor);
        }
        if let Some(meta) = pending.meta {
            self.meta = meta;
        }
        let floor = self.floor;
        self.acked.retain(|p, _| *p >= floor);
        self.pending = None;
    }
}

impl Ledger {
    /// The iteration's ledger, published on first use.
    pub(crate) fn shared(state: &moonpool_sim::StateHandle) -> Self {
        if let Some(ledger) = state.get::<Self>(LEDGER) {
            return ledger;
        }
        let ledger = Self::default();
        state.publish(LEDGER, ledger.clone());
        ledger
    }

    fn with<T>(&self, f: impl FnOnce(&mut LedgerState) -> T) -> T {
        f(&mut self
            .0
            .lock()
            .expect("ledger lock poisoned: prior task panicked"))
    }

    /// `pending` is in flight from here on, on top of batch `last_batch`:
    /// the number before the commit, because a commit that fails late has
    /// already counted its own batch.
    pub(crate) fn start(&self, pending: Pending, last_batch: u64) {
        self.with(|state| {
            state.pending = Some(pending);
            state.last_batch_before = last_batch;
        });
    }

    /// The commit of `pending`, in flight since [`start`](Self::start),
    /// answered. Nothing of a batch refused for want of room landed: it is
    /// not in flight any more. A failed commit stays in flight until the
    /// next open, and with `Durable::No` it is known absent.
    ///
    /// # Errors
    /// The answer's error.
    pub(crate) fn finish(
        &self,
        pending: Pending,
        answer: Result<(), CommitError>,
    ) -> Result<(), CommitError> {
        self.with(|state| match &answer {
            Ok(()) => state.ack(pending),
            Err(CommitError::NoSpace { .. }) => state.pending = None,
            Err(CommitError::Io {
                durable: Durable::No,
                ..
            }) => {
                if let Some(pending) = state.pending.as_mut() {
                    pending.known_absent = true;
                }
            }
            Err(_) => {}
        });
        answer
    }

    /// On the keyed disk, once a reconcile made the ledger hold what the
    /// disk holds (the damage an earlier open saw is adopted or repaired):
    /// only what the disk still shows may cost anything from here, so a
    /// strike that once cost the whole copy does not excuse every later
    /// loss.
    fn adopt_damage(&self, ctx: &SimContext) {
        if let Ok(damage) = ctx.storage().record_damage() {
            let keys = Keys::shared(ctx);
            self.with(|state| {
                state.allowed = Allowed::default();
                state.allowed.add(&damage, keys);
            });
        }
    }

    /// What the keyed disk may show as damage now.
    pub(crate) fn allowed(&self) -> Allowed {
        self.with(|state| state.allowed.clone())
    }

    /// The acknowledged positions, floor and metainfo.
    pub(crate) fn view(&self) -> (BTreeMap<u64, Value>, u64, Vec<u8>) {
        self.with(|state| (state.acked.clone(), state.floor, state.meta.clone()))
    }

    /// How many positions hold an acknowledged value.
    #[must_use]
    pub fn acked_len(&self) -> usize {
        self.with(|state| state.acked.len())
    }
}

/// Why one opening of the journal ended.
#[derive(Debug)]
pub(crate) enum Ended {
    Open(OpenError),
    Commit(CommitError),
}

/// The disk the node runs on, which decides how strict the oracle is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disk {
    /// Every fault family but a failed disk, and the [`JournalStrike`]s:
    /// the journal must report damage, never hide it.
    Faulty,
    /// Only the families that never change bytes a sync reported durable:
    /// the journal must report no damage on acknowledged data at all.
    Honest,
    /// The honest disk's families, and the [`KeyStrike`]s, which damage
    /// bytes picked from the records the journal declared: the keys are
    /// true. Before each open the node asks the simulator what the disk
    /// shows, counted in records ([`RecordDamage`]). When no whole copy is
    /// lost, the open never refuses and the journal reports damage only on
    /// the positions whose record the disk shows damaged.
    Keyed,
}

impl Disk {
    /// The storage fault families this disk allows.
    #[must_use]
    pub const fn faults(self) -> StorageFaultMask {
        let all = StorageFaultMask::all().without(StorageFault::DiskFailure);
        match self {
            Self::Faulty => all,
            // Rot, misdirected and phantom writes damage durable bytes, bytes
            // that read wrong for some boots count as damaged meanwhile, and
            // so does a read that fails with EIO: it is a latent sector
            // error, which stays until the sector is written again, and the
            // journal counts its blocks as damaged. A write that fails with
            // EIO changes no durable byte, so the honest disk keeps it.
            Self::Honest | Self::Keyed => all
                .without(StorageFault::Corruption)
                .without(StorageFault::WrongReads)
                .without(StorageFault::ReadEio)
                .without(StorageFault::Misdirect)
                .without(StorageFault::PhantomWrite),
        }
    }
}

impl Disk {
    /// Whether the journal may report `position` damaged.
    fn may_damage(self, allowed: &Allowed, position: u64) -> bool {
        match self {
            Self::Faulty => true,
            Self::Honest => false,
            Self::Keyed => allowed.whole || allowed.holds(position),
        }
    }

    /// Whether an open may refuse on evidence: the damage costs the whole
    /// copy.
    fn may_refuse(self, allowed: &Allowed) -> bool {
        match self {
            Self::Faulty => true,
            Self::Honest => false,
            Self::Keyed => allowed.whole,
        }
    }

    /// Whether a scrub may find a double fault: the damage that the disk
    /// shows now costs the whole copy.
    fn may_refuse_now(self, ctx: &SimContext) -> bool {
        match self {
            Self::Faulty => true,
            Self::Honest => false,
            Self::Keyed => shown(ctx).is_some_and(|damage| damage.costs_copy_of(SHARD)),
        }
    }

    /// Whether a running journal may refuse the live write at `position`,
    /// whose key has `key_len` bytes ([`identity_lost`]).
    fn may_lose(self, ctx: &SimContext, position: u64, key_len: usize) -> bool {
        match self {
            Self::Faulty => true,
            Self::Honest => false,
            Self::Keyed => {
                let record = Keys::shared(ctx).record_id(position);
                identity_lost(ctx, (SHARD, record), key_len)
            }
        }
    }
}

/// The damage that the disk shows now, or `None` once the run has ended.
fn shown(ctx: &SimContext) -> Option<RecordDamage> {
    ctx.storage().record_damage().ok()
}

/// On the keyed disk: the damage the simulator showed, counted in records,
/// at each open since the journal was last rebuilt from the ledger, and the
/// records damaged while the store ran.
#[derive(Clone, Debug, Default)]
pub(crate) struct Allowed {
    /// The records the disk showed damaged, by the id the journal declared.
    ids: BTreeSet<u64>,
    /// The disk showed damage that costs the whole copy, at an open.
    whole: bool,
    /// What the journal is keyed by: how a position names its record.
    keys: Option<Keys>,
}

impl Allowed {
    /// Add what the disk shows now, for a journal keyed by `keys`.
    fn add(&mut self, damage: &RecordDamage, keys: Keys) {
        self.whole |= damage.costs_copy_of(SHARD);
        self.add_records(damage, keys);
    }

    /// Add the records that the disk shows damaged now, and no whole copy:
    /// two faults on a write that nobody wants cost a running store nothing.
    fn add_records(&mut self, damage: &RecordDamage, keys: Keys) {
        self.keys = Some(keys);
        self.ids.extend(
            damage
                .damaged
                .iter()
                .filter(|(shard, _)| shard == SHARD)
                .map(|(_, id)| *id),
        );
    }

    /// Whether the disk showed any damage.
    fn any(&self) -> bool {
        self.whole || !self.ids.is_empty()
    }

    /// Whether the disk showed the record of `position` damaged.
    fn holds(&self, position: u64) -> bool {
        self.keys
            .is_some_and(|keys| self.ids.contains(&keys.record_id(position)))
    }
}

/// What a node writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Writer {
    /// Random positions, overwrites, tombstones: [`draw`].
    Random,
    /// A hash chain at sequential positions: [`crate::journal_chain`].
    Chain,
}

/// The node that owns the journal, on its [`Disk`].
pub struct JournalNode(pub Disk);

#[async_trait]
impl Process for JournalNode {
    fn name(&self) -> &'static str {
        "journal_node"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let ledger = Ledger::shared(ctx.state());
        let disk = self.0;
        loop {
            let Some(life) =
                unless_shutdown(ctx, Box::pin(live(ctx, &ledger, (disk, Writer::Random)))).await
            else {
                return Ok(());
            };
            react(ctx, life).await?;
        }
    }
}

/// After one opening ended: an I/O error poisons the journal, and the page
/// cache may hold bytes a failed writeback never wrote. The next open must
/// not trust them, whatever the node does now, so the node draws what it
/// does: open again in place (`Ok`), or die and never return here. Any
/// other error fails the run.
pub(crate) async fn react(ctx: &SimContext, ended: Ended) -> SimulationResult<()> {
    match ended {
        Ended::Open(OpenError::Io(_)) | Ended::Commit(CommitError::Io { .. }) => {
            let reaction = ctx.random().random_range(0..3);
            assert_sometimes!(
                reaction < 2,
                "after an I/O error the next open found the page cache kept"
            );
            let kind = match reaction {
                0 => {
                    assert_reachable!("an I/O error made the node reopen in place");
                    return Ok(());
                }
                1 => {
                    assert_reachable!("an I/O error made the node die, cache kept");
                    RebootKind::KillKeepCache
                }
                _ => {
                    assert_reachable!("an I/O error made the node lose power");
                    RebootKind::Crash
                }
            };
            let delay = Duration::from_millis(ctx.random().random_range(10..200));
            ctx.crash_self(kind, Some(delay))?;
            // The kill lands before the next storage completion.
            std::future::pending::<()>().await;
            Ok(())
        }
        Ended::Commit(CommitError::NoSpace { .. }) => {
            // Only a rebuild ends here: it starts over once the disk has
            // room again.
            assert_reachable!("a rebuild found the disk full");
            let wait = Duration::from_millis(ctx.random().random_range(50..500));
            let _ = ctx.time().sleep(wait).await;
            Ok(())
        }
        Ended::Open(error) => Err(invalid_state(format!("journal open failed: {error}"))),
        Ended::Commit(error) => Err(invalid_state(format!("journal commit failed: {error}"))),
    }
}

/// One opening of the journal: recover and check it, then write until an
/// error ends it.
pub(crate) async fn live(
    ctx: &SimContext,
    ledger: &Ledger,
    (disk, writer): (Disk, Writer),
) -> Ended {
    if ledger.with(|state| state.rebuilding) {
        return match rebuild(ctx, ledger).await {
            Ok(journal) => run(ctx, journal, ledger, (disk, writer)).await,
            Err(ended) => ended,
        };
    }
    let (mut journal, recovery) = match open(ctx, disk).await {
        Opened::Journal(journal, recovery) => (*journal, recovery),
        Opened::Refused => {
            return match rebuild(ctx, ledger).await {
                Ok(journal) => run(ctx, journal, ledger, (disk, writer)).await,
                Err(ended) => ended,
            };
        }
        Opened::Ended(ended) => return ended,
    };
    note_recovery(ctx, &recovery).await;
    if let Err(error) = reconcile(ctx, &mut journal, ledger, (disk, writer)).await {
        match outlive(ctx, journal, ledger, disk, Ended::Commit(error)).await {
            Ok(rebuilt) => journal = rebuilt,
            Err(ended) => return ended,
        }
    }
    run(ctx, journal, ledger, (disk, writer)).await
}

/// A running journal answered `ended`. When a live write lost both copies of
/// its identity, the node rebuilds the journal from the ledger, as after an
/// open that refuses: the next one would. Anything else ends the opening.
async fn outlive(
    ctx: &SimContext,
    journal: Store,
    ledger: &Ledger,
    disk: Disk,
    ended: Ended,
) -> Result<Store, Ended> {
    let Ended::Commit(CommitError::DoubleFault { key: position }) = ended else {
        return Err(ended);
    };
    // What the ledger says is live, not only what the journal says.
    let written = ledger.with(|state| {
        let in_flight = state.pending.iter().flat_map(|batch| &batch.puts);
        state.acked.contains_key(&position) || in_flight.into_iter().any(|(at, _)| *at == position)
    });
    let live = written && journal.positions().iter().any(|(at, _)| *at == position);
    assert_always!(
        live && disk.may_lose(ctx, position, journal.key_len(position)),
        "a running journal refuses only a live write whose two copies are damaged (on an honest disk, never)",
        { "position" => position, "live" => live }
    );
    rebuild(ctx, ledger).await
}

/// What [`open`] found.
pub(crate) enum Opened {
    /// The journal, recovered (or created).
    Journal(Box<Store>, Recovery),
    /// The open refused on evidence of damage: rebuild from the ledger.
    Refused,
    /// An I/O error, or an error that is not evidence.
    Ended(Ended),
}

/// Open the journal, or create it in an empty directory, and judge a
/// refusal: evidence only on the faulty disk.
pub(crate) async fn open(ctx: &SimContext, disk: Disk) -> Opened {
    crate::journal_edges::at_boot(ctx, &Edges::shared(ctx), DIR, ID).await;
    let provider = ctx.storage().clone();
    let ledger = Ledger::shared(ctx.state());
    let keys = Keys::shared(ctx);
    if disk == Disk::Keyed {
        // What the disk shows, counted in records, before the open reads
        // it: the open may refuse only damage that costs the whole copy,
        // and report only the records it shows damaged.
        match provider.record_damage() {
            Ok(damage) => ledger.with(|state| {
                state.allowed.add(&damage, keys);
                state.noted = None;
                state.lost_dead = None;
                state.struck = None;
            }),
            Err(error) => return Opened::Ended(Ended::Open(OpenError::Io(error))),
        }
    }
    if is_full(ctx)
        && provider
            .exists(&format!("{DIR}/meta"))
            .await
            .unwrap_or(false)
    {
        assert_reachable!("an open found less room than a new pair needs");
    }
    let opened = match Store::open(provider.clone(), (DIR, ID, config_now(ctx)), keys).await {
        Ok(Some(found)) => Ok(found),
        Err(OpenError::Io(error)) if error.kind() == std::io::ErrorKind::StorageFull => {
            // The reserve is there for this, on every disk.
            assert_always!(false, "a journal opens on a full disk");
            Err(OpenError::Io(error))
        }
        Ok(None) => Store::create(provider.clone(), (DIR, ID, config_now(ctx)), keys, b"")
            .await
            .map(|journal| (journal, Recovery::default())),
        Err(error) => Err(error),
    };
    // The open judged the last batch: the records it was told to spare
    // are fair game again.
    let _ = provider.clear_fault_focus();
    match opened {
        Ok((journal, recovery)) => {
            if disk == Disk::Keyed {
                let allowed = ledger.allowed();
                if !allowed.whole && allowed.any() {
                    assert_reachable!("an open on the keyed disk kept the copy past a lost record");
                }
            }
            Opened::Journal(Box::new(journal), recovery)
        }
        Err(error @ OpenError::Io(_)) => Opened::Ended(Ended::Open(error)),
        Err(error) if error.is_evidence() => {
            assert_always!(
                disk.may_refuse(&ledger.allowed()),
                "an open refuses only damage that costs the whole copy (on an honest disk, never)",
                { "error" => error }
            );
            assert_reachable!("an open refused on evidence of damage");
            if matches!(error, OpenError::DoubleFault { .. }) {
                assert_reachable!("an open refused a double fault");
            }
            Opened::Refused
        }
        Err(error) => {
            assert_always!(false, "an open either recovers or refuses on evidence", {
                "error" => error
            });
            Opened::Ended(Ended::Open(error))
        }
    }
}

/// On a disk that changes no durable byte by itself (honest, keyed), the
/// keys are where the journal reads: after a commit, the first byte of
/// each put's hint record and of its entry carries the key of its
/// position. A write the journal left undeclared takes the key off its
/// bytes. (Where the journal reads comes from its own diagnostic,
/// `Journal::layout`: it checks the declarations, it aims nothing.) Where
/// the disk shows damage the check holds nothing: a failed writeback that
/// drops new bytes from the cache takes their keys too. The open's rewrite
/// of rebuilt hints and a scrub's repair have their own tests in
/// `moonpool-journal`: a failed writeback can leave a hint record the
/// journal rebuilt only in memory, with no key on its bytes.
async fn check_keys(
    ctx: &SimContext,
    journal: &mut Store,
    disk: Disk,
    positions: &[u64],
) -> Result<(), CommitError> {
    if disk == Disk::Faulty {
        // A phantom or misdirected write keeps a declared write off its
        // bytes, and the journal finds out only when it reads them.
        return Ok(());
    }
    let provider = ctx.storage();
    let Ok(damage) = provider.record_damage() else {
        return Ok(());
    };
    if damage.costs_copy_of(SHARD) {
        return Ok(());
    }
    let keys = Keys::shared(ctx);
    for &position in positions {
        let record = keys.record_id(position);
        if damage.damaged.contains(&(SHARD.to_string(), record)) {
            continue;
        }
        // An earlier put of the batch at the same position, or a clear.
        let Some(layout) = layout_of(ctx, journal, disk, position).await? else {
            continue;
        };
        let regions = [
            ("hint", Some(&layout.record)),
            ("key", layout.key.as_ref()),
            ("entry", Some(&layout.entry)),
        ];
        for (what, region) in regions.into_iter().filter_map(|(w, r)| Some((w, r?))) {
            let key = provider
                .record_at(&region.path, region.bytes.start)
                .ok()
                .flatten();
            assert_always!(
                key.as_ref()
                    .is_some_and(|(shard, id)| shard == SHARD && *id == record),
                "a commit puts the key of each put on its bytes",
                {
                    "position" => position,
                    "location" => what,
                    "path" => region.path.clone(),
                    "at" => region.bytes.start,
                    "key" => format!("{key:?}")
                }
            );
        }
    }
    Ok(())
}

/// Where `position` lives: `None` when nothing is live there, or when a write
/// before it lost both copies, so that nothing says where its own damaged hint
/// record is.
///
/// # Errors
/// [`CommitError::DoubleFault`] when both copies of the write are lost, for
/// [`outlive`] to judge; an I/O error of the provider.
async fn layout_of(
    ctx: &SimContext,
    journal: &mut Store,
    disk: Disk,
    position: u64,
) -> Result<Option<Layout>, CommitError> {
    match journal.layout(position).await {
        Ok(layout) => Ok(layout),
        Err(ReadError::DoubleFault { key }) => Err(CommitError::DoubleFault { key }),
        Err(ReadError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData => {
            let record = Keys::shared(ctx).record_id(position);
            let hint = copies(ctx).get(&record).and_then(Put::of);
            let hint = hint.map(|put| put.record);
            let excused = match disk {
                Disk::Faulty => true,
                Disk::Honest => false,
                Disk::Keyed => hint.is_some_and(|at| {
                    let wrong = ctx.storage().reads_wrong(&at.path, &at.bytes);
                    wrong.unwrap_or(false)
                }),
            };
            assert_always!(
                excused,
                "the journal knows where each live write lies",
                { "position" => position, "error" => error }
            );
            Ok(None)
        }
        Err(ReadError::Io(error)) => Err(CommitError::Io {
            error,
            durable: Durable::No,
        }),
        Err(error) => {
            assert_always!(false, "a layout is there for each live write", {
                "position" => position, "error" => error
            });
            Ok(None)
        }
    }
}

/// The bytes that the live writes take, from what the ledger holds. Each
/// layout that the journal gives must agree.
async fn live_regions(
    ctx: &SimContext,
    journal: &mut Store,
    ledger: &Ledger,
    disk: Disk,
) -> Result<u64, CommitError> {
    let len = |region: &Region| region.bytes.end - region.bytes.start;
    let mut sum = 0;
    let (acked, ..) = ledger.view();
    for (position, (_, payload)) in acked {
        let key = u64_of(journal.key_len(position));
        let area = if key > u64_of(INLINE_KEY) { key } else { 0 };
        let entry = ENTRY_HEADER + key + u64_of(payload.len());
        // An entry is padded to 8 bytes.
        sum += u64_of(RECORD_SIZE) + area + entry.next_multiple_of(8);
        let Some(at) = layout_of(ctx, journal, disk, position).await? else {
            continue;
        };
        let lens = [
            len(&at.record),
            at.key.as_ref().map_or(0, len),
            len(&at.entry),
        ];
        assert_always!(
            lens == [u64_of(RECORD_SIZE), area, entry],
            "a layout is as long as the write there",
            { "position" => position, "layout" => format!("{at:?}") }
        );
    }
    Ok(sum)
}

/// The journal lists as damaged the keys whose state is corrupt, with the
/// same identity, and no other.
fn check_known_damage(journal: &Store) {
    let known = journal.damaged();
    let corrupt: Vec<(u64, Id)> = journal
        .positions()
        .into_iter()
        .filter_map(|(position, state)| match state {
            State::Corrupt { id, .. } => Some((position, id)),
            State::Live | State::Empty => None,
        })
        .collect();
    assert_always!(
        known == corrupt,
        "the damage a journal lists is that of its corrupt keys",
        { "known" => known.len(), "corrupt" => corrupt.len() }
    );
}

/// The directory holds the metainfo file and the two files of each pair the
/// journal reads, and nothing else: a pair that went took both its files
/// along, also when a crash cut its deletion and the open finished it. The
/// journal's reserve comes and goes.
async fn check_files(ctx: &SimContext, journal: &Store) -> Result<(), Ended> {
    let mut held = ctx
        .storage()
        .list_dir(DIR)
        .await
        .map_err(|error| Ended::Open(OpenError::Io(error)))?;
    held.retain(|name| name != "reserve");
    held.sort_unstable();
    let mut named: Vec<String> = journal
        .pairs()
        .iter()
        .flat_map(|pair| [format!("{pair:020}.data"), format!("{pair:020}.hint")])
        .chain(["meta".to_string()])
        .collect();
    named.sort_unstable();
    assert_always!(
        held == named,
        "the directory holds the files of the live pairs and no other",
        { "held" => format!("{held:?}"), "named" => format!("{named:?}") }
    );
    Ok(())
}

/// Each file of the journal and its size: `None` when an I/O error of the
/// disk hides one.
async fn file_sizes(ctx: &SimContext) -> Option<Vec<(String, u64)>> {
    let mut sizes = Vec::new();
    for name in ctx.storage().list_dir(DIR).await.ok()? {
        let path = format!("{DIR}/{name}");
        let file = ctx.storage().open(&path, OpenOptions::read_only()).await;
        sizes.push((name, file.ok()?.size().await.ok()?));
    }
    sizes.sort_unstable();
    Some(sizes)
}

/// Commit until an error ends it; now and then merge or scrub instead.
async fn run(
    ctx: &SimContext,
    mut journal: Store,
    ledger: &Ledger,
    (disk, writer): (Disk, Writer),
) -> Ended {
    if let Err(ended) = check_files(ctx, &journal).await {
        return ended;
    }
    loop {
        newest_copies(ctx, SHARD);
        let call = Edges::shared(ctx);
        let done = if ctx.random().random_range(0..6) == 0 {
            maintain(ctx, &mut journal, ledger, (disk, writer)).await
        } else if let Some(edge) = call.call(ctx).filter(|_| writer == Writer::Random) {
            let called = crate::journal_edges::call(ctx, &mut journal, ledger, edge).await;
            called.map(|()| Maintained::Kept).map_err(Ended::Commit)
        } else {
            let stepped = strike_and_step(ctx, &mut journal, ledger, (writer, disk)).await;
            stepped.map(|()| Maintained::Kept).map_err(Ended::Commit)
        };
        let rebuilt = match done {
            Ok(Maintained::Kept) => Ok(journal),
            Ok(Maintained::Rebuild) => rebuild(ctx, ledger).await,
            Err(ended) => outlive(ctx, journal, ledger, disk, ended).await,
        };
        match rebuilt {
            Ok(rebuilt) => journal = rebuilt,
            Err(ended) => return ended,
        }
        let pause = Duration::from_millis(ctx.random().random_range(1..20));
        // A sleep only fails at shutdown, which the caller watches for.
        let _ = ctx.time().sleep(pause).await;
    }
}

/// The open refused: rebuild the journal from the ledger, as a node
/// rebuilds from its peers. A crash in the middle leaves `rebuilding` set,
/// and the next boot starts over.
async fn rebuild(ctx: &SimContext, ledger: &Ledger) -> Result<Store, Ended> {
    let (acked, floor, meta) = ledger.with(|state| {
        state.rebuilding = true;
        state.rewriting = false;
        state.pending = None;
        (state.acked.clone(), state.floor, state.meta.clone())
    });
    Targets::shared(ctx.state()).set(None);
    let journal = rebuild_from(ctx, &acked, floor, &meta).await?;
    ledger.with(|state| {
        state.rebuilding = false;
        state.allowed = Allowed::default();
        state.noted = None;
        state.struck = None;
        state.last = LastBatch {
            witnessed: true,
            before: BTreeMap::new(),
        };
    });
    Ok(journal)
}

/// Delete the journal and write `acked`, the floor and the metainfo again,
/// as a node rebuilds from its peers.
pub(crate) async fn rebuild_from(
    ctx: &SimContext,
    acked: &BTreeMap<u64, Value>,
    floor: u64,
    meta: &[u8],
) -> Result<Store, Ended> {
    let provider = ctx.storage().clone();
    let io = |error: std::io::Error| Ended::Open(OpenError::Io(error));
    moonpool_journal::destroy(&provider, DIR)
        .await
        .map_err(io)?;
    let mut journal = Store::create(
        provider,
        (DIR, ID, config_now(ctx)),
        Keys::shared(ctx),
        meta,
    )
    .await
    .map_err(Ended::Open)?;
    for (position, (id, payload)) in acked {
        let mut batch = Ops::new();
        batch.put(*position, *id, payload.clone());
        let before = Before::a_commit(ctx);
        let answer = journal.commit(&batch).await;
        if matches!(answer, Err(CommitError::NoSpace { .. })) {
            check_no_space(ctx, before, std::iter::once(payload.len()));
        }
        answer.map_err(Ended::Commit)?;
    }
    // The floor and the metainfo last: the metainfo records the last batch.
    let mut batch = Ops::new();
    batch.truncate_prefix(floor).set_meta(meta.to_vec());
    journal.commit(&batch).await.map_err(Ended::Commit)?;
    assert_reachable!("a node rebuilt its journal from the ledger");
    Ok(journal)
}

/// Record what this recovery exercised.
pub(crate) async fn note_recovery(ctx: &SimContext, recovery: &Recovery) {
    assert_sometimes!(recovery.torn, "recovery dropped a torn last batch");
    if recovery.rebuilt > 0 {
        assert_reachable!("recovery rebuilt a hint record from its entry");
    }
    if recovery.hints_rewritten {
        assert_reachable!("recovery wrote rebuilt hint records back");
    }
    if !recovery.corrupt.is_empty() {
        assert_reachable!("recovery found a corrupt entry");
    }
    if recovery.meta_repaired {
        assert_reachable!("recovery repaired a metainfo copy");
    }
    if recovery.headers_damaged > 0 {
        assert_reachable!("recovery read a file header from its twin");
    }
    let pairs = ctx.storage().list_dir(DIR).await.map_or(0, |names| {
        names
            .iter()
            .filter(|n| {
                std::path::Path::new(n)
                    .extension()
                    .is_some_and(|e| e == "data")
            })
            .count()
    });
    assert_sometimes!(pairs > 2, "the journal spans several file pairs");
}

/// What the oracle allows the replay to return.
struct Expected<'a> {
    acked: &'a BTreeMap<u64, Value>,
    pending: &'a Pending,
    /// What a commit that reported `Durable::No` tried to write.
    absent_puts: &'a [(u64, Value)],
    last: &'a LastBatch,
    disk: Disk,
    allowed: &'a Allowed,
}

/// What the replay returned, and what the node repairs.
struct Judged {
    found: BTreeMap<u64, Value>,
    /// Damaged acknowledged entries, to write again.
    rewrite: Vec<(u64, Value)>,
    /// Damaged entries nothing acknowledged, to clear, with their ids.
    clear: Vec<(u64, Id)>,
}

impl Expected<'_> {
    /// Check each position the replay returned.
    fn judge(
        &self,
        replay: Vec<(u64, Result<moonpool_journal::Entry, ReadError>)>,
    ) -> Result<Judged, CommitError> {
        let mut found: BTreeMap<u64, Value> = BTreeMap::new();
        let mut rewrite: Vec<(u64, Value)> = Vec::new();
        let mut clear = Vec::new();
        let mut lost = None;
        for (position, read) in replay {
            match read {
                Ok(entry) => {
                    check_stamp(position, &entry.id, entry.stamp);
                    let value = (entry.id, entry.payload);
                    assert_always!(
                        !self.absent_puts
                            .iter()
                            .any(|(p, v)| *p == position && *v == value),
                        "a commit that reported Durable::No is never live after a reopen",
                        { "position" => position }
                    );
                    let written = self.acked.get(&position) == Some(&value)
                        || self.pending.put_at(position).any(|v| *v == value)
                        || self
                            .pending
                            .cleared
                            .iter()
                            .any(|(p, v)| *p == position && *v == value)
                        || self.last.may_read_as(position, Some(&value));
                    assert_always!(
                        written,
                        "a position returns only its acknowledged value or one in flight",
                        { "position" => position }
                    );
                    found.insert(position, value);
                }
                Err(ReadError::Damaged { key: at, id, stamp }) => {
                    check_stamp(position, &id, stamp);
                    let named = self.acked.get(&position).is_some_and(|(i, _)| *i == id)
                        || self.pending.put_at(position).any(|(i, _)| *i == id)
                        || self
                            .pending
                            .cleared
                            .iter()
                            .any(|(p, (i, _))| *p == position && *i == id)
                        || self.last.may_be_damaged_as(position, &id);
                    assert_always!(
                        at == position && named,
                        "damage names the position and an id written there",
                        { "position" => position }
                    );
                    // A crash drops a torn batch whole: on a disk that
                    // changes no durable byte, nothing reads as damaged.
                    assert_always!(
                        self.disk.may_damage(self.allowed, position),
                        "an entry is reported damaged only where the disk may show damage",
                        { "position" => position }
                    );
                    // Write again the value the damaged entry holds, found by
                    // its id: a put of the batch in flight (that batch
                    // landed), the acknowledged value, or the value before a
                    // dropped last batch.
                    let named_value = self
                        .pending
                        .put_at(position)
                        .find(|(i, _)| *i == id)
                        .or_else(|| self.acked.get(&position).filter(|(i, _)| *i == id))
                        .or_else(|| self.last.before_as(position, &id));
                    match named_value.or_else(|| self.acked.get(&position)) {
                        Some(value) => {
                            assert_reachable!("the node wrote a damaged entry again");
                            rewrite.push((position, value.clone()));
                        }
                        None => clear.push((position, id)),
                    }
                }
                Err(ReadError::DoubleFault { key }) => {
                    assert_reachable!("a replay named a live write whose two copies are damaged");
                    // The other positions are judged first.
                    lost.get_or_insert(key);
                }
                Err(error) => {
                    assert_always!(false, "a replay reports damage, nothing else", {
                        "position" => position, "error" => error
                    });
                }
            }
        }
        if let Some(key) = lost {
            return Err(CommitError::DoubleFault { key });
        }
        Ok(Judged {
            found,
            rewrite,
            clear,
        })
    }
}

/// The reporting oracle: check the recovered journal against the ledger.
/// Then play the replication layer: write a damaged acknowledged entry
/// again, clear a damaged entry nothing acknowledged, and adopt what the
/// disk holds.
async fn reconcile(
    ctx: &SimContext,
    journal: &mut Store,
    ledger: &Ledger,
    (disk, writer): (Disk, Writer),
) -> Result<(), CommitError> {
    if ledger.with(|state| state.rewriting) {
        assert_reachable!("a reboot cut the rewrite of a damaged entry");
    }
    // The open fenced the last batch: a strike now is not the case it aims
    // at.
    Targets::shared(ctx.state()).set(None);
    let (acked, floor, meta, mut pending, before, last, allowed) = ledger.with(|state| {
        (
            state.acked.clone(),
            state.floor,
            state.meta.clone(),
            state.pending.clone().unwrap_or_default(),
            state.last_batch_before,
            state.last.on(disk, &state.allowed),
            state.allowed.clone(),
        )
    });
    let absent_puts = check_known_absent(journal, &mut pending, (&acked, &meta, floor), before);
    check_floor_and_meta(journal, &pending, (&meta, floor));

    let replay = match journal.replay(ctx, ..).await {
        Ok(replay) => replay,
        Err(error) => {
            return Err(CommitError::Io {
                error,
                durable: Durable::No,
            });
        }
    };
    for (position, state) in journal.positions() {
        assert_always!(
            disk.may_damage(&allowed, position) || !matches!(state, State::Corrupt { .. }),
            "an entry is reported corrupt only where the disk may show damage",
            { "position" => position, "last_batch" => journal.last_batch() }
        );
    }
    check_known_damage(journal);
    check_whole_or_absent(ctx, journal, &pending, &replay, (&acked, &meta, floor));
    if writer == Writer::Chain {
        crate::journal_chain::check(&replay, journal.floor());
    }
    let expected = Expected {
        acked: &acked,
        pending: &pending,
        absent_puts: &absent_puts,
        last: &last,
        disk,
        allowed: &allowed,
    };
    let Judged {
        mut found,
        rewrite,
        clear,
    } = expected.judge(replay)?;
    let cleared = to_clear(writer, &clear, &mut found);
    for (position, value) in &acked {
        let kept = found.contains_key(position)
            || rewrite.iter().any(|(p, _)| p == position)
            || pending.may_empty(*position)
            || *position < journal.floor()
            || last.may_read_as(*position, found.get(position));
        assert_always!(
            kept,
            "an acknowledged entry is returned or reported damaged, never forgotten",
            { "position" => *position, "id" => format!("{:02x?}", &value.0[..16]) }
        );
    }
    // Adopt what the disk holds, the damaged acknowledged entries
    // included: the repair below writes them again.
    for (position, value) in &rewrite {
        found.insert(*position, value.clone());
    }
    ledger.with(|state| {
        state.acked = found;
        state.floor = journal.floor();
        state.meta = journal.meta().to_vec();
        state.pending = None;
        state.rewriting = false;
        // The open fenced the last batch it found.
        state.last = LastBatch {
            witnessed: true,
            before: BTreeMap::new(),
        };
    });
    if !rewrite.is_empty() || !cleared.is_empty() {
        repair(ctx, journal, ledger, (writer, rewrite, cleared)).await?;
    }
    if disk == Disk::Keyed {
        ledger.adopt_damage(ctx);
    }
    Ok(())
}

/// What a repair clears, as it reads now: each damaged entry nothing
/// acknowledged, by its id, and for a chain everything after the first of
/// them, so no hole is left behind (damage nothing acknowledged is in the
/// batch in flight). Taken out of `found`.
fn to_clear(writer: Writer, damaged: &[(u64, Id)], found: &mut BTreeMap<u64, Value>) -> Positions {
    let mut cleared: Positions = damaged
        .iter()
        .map(|(p, id)| (*p, (*id, Vec::new())))
        .collect();
    if writer == Writer::Chain
        && let Some(first) = damaged.iter().map(|(p, _)| *p).min()
    {
        cleared.extend(found.range(first..).map(|(p, v)| (*p, v.clone())));
        found.retain(|p, _| *p < first);
    }
    cleared
}

/// A commit that reported `Durable::No` left nothing on the disk: the
/// journal holds no batch after number `before`, the last one when the
/// commit started. Empties `pending`, so the other checks treat the disk as
/// holding no batch in flight, and returns the puts whose value the
/// position did not hold before: no position may read as one of them.
fn check_known_absent(
    journal: &Store,
    pending: &mut Pending,
    (acked, meta, floor): (&BTreeMap<u64, Value>, &[u8], u64),
    before: u64,
) -> Positions {
    if !pending.known_absent {
        return Vec::new();
    }
    // A batch with puts or clears takes the next number, also a repair that
    // writes the value its position already held. A commit of only a floor
    // or a metainfo takes none: the two other comparisons judge it.
    assert_always!(
        journal.last_batch() <= before && journal.floor() == floor && journal.meta() == meta,
        "a commit that reported Durable::No is never live after a reopen",
        {
            "last_batch" => journal.last_batch(),
            "before" => before,
            "floor" => journal.floor(),
            "acked" => floor
        }
    );
    // A repair writes the acknowledged value of a damaged entry again. That
    // entry may read right again after a reopen, so its value proves nothing
    // of the repair.
    let mut puts = std::mem::take(pending).puts;
    puts.retain(|(position, value)| acked.get(position) != Some(value));
    puts
}

/// The floor and the metainfo are the acknowledged ones or the ones in
/// flight.
fn check_floor_and_meta(journal: &Store, pending: &Pending, (meta, floor): (&[u8], u64)) {
    assert_always!(
        journal.floor() == floor || pending.floor.is_some_and(|f| journal.floor() == f.max(floor)),
        "the floor is the acknowledged one or the one in flight",
        { "floor" => journal.floor(), "acked" => floor }
    );
    assert_always!(
        journal.meta() == meta || pending.meta.as_deref() == Some(journal.meta()),
        "the metainfo is the acknowledged one or the one in flight"
    );
}

/// The batch in flight is whole or absent: every put that survives its
/// clears reads as its value (or, on the faulty disk, is reported damaged
/// under its id), or none does. Its metainfo or floor on disk proves it
/// landed, since they are written after it.
///
/// A put whose position answers `DoubleFault` is reported lost, not missing,
/// when the disk shows both copies of the write there damaged
/// ([`identity_lost`]). It landed when nothing acknowledged was at that
/// position. Else the answer does not say which of the two writes was lost,
/// and the put proves nothing. A `DoubleFault` that the disk does not explain
/// is a put that did not land.
fn check_whole_or_absent(
    ctx: &SimContext,
    journal: &Store,
    pending: &Pending,
    replay: &[(u64, Result<moonpool_journal::Entry, ReadError>)],
    (acked, acked_meta, acked_floor): (&BTreeMap<u64, Value>, &[u8], u64),
) {
    let floor = journal.floor();
    let lost: BTreeSet<u64> = replay
        .iter()
        .filter(|(_, read)| matches!(read, Err(ReadError::DoubleFault { .. })))
        .map(|(position, _)| *position)
        .filter(|position| {
            let record = Keys::shared(ctx).record_id(*position);
            identity_lost(ctx, (SHARD, record), journal.key_len(*position))
        })
        .collect();
    // A put of the value already acknowledged there (a repair writing an
    // entry again) reads the same landed or not: it proves nothing.
    let survivors: Vec<&(u64, Value)> = pending
        .puts
        .iter()
        .enumerate()
        .filter(|(index, (p, v))| {
            // A later put at the same position replaces this one.
            let replaced = pending.puts[index + 1..].iter().any(|(q, _)| q == p);
            !replaced
                && *p >= floor
                && !pending.clears.iter().any(|r| r.contains(p))
                && acked.get(p) != Some(v)
                && !(lost.contains(p) && acked.contains_key(p))
        })
        .map(|(_, put)| put)
        .collect();
    let landed = |(position, (id, payload)): &(u64, Value)| {
        replay.iter().any(|(p, read)| {
            *p == *position
                && match read {
                    Ok(entry) => entry.id == *id && entry.payload == *payload,
                    Err(ReadError::Damaged { id: damaged, .. }) => damaged == id,
                    Err(ReadError::DoubleFault { .. }) => lost.contains(position),
                    Err(_) => false,
                }
        })
    };
    let count = survivors.iter().filter(|put| landed(put)).count();
    assert_always!(
        count == 0 || count == survivors.len(),
        "a batch is whole or absent after a crash",
        { "landed" => count, "puts" => survivors.len() }
    );
    let meta_landed = pending
        .meta
        .as_deref()
        .is_some_and(|meta| meta != acked_meta && journal.meta() == meta);
    let floor_landed = pending.floor.is_some_and(|f| f > acked_floor && floor == f);
    if meta_landed || floor_landed {
        assert_always!(
            count == survivors.len(),
            "a metainfo on disk proves its batch whole",
            { "landed" => count, "puts" => survivors.len() }
        );
    }
    if count > 0 && count == survivors.len() && !survivors.is_empty() {
        assert_reachable!("a crash kept a batch in flight whole");
    }
}

/// Play the replication layer: write each damaged acknowledged entry again
/// and clear each damaged entry nothing acknowledged, in one batch that the
/// ledger records as in flight, like any other. On a full disk the node
/// makes room and tries again: a raised floor may take damaged entries away.
async fn repair(
    ctx: &SimContext,
    journal: &mut Store,
    ledger: &Ledger,
    (writer, mut rewrite, mut cleared): (Writer, Positions, Positions),
) -> Result<(), CommitError> {
    ledger.with(|state| state.rewriting = true);
    loop {
        // The metainfo records the repair batch: it is witnessed.
        let pending = Pending {
            puts: rewrite.clone(),
            clears: cleared.iter().map(|(p, _)| *p..=*p).collect(),
            meta: Some(journal.meta().to_vec()),
            cleared: cleared.clone(),
            ..Pending::default()
        };
        ledger.start(pending.clone(), journal.last_batch());
        // A crash in the middle of the rewrite: the open after it must
        // still report the damaged entry, or return the new copy, never
        // forget the position.
        if moonpool_sim::buggify!() {
            let delay = Duration::from_millis(ctx.random().random_range(0..3));
            let _ = ctx.crash_self(RebootKind::Crash, Some(delay));
        }
        let before = Before::a_commit(ctx);
        let answer = journal.commit(&pending.batch()).await;
        match ledger.finish(pending, answer) {
            Err(CommitError::NoSpace { .. }) => {
                assert_reachable!("a repair found the disk full");
            }
            Err(error) => return Err(error),
            Ok(()) => {
                ledger.with(|state| state.rewriting = false);
                return Ok(());
            }
        }
        check_no_space(ctx, before, rewrite.iter().map(|(_, (_, p))| p.len()));
        // What is left to clear may still read as before.
        ledger.start(
            Pending {
                cleared: cleared.clone(),
                ..Pending::default()
            },
            journal.last_batch(),
        );
        make_room(ctx, journal, ledger, (writer, &cleared)).await?;
        let floor = journal.floor();
        rewrite.retain(|(p, _)| *p >= floor);
        cleared.retain(|(p, _)| *p >= floor);
    }
}

/// What a merge or a scrub left the node with.
enum Maintained {
    /// The journal, checked against the ledger.
    Kept,
    /// The scrub found two faults on one write: rebuild from the ledger.
    Rebuild,
}

/// On the keyed disk, now and then: damage one or both copies of a write
/// while the store runs, with no crash after it, so that a merge, a scrub, a
/// replay or a commit meets it and not an open. The write is one that was live at an earlier
/// call: now it is live, or dead, or gone with its pair. The ledger learns
/// at once which records the disk shows damaged.
async fn strike_running(
    ctx: &SimContext,
    journal: &mut Store,
    ledger: &Ledger,
) -> Result<(), CommitError> {
    let noted = ledger.with(|state| state.noted.take());
    let positions = journal.positions();
    if !positions.is_empty() {
        let (position, _) = &positions[ctx.random().random_range(0..positions.len())];
        let at = layout_of(ctx, journal, Disk::Keyed, *position).await?;
        ledger.with(|state| {
            state.noted = at.map(|at| Noted {
                position: *position,
                at,
            });
        });
    }
    let Some(noted) = noted.filter(|_| ctx.random().random_bool(0.3)) else {
        return Ok(());
    };
    newest_copies(ctx, SHARD);
    // Not from a layout: the journal would remember where the write is, and
    // not look at what the strike did.
    let record = Keys::shared(ctx).record_id(noted.position);
    let now = copies(ctx).get(&record).and_then(Put::of);
    let live = journal.state(noted.position) != State::Empty
        && now.is_some_and(|put| {
            let entry = &noted.at.entry;
            put.entry.path == entry.path && put.entry.bytes.start == entry.bytes.start
        });
    let which = ctx.random().random_range(0..5);
    let mut landed = true;
    for (region, struck) in [
        (&noted.at.record, which != 1 && which != 4),
        (&noted.at.entry, which != 0),
    ] {
        // Two faults hit what names the write: its hint record, and the
        // header of its entry. One fault hits any byte, or that header: only
        // the hint record names the write then.
        let mut bytes = region.bytes.clone();
        if which > 1 {
            bytes.end = bytes.end.min(bytes.start + ENTRY_HEADER);
        }
        let at = ctx.random().random_range(bytes);
        // A pair that a merge deleted has no file any more, and the engine
        // may refuse the damage.
        if struck {
            let done = ctx.storage().corrupt_bytes(&region.path, at..at + 1);
            landed &= matches!(done, Ok(true));
        }
    }
    let damage = ctx
        .storage()
        .record_damage()
        .map_err(|error| CommitError::Io {
            error,
            durable: Durable::No,
        })?;
    ledger.with(|state| state.allowed.add_records(&damage, Keys::shared(ctx)));
    if !landed {
        return Ok(());
    }
    if live && which > 1 {
        ledger.with(|state| state.struck = Some(noted.position));
    }
    match (which, live) {
        (0, _) => assert_reachable!("a hint record rotted while the store ran"),
        (1, _) => assert_reachable!("an entry rotted while the store ran"),
        (4, _) => assert_reachable!("the header of an entry rotted while the store ran"),
        (_, true) => assert_reachable!("both copies of a live write rotted while the store ran"),
        (_, false) => {
            assert_reachable!("both copies of a dead write rotted while the store ran");
            ledger.with(|state| state.lost_dead = Some(noted.at.entry));
        }
    }
    Ok(())
}

/// Rot one byte of the zeros that a file of the active pair grew ahead of
/// its batches: only a scrub finds it, or the commit that writes there.
async fn strike_grown(ctx: &SimContext, journal: &Store) {
    let mut tail = [0xFF; 4096];
    let len = u64_of(tail.len());
    let Some(pair) = journal.pairs().last().copied() else {
        return;
    };
    let path = if ctx.random().random_bool(0.5) {
        hint_path(pair)
    } else {
        format!("{DIR}/{pair:020}.data")
    };
    let Ok(file) = ctx.storage().open(&path, OpenOptions::read_only()).await else {
        return;
    };
    let Some(at) = file
        .size()
        .await
        .ok()
        .and_then(|size| size.checked_sub(len))
    else {
        return;
    };
    // A block that a batch wrote holds a header or a record: only a grown
    // block is all zeros. A short read leaves the filler, and strikes nothing.
    if file.read_at(at, &mut tail).await.is_err() || tail.iter().any(|byte| *byte != 0) {
        return;
    }
    let at = at + ctx.random().random_range(0..len);
    if matches!(ctx.storage().corrupt_bytes(&path, at..at + 1), Ok(true)) {
        assert_reachable!("a byte past the last batch rotted while the store ran");
    }
}

/// One commit of a random batch, on the keyed disk sometimes just after a
/// [strike](strike_running): the commit, or a later call, meets the damage.
async fn strike_and_step(
    ctx: &SimContext,
    journal: &mut Store,
    ledger: &Ledger,
    (writer, disk): (Writer, Disk),
) -> Result<(), CommitError> {
    if disk == Disk::Keyed && ctx.random().random_range(0..6) == 0 {
        strike_running(ctx, journal, ledger).await?;
    }
    step(ctx, journal, ledger, (writer, disk)).await
}

/// Merge the oldest pairs or scrub a stretch of the journal, with a random
/// budget. Then check, in this life, that every acknowledged position reads
/// its value (or, on the faulty disk, is reported damaged under its id),
/// and play the replication layer for what was found damaged.
///
/// Neither changes what a position holds, so the ledger has nothing in
/// flight: a crash anywhere in them must keep every acknowledged entry, and
/// the oracle of the next open is the same as after a commit.
async fn maintain(
    ctx: &SimContext,
    journal: &mut Store,
    ledger: &Ledger,
    (disk, writer): (Disk, Writer),
) -> Result<Maintained, Ended> {
    let budget = Edges::shared(ctx).budget(ctx);
    if disk == Disk::Keyed {
        strike_running(ctx, journal, ledger)
            .await
            .map_err(Ended::Commit)?;
    }
    let mut full = false;
    let mut damaged = if ctx.random().random_bool(0.5) {
        let merge = merge(ctx, journal, ledger, (disk, budget)).await?;
        full = merge.is_none();
        let mut damaged = merge.unwrap_or_default().damaged;
        if !full && journal.needs_merge() && ctx.random().random_bool(0.5) {
            let due = merge_while_due(ctx, journal, ledger, (disk, budget)).await?;
            full = due.is_none();
            damaged.extend(due.unwrap_or_default());
        }
        damaged
    } else {
        if disk == Disk::Keyed && ctx.random().random_bool(0.3) {
            strike_grown(ctx, journal).await;
        }
        match journal.scrub(budget).await {
            Ok(scrub) => {
                note_scrub(&scrub);
                scrub.damaged
            }
            Err(ScrubError::DoubleFault { .. }) => {
                assert_always!(
                    disk.may_refuse_now(ctx),
                    "a scrub finds a double fault only in damage that costs the whole copy"
                );
                assert_reachable!("a scrub found a hint record and its entry both damaged");
                return Ok(Maintained::Rebuild);
            }
            Err(ScrubError::Io(error)) => return Err(Ended::Open(OpenError::Io(error))),
            Err(ScrubError::Poisoned) => return Err(Ended::Commit(CommitError::Poisoned)),
        }
    };
    check_files(ctx, journal).await?;
    let (written, live) = journal.sizes();
    let regions = live_regions(ctx, journal, ledger, disk)
        .await
        .map_err(Ended::Commit)?;
    assert_always!(
        live == regions && live <= written,
        "the live bytes of a journal are those of its live writes, inside its batches",
        { "written" => written, "live" => live, "regions" => regions }
    );
    damaged.extend(check_live(ctx, journal, ledger, disk).await?);
    damaged.sort_unstable_by_key(|(position, _)| *position);
    damaged.dedup();
    if damaged.is_empty() {
        if full {
            make_room(ctx, journal, ledger, (writer, &Vec::new()))
                .await
                .map_err(Ended::Commit)?;
        }
        return Ok(Maintained::Kept);
    }
    let allowed = ledger.allowed();
    for (position, _) in &damaged {
        assert_always!(
            disk.may_damage(&allowed, *position),
            "a merge or a scrub finds damage only where the disk may show it",
            { "position" => *position }
        );
    }
    let acked = ledger.with(|state| state.acked.clone());
    let mut rewrite = Vec::new();
    for (position, id) in damaged {
        let value = acked.get(&position);
        assert_always!(
            value.is_some_and(|(acked_id, _)| *acked_id == id),
            "damage found in a live journal names the acknowledged id",
            { "position" => position }
        );
        if let Some(value) = value {
            assert_reachable!("the node wrote again an entry a merge or a scrub found damaged");
            rewrite.push((position, value.clone()));
        }
    }
    repair(ctx, journal, ledger, (writer, rewrite, Vec::new()))
        .await
        .map_err(Ended::Commit)?;
    Ok(Maintained::Kept)
}

/// One merge with `budget`, and what it promises. `None`: the disk had no
/// room for the copies.
async fn merge(
    ctx: &SimContext,
    journal: &mut Store,
    ledger: &Ledger,
    (disk, budget): (Disk, u64),
) -> Result<Option<Merge>, Ended> {
    let before = journal.pairs();
    let size = Before::a_commit(ctx);
    let lost_dead = ledger.with(|state| state.lost_dead.clone());
    let lost_dead = match lost_dead {
        Some(dead) => {
            let after = live_after(ctx, journal, disk, &dead).await;
            after.map_err(Ended::Commit)?.then_some(dead.path)
        }
        None => None,
    };
    let merge = match journal.merge(budget).await {
        Ok(merge) => {
            if budget == u64::MAX && merge.damaged.is_empty() {
                check_all_merged(&before, &journal.pairs());
            }
            merge
        }
        Err(CommitError::CopyChanged { key: position }) => {
            // The merge read a live entry and a bit of its copy flipped
            // in memory before the commit (the journal's COPY_FLIP
            // site). The copy must be refused before anything is
            // written: the check below finds every acknowledged entry
            // intact, and the next commit finds the journal usable.
            assert_reachable!("a merge refused a copy that changed in memory");
            assert_always!(
                ledger.with(|state| state.acked.contains_key(&position)),
                "a refused merge copy names a live acknowledged position",
                { "position" => position }
            );
            Merge::default()
        }
        Err(CommitError::NoSpace { .. }) => {
            // The merge moved the copies that fit, and nothing it read
            // is gone: the check below finds every acknowledged entry.
            ledger.with(|state| {
                let live = state.acked.values().map(|(_, p)| p.len());
                check_no_space(ctx, size, live);
            });
            assert_reachable!("a merge found the disk full");
            return Ok(None);
        }
        Err(error @ CommitError::DoubleFault { .. }) => {
            // The merge finds every live write that the journal counts, or
            // names the one whose two copies are gone.
            assert_reachable!("a merge refused a live write whose two copies are damaged");
            return Err(Ended::Commit(error));
        }
        Err(error) => return Err(Ended::Commit(error)),
    };
    if merge.copied > 0 {
        assert_reachable!("a merge copied live entries forward");
    }
    if merge.damaged.is_empty()
        && lost_dead.is_some_and(|path| !holds_file(&journal.pairs(), &path))
    {
        assert_reachable!("a merge passed a dead write whose two copies are damaged");
    }
    if merge.pairs_removed > 0 {
        assert_reachable!("a merge deleted a pair");
        // Its metainfo's high-water mark covers every batch before it:
        // nothing acknowledged is the unwitnessed last batch any more.
        ledger.with(|state| state.last.witnessed = true);
    }
    if merge.done {
        assert_reachable!("a merge left only the active pair");
    }
    Ok(Some(merge))
}

/// Merge while the journal says that it needs a merge. Return the damaged
/// entries found, or `None`: the disk had no room.
///
/// The budget is one that ends the need, so the merges that are enough follow
/// from the size of the journal: each one copies [`MERGE_BATCH`] bytes or
/// frees a pair, and
/// the pairs before the active one and then the active one are inputs. A
/// journal that stays due after them would make a store merge for ever.
async fn merge_while_due(
    ctx: &SimContext,
    journal: &mut Store,
    ledger: &Ledger,
    (disk, budget): (Disk, u64),
) -> Result<Option<Vec<(u64, Id)>>, Ended> {
    let budget = budget.max(MERGE_BATCH);
    let (written, _) = journal.sizes();
    let inputs = written / MERGE_BATCH + u64::try_from(journal.pairs().len()).unwrap_or(u64::MAX);
    let enough = 2 * inputs + 4;
    let mut merges = 0;
    // One call in ten does nothing: it refuses a copy that changed in memory.
    for _ in 0..10 * enough {
        if merges == enough {
            break;
        }
        let Some(merge) = merge(ctx, journal, ledger, (disk, budget)).await? else {
            return Ok(None);
        };
        if merge.copied > 0 || merge.pairs_removed > 0 {
            merges += 1;
        }
        if !merge.damaged.is_empty() {
            return Ok(Some(merge.damaged));
        }
        if !journal.needs_merge() {
            assert_reachable!("merges ended the need for a merge");
            return Ok(Some(Vec::new()));
        }
    }
    assert_unreachable!(
        "a journal with no damaged live entry needs no merge after enough of them",
        { "enough" => enough, "budget" => budget, "pairs" => format!("{:?}", journal.pairs()), "sizes" => format!("{:?}", journal.sizes()) }
    );
    Ok(Some(Vec::new()))
}

/// Whether a live write lies after `entry` in its data file, so a merge goes
/// past `entry` before it deletes the file.
async fn live_after(
    ctx: &SimContext,
    journal: &mut Store,
    disk: Disk,
    entry: &Region,
) -> Result<bool, CommitError> {
    for (position, _) in journal.positions() {
        let at = layout_of(ctx, journal, disk, position).await?;
        if at.is_some_and(|at| {
            at.entry.path == entry.path && at.entry.bytes.start > entry.bytes.start
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the data file at `path` is one of `pairs`.
fn holds_file(pairs: &[u64], path: &str) -> bool {
    pairs
        .iter()
        .any(|pair| path.ends_with(&format!("{pair:020}.data")))
}

/// A merge with no limit on its budget, that met no damaged entry, copied
/// everything live out of the pairs held before it: only the pair that was
/// active then, and those after it, are left.
fn check_all_merged(before: &[u64], after: &[u64]) {
    if before.len() < 2 {
        return;
    }
    assert_reachable!("a merge with no budget limit had old pairs to free");
    assert_always!(
        after.first() >= before.last(),
        "a merge with no budget limit and no damage frees every old pair",
        { "before" => format!("{before:?}"), "after" => format!("{after:?}") }
    );
}

/// Record what a scrub exercised.
fn note_scrub(scrub: &Scrub) {
    if scrub.pass_done {
        assert_reachable!("a scrub finished a pass");
    }
    if scrub.hints_repaired > 0 {
        assert_reachable!("a scrub rewrote a hint record from its entry");
    }
    if scrub.hints_unrepaired > 0 {
        assert_reachable!("a scrub left a hint block whose other entry is damaged");
    }
    if scrub.meta_repaired > 0 {
        assert_reachable!("a scrub rewrote a metainfo copy");
    }
    if scrub.headers_repaired > 0 {
        assert_reachable!("a scrub rewrote a file header copy");
    }
    if scrub.reserve_repaired {
        assert_reachable!("a scrub rewrote the reserve");
    }
    if scrub.grown_repaired {
        assert_reachable!("a scrub cut damage past the last batch");
    }
    if !scrub.damaged.is_empty() {
        assert_reachable!("a scrub found a damaged entry");
    }
}

/// In a live journal nothing is in flight: the positions are exactly the
/// acknowledged ones, and each reads its acknowledged value, or, on the
/// faulty disk, is reported damaged under its acknowledged id. Returns the
/// damaged ones.
async fn check_live(
    ctx: &SimContext,
    journal: &mut Store,
    ledger: &Ledger,
    disk: Disk,
) -> Result<Vec<(u64, Id)>, Ended> {
    let (acked, allowed) = ledger.with(|state| (state.acked.clone(), state.allowed.clone()));
    let positions: Vec<u64> = journal.positions().into_iter().map(|(p, _)| p).collect();
    assert_always!(
        positions.iter().eq(acked.keys()),
        "a live journal holds exactly the acknowledged positions",
        { "journal" => positions.len(), "acked" => acked.len() }
    );
    let replay = journal.replay(ctx, ..).await.map_err(|error| {
        Ended::Commit(CommitError::Io {
            error,
            durable: Durable::No,
        })
    })?;
    check_known_damage(journal);
    let (mut damaged, mut lost) = (Vec::new(), None);
    for (position, read) in replay {
        let value = acked.get(&position);
        match read {
            Ok(entry) => {
                check_stamp(position, &entry.id, entry.stamp);
                assert_always!(
                    value.is_some_and(|(id, payload)| *id == entry.id && *payload == entry.payload),
                    "a live journal reads each position's acknowledged value",
                    { "position" => position }
                );
            }
            Err(ReadError::Damaged { id, stamp, .. }) => {
                check_stamp(position, &id, stamp);
                assert_always!(
                    disk.may_damage(&allowed, position),
                    "an entry is reported damaged only where the disk may show damage",
                    { "position" => position }
                );
                damaged.push((position, id));
            }
            Err(ReadError::DoubleFault { key }) => {
                assert_reachable!("a replay named a live write whose two copies are damaged");
                // The other positions are judged first.
                lost.get_or_insert(key);
            }
            Err(error) => assert_always!(false, "a replay reports damage, nothing else", {
                "position" => position, "error" => error
            }),
        }
    }
    let known = journal.damaged();
    assert_always!(
        damaged.iter().all(|found| known.contains(found)),
        "a journal remembers the damage that a read reports",
        { "found" => damaged.len(), "known" => known.len() }
    );
    if let Some(key) = lost {
        return Err(Ended::Commit(CommitError::DoubleFault { key }));
    }
    Ok(damaged)
}

/// The stamp an entry or a report of damage carries is the stamp of its
/// put, which the journal never changes: not in a merge, a scrub or a
/// rebuilt hint.
pub(crate) fn check_stamp(position: u64, id: &Id, stamp: u64) {
    assert_always!(
        stamp == stamp_of(id),
        "an entry keeps the stamp its put gave it",
        { "position" => position, "stamp" => stamp, "want" => stamp_of(id) }
    );
}

/// An id unique to `(position, version)`.
pub(crate) fn id_of(position: u64, version: u64) -> Id {
    let mut id = [0; ID_SIZE];
    id[..8].copy_from_slice(&position.to_le_bytes());
    id[8..16].copy_from_slice(&version.to_le_bytes());
    id
}

/// A batch of entries at distinct random positions, sometimes a tombstone, a
/// floor raise or new metainfo.
fn draw(ctx: &SimContext, floor: u64, version: u64) -> Pending {
    let random = ctx.random();
    let mut pending = Pending::default();
    if random.random_range(0..16) == 0 {
        // A wide batch: its hint records fill more than one hint block.
        let wide = random.random_range(u64_of(RECORDS_PER_BLOCK) + 1..WINDOW + 1);
        for position in floor..floor + wide {
            let len = random.random_range(0..64);
            let payload: Vec<u8> = (0..len).map(|_| random.random::<u8>()).collect();
            pending
                .puts
                .push((position, (id_of(position, version), payload)));
        }
        assert_reachable!("the node drew a batch wider than one hint block");
    }
    for _ in 0..random.random_range(1..6) {
        let position = floor + random.random_range(0..WINDOW);
        if pending.puts.iter().any(|(p, _)| *p == position) {
            continue;
        }
        let len = random.random_range(0..2048);
        let payload: Vec<u8> = (0..len).map(|_| random.random::<u8>()).collect();
        pending
            .puts
            .push((position, (id_of(position, version), payload)));
    }
    match random.random_range(0..12) {
        0 => {
            let start = floor + random.random_range(0..WINDOW);
            pending
                .clears
                .push(start..=start + random.random_range(0..7));
        }
        1 => pending.floor = Some(floor + random.random_range(1..12)),
        2 => pending.meta = Some(format!("term={version}").into_bytes()),
        _ => {}
    }
    if let Some(edge) = Edges::shared(ctx).batch(ctx) {
        edge.batch(ctx, &mut pending, (floor, version));
    }
    if let Some(new_floor) = pending.floor {
        pending.puts.retain(|(p, _)| *p >= new_floor);
    }
    pending
}

/// Commit `batch`; on some seeds the power goes while the journal writes it.
///
/// A crash that attrition draws seldom falls inside a commit, and a batch is
/// torn only when some of its writes landed and others did not. So the node
/// waits for a part of the time of a commit, and crashes itself when the
/// commit is not over. The batch stays in flight in the
/// ledger: the next open may keep it whole or drop it whole.
async fn commit_or_lose_power(
    ctx: &SimContext,
    journal: &mut Store,
    batch: &Ops,
) -> Result<(), CommitError> {
    if !moonpool_sim::buggify_with_prob!(0.05) {
        return journal.commit(batch).await;
    }
    // Half of the commits take less than 14 ms, and the entries go first.
    let wait = Duration::from_micros(ctx.random().random_range(0..14_000));
    let time = ctx.time().clone();
    let mut commit = std::pin::pin!(journal.commit(batch));
    moonpool_sim::select! {
        answer = &mut commit => return answer,
        _ = time.sleep(wait) => {}
    }
    let delay = Duration::from_millis(ctx.random().random_range(10..200));
    if ctx.crash_self(RebootKind::Crash, Some(delay)).is_ok() {
        assert_reachable!("the power went in the middle of a commit");
    }
    commit.await
}

/// Where the puts of the acknowledged batch `pending` are, for a strike.
fn target_of(ctx: &SimContext, pending: &Pending) -> Target {
    // Where the batch's puts live, as the journal declared them: no
    // knowledge of the format here.
    let held = copies(ctx);
    let keys = Keys::shared(ctx);
    let puts: Vec<Put> = pending
        .puts
        .iter()
        .filter_map(|(position, _)| held.get(&keys.record_id(*position)).and_then(Put::of))
        .collect();
    // The batch's hint records, one after another in one file. A phantom
    // write on the faulty disk can keep this batch's hints off the disk;
    // its positions then show their older copies, and the strikes that
    // need that order skip the batch.
    let consecutive = puts.len() == pending.puts.len()
        && puts.iter().enumerate().all(|(index, put)| {
            put.record.path == puts[0].record.path
                && put.record.bytes.start
                    == puts[0].record.bytes.start + u64_of(index * RECORD_SIZE)
        });
    Target {
        puts,
        // Two puts at one position share one layout, so the hint records no
        // longer follow the puts one for one: the strikes that need that
        // order skip such a batch.
        puts_only: consecutive
            && pending.clears.is_empty()
            && pending
                .puts
                .iter()
                .enumerate()
                .all(|(i, (p, _))| pending.puts[i + 1..].iter().all(|(q, _)| q != p)),
    }
}

/// What the batch `pending` does to the runs of positions that the journal
/// holds. A run is positions that follow each other, with their entries in one
/// data file: where the index can keep one entry for all of them.
fn note_shape(ctx: &SimContext, journal: &Store, pending: &Pending) {
    if Keys::shared(ctx) != Keys::Numbers {
        return;
    }
    let held = copies(ctx);
    let keys = Keys::shared(ctx);
    let file = |position: u64| {
        let copy = held.get(&keys.record_id(position))?;
        copy.locations.last().map(|(path, _)| path.clone())
    };
    let live: BTreeSet<u64> = journal.positions().into_iter().map(|(p, _)| p).collect();
    let run = |from: u64, to: u64| {
        live.range(from..=to).count() == 3 && (from..to).all(|at| file(at) == file(at + 1))
    };
    let inside = |at: u64| at > 0 && at < u64::MAX && run(at - 1, at + 1);
    let holds = |at: Option<u64>| at.is_some_and(|at| live.contains(&at));
    for (position, _) in &pending.puts {
        if inside(*position) {
            assert_reachable!("a write took a position in the middle of a run");
        }
        let (before, after) = (position.checked_sub(1), position.checked_add(1));
        if !live.contains(position) && holds(before) && holds(after) {
            assert_reachable!("a late write filled a hole between two positions");
        }
    }
    for clear in &pending.clears {
        if clear.start() == clear.end() && inside(*clear.start()) {
            assert_reachable!("a clear took a position in the middle of a run");
        }
    }
    if let Some(floor) = pending.floor
        && floor < u64::MAX
        && inside(floor)
    {
        assert_reachable!("a floor cut a run in two");
    }
}

/// `pending`, every second time with a put beside the position `struck`.
fn put_beside(
    ctx: &SimContext,
    mut pending: Pending,
    struck: Option<u64>,
    (floor, version): (u64, u64),
) -> Pending {
    let Some(struck) = struck else {
        return pending;
    };
    let random = ctx.random();
    let beside = if random.random_bool(0.5) {
        struck.checked_add(1)
    } else {
        struck.checked_sub(1)
    };
    // Below a floor that the batch raises, a put is refused.
    let floor = floor.max(pending.floor.unwrap_or(0));
    let free = |at: &u64| *at >= floor && pending.puts.iter().all(|(put, _)| put != at);
    if let Some(at) = beside.filter(free)
        && random.random_bool(0.5)
    {
        let value = (id_of(at, version), vec![7; 32]);
        pending.puts.push((at, value));
    }
    pending
}

/// One commit of a random batch.
async fn step(
    ctx: &SimContext,
    journal: &mut Store,
    ledger: &Ledger,
    (writer, disk): (Writer, Disk),
) -> Result<(), CommitError> {
    let floor = journal.floor();
    let version = ledger.with(|state| {
        state.version += 1;
        state.version
    });
    let pending = match writer {
        Writer::Random => {
            let struck = ledger.with(|state| state.struck.take());
            put_beside(ctx, draw(ctx, floor, version), struck, (floor, version))
        }
        Writer::Chain => match crate::journal_chain::draw(ctx, journal, version).await {
            Some(pending) => pending,
            None => return Ok(()),
        },
    };
    let batch = pending.batch();
    note_shape(ctx, journal, &pending);
    ledger.start(pending.clone(), journal.last_batch());
    let active = journal.pairs().last().copied();
    // A wide batch: random faults spare the hint files it may write while
    // it commits (the active pair's, or the next one's if it rolls), so a
    // fault in its own hint write cannot leave a first-block strike with no
    // witness (see after the ack).
    let wide = pending.clears.is_empty() && pending.puts.len() > RECORDS_PER_BLOCK;
    let spared: Vec<String> = match active {
        Some(number) if wide => vec![hint_path(number), hint_path(number + 1)],
        _ => Vec::new(),
    };
    if !spared.is_empty() {
        let focus = spared.iter().fold(FaultFocus::new(), |focus, path| {
            focus.spot(path, 0..u64::MAX, 0.0)
        });
        let _ = ctx.storage().focus_faults(focus);
    }
    let before = Before::a_commit(ctx);
    // Only this disk loses a record while the store runs and is judged by it.
    let files = match disk {
        Disk::Keyed => file_sizes(ctx).await,
        Disk::Faulty | Disk::Honest => None,
    };
    match commit_or_lose_power(ctx, journal, &batch).await {
        Ok(()) => {}
        Err(error @ CommitError::DoubleFault { key: lost }) => {
            let healed = pending.puts.iter().any(|(position, _)| *position == lost)
                || pending.clears.iter().any(|range| range.contains(&lost))
                || pending.floor.is_some_and(|floor| lost < floor);
            assert_always!(
                !healed,
                "a commit writes a lost entry again, and refuses for others only",
                { "position" => lost }
            );
            assert_reachable!("a commit refused a live write beside its own that is lost");
            if let (Some(before), Some(after)) = (files, file_sizes(ctx).await) {
                assert_always!(
                    before == after,
                    "a commit that names a lost write leaves each file as it was",
                    { "before" => format!("{before:?}"), "after" => format!("{after:?}") }
                );
            }
            let _ = ctx.storage().clear_fault_focus();
            return ledger.finish(pending, Err(error));
        }
        Err(error @ CommitError::NoSpace { .. }) => {
            let payloads = pending.puts.iter().map(|(_, (_, p))| p.len());
            check_no_space(ctx, before, payloads);
            let _ = ledger.finish(pending, Err(error));
            let _ = ctx.storage().clear_fault_focus();
            return make_room(ctx, journal, ledger, (writer, &Vec::new())).await;
        }
        Err(error) => {
            if matches!(error, CommitError::Io { .. }) {
                // Memory no longer matches the disk: every later commit is
                // refused until the node opens the journal again.
                let again = journal.commit(&Ops::new()).await;
                assert_always!(
                    matches!(again, Err(CommitError::Poisoned)),
                    "a commit after a failed one is refused as Poisoned",
                    { "answer" => format!("{again:?}") }
                );
                assert_reachable!("journal edge: a commit after a failed one");
            }
            return ledger.finish(pending, Err(error));
        }
    }
    if journal.pairs().last().copied() != active {
        assert_reachable!("a commit rolled onto a new file pair");
    }
    let target = target_of(ctx, &pending);
    // While this batch is the last one, random faults spare its hint
    // records past the first block: a strike on that block then leaves
    // records that witness the batch for sure, and the oracle can hold the
    // open to it. The next open lifts this.
    let mut focus = FaultFocus::new();
    if target.puts_only {
        for layout in target.puts.iter().skip(RECORDS_PER_BLOCK) {
            assert_always!(
                spared.contains(&layout.record.path),
                "a wide batch's hint records sit in a hint file spared during its commit",
                { "path" => layout.record.path.clone() }
            );
            focus = focus.spot(&layout.record.path, layout.record.bytes.clone(), 0.0);
        }
    }
    let _ = ctx.storage().focus_faults(focus);
    let puts: Vec<u64> = pending.puts.iter().map(|(position, _)| *position).collect();
    // Acknowledged: the batch is durable.
    ledger.finish(pending, Ok(()))?;
    check_keys(ctx, journal, disk, &puts).await?;
    Targets::shared(ctx.state()).set(Some(target));
    Ok(())
}

/// Keeps the run going while attrition crashes the node, then checks the
/// node made progress.
pub struct JournalWorkload;

#[async_trait]
impl Workload for JournalWorkload {
    fn name(&self) -> &'static str {
        "journal_client"
    }

    /// The copy flip on every seed, not on the activation coin: it fires
    /// only on a merge that copies a live entry, at the site's rate, and a
    /// run of 100 seeds must reach a refused copy. On the coin, the hash
    /// chain on a faulty disk reached it 1 to 13 times in 50 seeds and missed
    /// it on some runs (CI, base seed 1797124739443568942).
    async fn setup(&mut self, _ctx: &SimContext) -> SimulationResult<()> {
        moonpool_sim::set_activation(moonpool_journal::COPY_FLIP, true);
        Ok(())
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.time()
            .sleep(RUN_FOR)
            .await
            .map_err(|e| invalid_state(format!("sleep failed: {e}")))
    }

    async fn check(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let acked = ctx
            .state()
            .get::<Ledger>(LEDGER)
            .map_or(0, |ledger| ledger.acked_len());
        assert_sometimes!(acked > 0, "the node ends the run with acknowledged entries");
        Ok(())
    }
}

/// Aimed double faults on the last acknowledged batch, then a crash: the
/// two-fault cases the random families almost never reach.
///
/// Each strike rots one byte of a hint record and one byte of its entry,
/// or one byte of every hint of a batch of puts and of its first entry, or
/// one byte of every record of the first hint block of a batch wider than
/// that block and of its first entry header. The last leaves records that
/// witness the batch, so the oracle no longer lets the open drop it.
/// The bytes change on the durable image, so the crash keeps them.
pub struct JournalStrike;

/// Rot the byte at `at` of `path` on `ip`'s disk.
fn rot(ctx: &FaultContext, ip: &str, path: &str, at: u64) -> SimulationResult<()> {
    ctx.corrupt_bytes(ip, path, at..at + 1)
}

#[async_trait]
impl FaultInjector for JournalStrike {
    fn name(&self) -> &'static str {
        "journal_strike"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        let targets = Targets::shared(ctx.state());
        while !ctx.chaos_shutdown().is_cancelled() {
            let wait = Duration::from_millis(ctx.random().random_range(500..4000));
            let _ = ctx.time().sleep(wait).await;
            let Some(ip) = ctx.process_ips().into_iter().next() else {
                continue;
            };
            if ctx.is_dead(&ip) {
                continue;
            }
            let Some(target) = targets.take() else {
                continue;
            };
            let Some(first) = target.puts.first() else {
                continue;
            };
            let wide = target.puts_only && target.puts.len() > RECORDS_PER_BLOCK;
            let first_block = wide && ctx.random().random_bool(0.5);
            let whole = !first_block && target.puts_only && ctx.random().random_bool(0.3);
            let mut spots: Vec<(&str, u64)> = Vec::new();
            if first_block {
                // Every record of the first hint block and the first entry's
                // header: the records past that block still witness the batch.
                for layout in target.puts.iter().take(RECORDS_PER_BLOCK) {
                    spots.push((&layout.record.path, layout.record.bytes.start + 20));
                }
                spots.push((&first.entry.path, first.entry.bytes.start + 20));
            } else if whole {
                for layout in &target.puts {
                    spots.push((&layout.record.path, layout.record.bytes.start + 20));
                }
                // The entry's header: its declared location runs on through
                // the padding, which no open reads.
                spots.push((&first.entry.path, first.entry.bytes.start + 20));
            } else {
                let at = ctx.random().random_range(0..target.puts.len());
                let layout = &target.puts[at];
                spots.push((&layout.record.path, layout.record.bytes.start + 20));
                spots.push((&layout.entry.path, layout.entry.bytes.start + 20));
            }
            // A phantom write on this disk may have kept an acknowledged
            // batch off the durable image: then there is nothing to rot.
            if spots
                .iter()
                .any(|(path, at)| rot(ctx, &ip, path, *at).is_err())
            {
                assert_reachable!("a strike found its batch past the durable bytes");
                continue;
            }
            if first_block {
                // Its records past the first block are intact (random faults
                // spare them): the batch is witnessed, and two faults on it
                // are evidence the open must refuse, never a torn tail.
                Ledger::shared(ctx.state()).with(|state| state.last.witnessed = true);
                assert_reachable!(
                    "a strike rotted the first hint block and first header of a batch"
                );
            } else if whole {
                assert_reachable!("a strike rotted every hint and the first entry of a batch");
            } else {
                assert_reachable!("a strike rotted a hint and its entry");
            }
            ctx.crash_for(&ip, Duration::from_millis(50))?;
        }
        Ok(())
    }
}

/// The keyed disk's strikes: damage aimed by the records the journal
/// declared, never by its format, then a crash.
///
/// Each strike picks a record of the journal's shard on the node's disk
/// and rots one byte of one of its locations (the record alone is lost),
/// one byte of each of two locations (the whole copy may be lost), or one
/// byte anywhere in a file that holds records (a byte with no key costs the
/// whole copy). The node's next open asks the simulator what the disk
/// shows ([`Disk::Keyed`]) and holds the journal to it.
pub struct KeyStrike;

#[async_trait]
impl FaultInjector for KeyStrike {
    fn name(&self) -> &'static str {
        "key_strike"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        while !ctx.chaos_shutdown().is_cancelled() {
            let wait = Duration::from_millis(ctx.random().random_range(500..4000));
            let _ = ctx.time().sleep(wait).await;
            let Some(ip) = ctx.process_ips().into_iter().next() else {
                continue;
            };
            if ctx.is_dead(&ip) {
                continue;
            }
            let held: Vec<RecordCopy> = ctx
                .record_copies(&ip)?
                .into_iter()
                .filter(|copy| copy.shard == SHARD)
                .collect();
            if held.is_empty() {
                continue;
            }
            // Few records have a long byte key, so some strikes look for one.
            let long: Vec<&RecordCopy> = held
                .iter()
                .filter(|copy| copy.locations.len() == 3)
                .collect();
            let aimed = !long.is_empty() && ctx.random().random_bool(0.3);
            let copy = if aimed {
                long[ctx.random().random_range(0..long.len())]
            } else {
                &held[ctx.random().random_range(0..held.len())]
            };
            let pick = |(path, bytes): &(String, std::ops::Range<u64>)| {
                (path.clone(), ctx.random().random_range(bytes.clone()))
            };
            let draw = ctx.random().random_range(0..10);
            let spots: Vec<(String, u64)> = if draw < 6 {
                let at = if aimed {
                    1
                } else {
                    ctx.random().random_range(0..copy.locations.len())
                };
                if copy.locations.len() == 3 && at == 1 {
                    // A long byte key: its copy in the batch's key area.
                    assert_reachable!("a key strike rotted a long key in its key area");
                }
                vec![pick(&copy.locations[at])]
            } else if draw < 8 {
                if copy.locations.len() < 2 {
                    // Every journal declaration has two locations (hint
                    // record and entry); a record with one has no second
                    // location to rot.
                    continue;
                }
                // Two of its locations, any pair: a long key has three
                // (hint record, key area, entry).
                let n = copy.locations.len();
                let first = ctx.random().random_range(0..n);
                let second = (first + ctx.random().random_range(1..n)) % n;
                vec![pick(&copy.locations[first]), pick(&copy.locations[second])]
            } else {
                // A byte anywhere in a file that holds a location of it, up
                // to the last record there: keyed or not, the simulator
                // counts it.
                let (path, _) = &copy.locations[ctx.random().random_range(0..copy.locations.len())];
                let end = held
                    .iter()
                    .flat_map(|copy| &copy.locations)
                    .filter(|(at, _)| at == path)
                    .map(|(_, bytes)| bytes.end)
                    .max()
                    .unwrap_or(1);
                vec![(path.clone(), ctx.random().random_range(0..end))]
            };
            // The node goes down first and the rot lands while it is down,
            // so the node never reads the rot before the open that follows
            // the crash, and the oracle learns it at that open. A crash
            // that the fault rule refuses leaves the disk alone.
            ctx.crash_for(&ip, Duration::from_millis(50))?;
            if !ctx.is_dead(&ip) {
                continue;
            }
            let _ = ctx.time().sleep(Duration::from_millis(1)).await;
            // The bytes past a file's durable end hold nothing to rot.
            if spots
                .iter()
                .any(|(path, at)| rot(ctx, &ip, path, *at).is_err())
            {
                continue;
            }
            match (draw, spots.len()) {
                (0..6, _) => assert_reachable!("a key strike rotted one location of a record"),
                (6..8, 2) => assert_reachable!("a key strike rotted two locations of a record"),
                _ => assert_reachable!("a key strike rotted a byte of a file"),
            }
        }
        Ok(())
    }
}

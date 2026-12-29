//! Versioned store example: `moonpool-versioned` with a `moonpool-journal`
//! as its log, under crash attrition and every storage fault a disk can make.
//!
//! A single [`VersionedNode`] owns two stores on its simulated disk. Each
//! batch of writes goes first to the journal, keyed by its version, and
//! only once the journal made it durable to the versioned store. Now and
//! then the node commits the versioned store, moves its horizon, and
//! truncates the journal up to [`replay_from`](VersionedStore::replay_from),
//! never further. On every boot it opens both, replays the journal's
//! batches after the store's durable version, and checks every read it
//! makes against a ledger of every version.
//!
//! The ledger lives in the iteration's [`StateHandle`](moonpool_sim::StateHandle),
//! so it outlives the reboots that the node's memory does not. It plays the
//! healthy peer of a replicated system: it holds every batch the journal
//! made durable, and the state at every version.
//!
//! Reads go to random versions of the whole window, during normal work and
//! right after each recovery: gets, scans in several pages while the horizon
//! moves between two of them, reads just above and just below the horizon,
//! and reads past the last version. Each one must be:
//!
//! - the ledger's answer at that version, when the version is readable;
//! - `BelowHorizon` below the horizon, `NotApplied` past the last version;
//! - on the faulty disk only, `Damaged`.
//!
//! # Two disks
//!
//! - [`Disk::Honest`]: only the fault families that never change bytes a
//!   sync reported durable: crashes with their torn, lost and shorn sectors,
//!   failed writes, syncs and writebacks, short transfers, lost directory
//!   entries, slow disks. Nothing explains damage, so the judge is strict: no
//!   damage is ever reported, no open refuses or falls back, and no open
//!   finds a durable version older than the last one a commit acknowledged.
//! - [`Disk::Faulty`]: every family but a failed disk: also rot, read
//!   errors, misdirected and phantom writes. A read equals the ledger or
//!   reports damage; it is never silently wrong. An open may fall back to
//!   the older header, then the journal replays what it lost. After damage
//!   the node rebuilds the store with `create_at` from the ledger at its last
//!   version, as a replica does from a healthy peer, and goes on. The journal
//!   is rebuilt from the ledger in the same way when it refuses to open.
//!
//! A failed sync is an operating error, not a verdict: the store is poisoned,
//! and the node draws between opening again in place, dying with the page
//! cache kept, and losing power.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_journal::{
    Batch as JournalBatch, CommitError as JournalCommitError, ID_SIZE, Id, Journal, JournalConfig,
    JournalId, OpenError as JournalOpenError, ReadError as JournalReadError,
};
use moonpool_sim::{
    FaultContext, FaultInjector, Process, RandomProvider, RebootKind, SimContext,
    SimStorageProvider, SimulationResult, StorageFault, StorageFaultMask, StorageProvider,
    TimeProvider, Workload, assert_always, assert_reachable, assert_sometimes,
};
use moonpool_versioned::{
    ApplyError, Batch, CheckError, CommitError, Config, OpenError, ReadError, StoreId, Version,
    VersionedStore,
};

use crate::support::{invalid_state, unless_shutdown};

/// The versioned store's directory.
const STORE_DIR: &str = "kv";
/// The journal's directory.
const LOG_DIR: &str = "wal";
const STORE_ID: StoreId = StoreId(0x7665_7273_696F_6E65);
const LOG_ID: JournalId = JournalId(0x6B76_5F6C_6F67);
/// The key of the ledger in the `StateHandle`.
const LEDGER: &str = "versioned_ledger";
/// How long the workload keeps the run going.
pub const RUN_FOR: Duration = Duration::from_secs(40);

type Store = VersionedStore<SimStorageProvider>;
type Log = Journal<SimStorageProvider>;

/// Small pages and entries, so that a few hundred writes split, merge and
/// grow the tree many times; a cache of a few pages, so that reads reach
/// the disk.
fn config() -> Config {
    Config {
        page_size: 1024,
        max_key: 24,
        max_value: 64,
        cache_bytes: 8 * 1024,
    }
}

/// The disk the node runs on, which decides how strict the judge is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disk {
    /// Every fault family but a failed disk: damage must be reported, never
    /// hidden.
    Faulty,
    /// Only the families that never change bytes a sync reported durable:
    /// no damage may be reported at all.
    Honest,
}

impl Disk {
    /// The storage fault families this disk allows.
    #[must_use]
    pub const fn faults(self) -> StorageFaultMask {
        let all = StorageFaultMask::all().without(StorageFault::DiskFailure);
        match self {
            Self::Faulty => all,
            // The journal example's honest disk: rot, wrong reads, read
            // errors (a latent sector error stays until the sector is written
            // again), misdirected and phantom writes change or hide bytes a
            // sync made durable.
            Self::Honest => all
                .without(StorageFault::Corruption)
                .without(StorageFault::WrongReads)
                .without(StorageFault::ReadEio)
                .without(StorageFault::Misdirect)
                .without(StorageFault::PhantomWrite),
        }
    }

    fn faulty(self) -> bool {
        self == Self::Faulty
    }
}

/// One operation of a batch, as the journal carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Op {
    Put(Vec<u8>, Vec<u8>),
    Clear(Vec<u8>),
    ClearRange(Vec<u8>, Option<Vec<u8>>),
}

/// The bytes of a batch in the journal.
fn encode(ops: &[Op]) -> Vec<u8> {
    fn bytes(out: &mut Vec<u8>, b: &[u8]) {
        out.extend_from_slice(&u32::try_from(b.len()).expect("small").to_le_bytes());
        out.extend_from_slice(b);
    }
    let mut out = Vec::new();
    for op in ops {
        match op {
            Op::Put(key, value) => {
                out.push(0);
                bytes(&mut out, key);
                bytes(&mut out, value);
            }
            Op::Clear(key) => {
                out.push(1);
                bytes(&mut out, key);
            }
            Op::ClearRange(start, end) => {
                out.push(2);
                bytes(&mut out, start);
                match end {
                    Some(end) => {
                        out.push(1);
                        bytes(&mut out, end);
                    }
                    None => out.push(0),
                }
            }
        }
    }
    out
}

/// The batch in `bytes`, which [`encode`] wrote.
fn decode(bytes: &[u8]) -> Vec<Op> {
    fn take<'a>(bytes: &mut &'a [u8], len: usize) -> &'a [u8] {
        let (head, rest) = bytes.split_at(len);
        *bytes = rest;
        head
    }
    fn field(bytes: &mut &[u8]) -> Vec<u8> {
        let len = u32::from_le_bytes(take(bytes, 4).try_into().expect("4 bytes"));
        take(bytes, usize::try_from(len).expect("small")).to_vec()
    }
    let mut bytes = bytes;
    let mut ops = Vec::new();
    while let Some((&tag, rest)) = bytes.split_first() {
        bytes = rest;
        ops.push(match tag {
            0 => {
                let key = field(&mut bytes);
                Op::Put(key, field(&mut bytes))
            }
            1 => Op::Clear(field(&mut bytes)),
            _ => {
                let start = field(&mut bytes);
                let bounded = take(&mut bytes, 1)[0] == 1;
                Op::ClearRange(start, bounded.then(|| field(&mut bytes)))
            }
        });
    }
    ops
}

/// The store's batch of `ops`.
fn batch_of(ops: &[Op]) -> Batch {
    let mut batch = Batch::new();
    for op in ops {
        match op {
            Op::Put(key, value) => batch.put(key.clone(), value.clone()),
            Op::Clear(key) => batch.clear(key.clone()),
            Op::ClearRange(start, Some(end)) => batch.clear_range(start.clone()..end.clone()),
            Op::ClearRange(start, None) => batch.clear_range(start.clone()..),
        };
    }
    batch
}

/// The journal identity of the batch at `version`.
fn id_of(version: Version) -> Id {
    let mut id = [0; ID_SIZE];
    id[..8].copy_from_slice(&version.to_le_bytes());
    id[8..16].copy_from_slice(&version.rotate_left(29).to_le_bytes());
    id
}

/// Every version of every key: what the store must answer.
type History = Vec<(Version, Option<Vec<u8>>)>;

/// What the node made durable, shared across its reboots.
#[derive(Clone, Default)]
pub struct Ledger(Arc<Mutex<LedgerState>>);

#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "four independent marks that outlive a reboot, not a state machine"
)]
struct LedgerState {
    /// Every key's history, over every version the journal made durable.
    keys: BTreeMap<Vec<u8>, History>,
    /// The batches at or above the journal's floor, as the journal holds them.
    batches: BTreeMap<Version, Vec<u8>>,
    /// The journal's floor: it holds no batch below.
    floor: Version,
    /// The last version the journal made durable.
    last: Version,
    /// A batch whose journal commit did not answer: the next open of the
    /// journal says whether it landed.
    pending: Option<(Version, Vec<u8>)>,
    /// The versioned store exists.
    created: bool,
    /// The last version a commit of the store acknowledged.
    durable: Version,
    /// The floor the next journal commit raises to: the store's
    /// `replay_from()` at its last commit.
    next_floor: Version,
    /// A store commit was under way.
    committing: bool,
    /// A rebuild of the store from the ledger is under way.
    rebuilding: bool,
    /// The journal must be rebuilt from the ledger.
    rebuild_log: bool,
    /// Batches applied to the store.
    applied: u64,
}

impl LedgerState {
    /// The journal made the batch at `version` durable.
    fn ack(&mut self, version: Version, bytes: Vec<u8>) {
        for op in decode(&bytes) {
            match op {
                Op::Put(key, value) => self.set(key, version, Some(value)),
                Op::Clear(key) => self.set(key, version, None),
                Op::ClearRange(start, end) => {
                    let live: Vec<_> = self
                        .keys
                        .range(start..)
                        .filter(|(key, _)| end.as_ref().is_none_or(|end| *key < end))
                        .map(|(key, _)| key.clone())
                        .collect();
                    for key in live {
                        self.set(key, version, None);
                    }
                }
            }
        }
        self.batches.insert(version, bytes);
        self.last = version;
        self.pending = None;
    }

    fn set(&mut self, key: Vec<u8>, version: Version, value: Option<Vec<u8>>) {
        let history = self.keys.entry(key).or_default();
        match history.last_mut() {
            Some((at, held)) if *at == version => *held = value,
            Some((_, None)) | None if value.is_none() => {}
            _ => history.push((version, value)),
        }
    }

    fn get(&self, key: &[u8], version: Version) -> Option<Vec<u8>> {
        let history = self.keys.get(key)?;
        let at = history.partition_point(|(v, _)| *v <= version);
        history[..at].last().and_then(|(_, value)| value.clone())
    }

    /// Every live pair at `version`, in key order.
    fn state(&self, version: Version) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.keys
            .keys()
            .filter_map(|key| self.get(key, version).map(|value| (key.clone(), value)))
            .collect()
    }

    /// The journal's floor moved to `floor`.
    fn truncate(&mut self, floor: Version) {
        self.floor = self.floor.max(floor);
        self.batches = self.batches.split_off(&self.floor);
    }
}

impl Ledger {
    /// The iteration's ledger, published on first use.
    fn shared(state: &moonpool_sim::StateHandle) -> Self {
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

    /// How many batches the store applied in the run.
    #[must_use]
    pub fn applied(&self) -> u64 {
        self.with(|state| state.applied)
    }
}

/// Why one opening of the stores ended.
#[derive(Debug)]
enum Ended {
    /// The storage failed: the stores are poisoned or not open.
    Io(String),
    /// The store reported damage (on the faulty disk): rebuild it.
    Damaged,
}

/// The node that owns the two stores, on its [`Disk`].
pub struct VersionedNode(pub Disk);

#[async_trait]
impl Process for VersionedNode {
    fn name(&self) -> &'static str {
        "versioned_node"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let ledger = Ledger::shared(ctx.state());
        let disk = self.0;
        loop {
            let Some(ended) = unless_shutdown(ctx, Box::pin(live(ctx, &ledger, disk))).await else {
                return Ok(());
            };
            match ended {
                Ended::Damaged => {
                    assert_always!(disk.faulty(), "only a faulty disk damages the store");
                    ledger.with(|state| state.rebuilding = true);
                }
                Ended::Io(error) => react(ctx, &error).await?,
            }
        }
    }
}

/// After an I/O error: the store is poisoned, and the page cache may hold
/// bytes a failed writeback never wrote. The next open must not trust them,
/// so the node draws what it does: open again in place, or die and come back.
async fn react(ctx: &SimContext, error: &str) -> SimulationResult<()> {
    tracing::debug!(error, "versioned node: an I/O error ended the stores");
    let reaction = ctx.random().random_range(0..3);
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

fn io(error: impl std::fmt::Display) -> Ended {
    Ended::Io(error.to_string())
}

/// One opening: open the journal and the store, replay, check, then work
/// until an error ends it.
async fn live(ctx: &SimContext, ledger: &Ledger, disk: Disk) -> Ended {
    let mut log = match open_log(ctx, ledger, disk).await {
        Ok(log) => log,
        Err(ended) => return ended,
    };
    let mut store = match open_store(ctx, ledger, disk, &mut log).await {
        Ok(store) => store,
        Err(ended) => return ended,
    };
    // Reads right after the recovery, at the edges of the window first.
    for _ in 0..8 {
        if let Err(ended) = read(ctx, &mut store, ledger, disk).await {
            return ended;
        }
    }
    if let Err(ended) = check(&mut store, disk).await {
        return ended;
    }
    loop {
        if let Err(ended) = step(ctx, &mut store, &mut log, ledger, disk).await {
            return ended;
        }
        let pause = Duration::from_millis(ctx.random().random_range(1..20));
        // A sleep only fails at shutdown, which the caller watches for.
        let _ = ctx.time().sleep(pause).await;
    }
}

/// Open the journal, or create it, or rebuild it from the ledger when it
/// refuses on evidence of damage (on the faulty disk only). Then settle the
/// batch that was in flight: the journal holds it, or not.
async fn open_log(ctx: &SimContext, ledger: &Ledger, disk: Disk) -> Result<Log, Ended> {
    let provider = ctx.storage().clone();
    if ledger.with(|state| state.rebuild_log) {
        return rebuild_log(ctx, ledger).await;
    }
    let mut log = match Log::open(provider.clone(), LOG_DIR, LOG_ID, JournalConfig::small()).await {
        Ok(Some((log, _))) => log,
        Ok(None) => {
            assert_always!(
                ledger.with(|state| state.last == 0 && state.floor == 0),
                "the journal is gone only before its first batch"
            );
            Log::create(provider, LOG_DIR, LOG_ID, JournalConfig::small(), b"")
                .await
                .map_err(io)?
        }
        Err(JournalOpenError::Io(error)) => return Err(io(error)),
        Err(error) if error.is_evidence() => {
            assert_always!(
                disk.faulty(),
                "the journal refuses to open only on a faulty disk",
                { "error" => error.to_string() }
            );
            ledger.with(|state| state.rebuild_log = true);
            return rebuild_log(ctx, ledger).await;
        }
        Err(error) => return Err(io(error)),
    };
    // The batch stays pending until it is settled: a kill during the read
    // below must not make the ledger forget a batch the journal may hold.
    if let Some((version, bytes)) = ledger.with(|state| state.pending.clone()) {
        match log.read(version).await {
            Ok(entry) => {
                assert_always!(
                    entry.payload == bytes,
                    "the batch in flight is whole or absent",
                    {
                        "version" => version,
                        "held" => entry.payload.len(),
                        "sent" => bytes.len(),
                        "last" => ledger.with(|state| state.last),
                        "stamp" => entry.stamp
                    }
                );
                assert_reachable!("a batch in flight at the crash was durable");
                ledger.with(|state| state.ack(version, bytes));
            }
            Err(JournalReadError::Io(error)) => return Err(io(error)),
            Err(JournalReadError::Empty { .. }) => {
                ledger.with(|state| state.pending = None);
                assert_reachable!("a batch in flight at the crash was lost");
            }
            Err(error) => {
                // Damaged is not absent: the batch was written, so its version
                // is taken. The ledger holds the peer's copy: the node takes
                // it and writes the journal again from the ledger.
                assert_always!(
                    disk.faulty(),
                    "the journal finds no batch damaged on an honest disk",
                    { "error" => error.to_string() }
                );
                assert_reachable!("a batch in flight at the crash was found damaged");
                ledger.with(|state| {
                    state.ack(version, bytes);
                    state.rebuild_log = true;
                });
                return rebuild_log(ctx, ledger).await;
            }
        }
    }
    Ok(log)
}

/// Write the journal again from the ledger: every batch at or above its
/// floor, as a node rebuilds from its peers.
async fn rebuild_log(ctx: &SimContext, ledger: &Ledger) -> Result<Log, Ended> {
    let provider = ctx.storage().clone();
    moonpool_journal::destroy(&provider, LOG_DIR)
        .await
        .map_err(io)?;
    let mut log = Log::create(provider, LOG_DIR, LOG_ID, JournalConfig::small(), b"")
        .await
        .map_err(io)?;
    let (batches, floor) = ledger.with(|state| {
        state.pending = None;
        (state.batches.clone(), state.floor)
    });
    let mut batch = JournalBatch::new();
    batch.truncate_prefix(floor);
    log.commit(batch).await.map_err(io)?;
    for (version, bytes) in batches {
        let mut batch = JournalBatch::new();
        batch.put(version, version, id_of(version), bytes);
        log.commit(batch).await.map_err(io)?;
    }
    ledger.with(|state| state.rebuild_log = false);
    assert_reachable!("the node rebuilt its journal from the ledger");
    Ok(log)
}

/// Open the store (or create it, or rebuild it), judge what the open found,
/// and replay the journal's batches after its durable version.
async fn open_store(
    ctx: &SimContext,
    ledger: &Ledger,
    disk: Disk,
    log: &mut Log,
) -> Result<Store, Ended> {
    let provider = ctx.storage().clone();
    let (created, rebuilding, committing) = ledger.with(|state| {
        (
            state.created,
            state.rebuilding,
            std::mem::take(&mut state.committing),
        )
    });
    if committing {
        assert_reachable!("a crash or an error cut a commit of the store");
    }
    if rebuilding {
        return rebuild_store(ctx, ledger).await;
    }
    let (mut store, recovery) =
        match Store::open(provider.clone(), STORE_DIR, STORE_ID, config()).await {
            Ok(Some(found)) => found,
            Ok(None) => {
                assert_always!(!created, "a store once created is never gone");
                let store = Store::create(provider, STORE_DIR, STORE_ID, config())
                    .await
                    .map_err(io)?;
                ledger.with(|state| state.created = true);
                return Ok(store);
            }
            Err(OpenError::Io(error)) => return Err(io(error)),
            Err(OpenError::Damaged(reason)) => {
                assert_always!(
                    disk.faulty(),
                    "the store refuses to open only on a faulty disk",
                    { "reason" => reason }
                );
                assert_reachable!("an open found the store damaged");
                ledger.with(|state| state.rebuilding = true);
                return rebuild_store(ctx, ledger).await;
            }
            Err(error) => {
                assert_always!(false, "a store opens, or refuses on damage", {
                    "error" => error.to_string()
                });
                return Err(io(error));
            }
        };
    let (acked, floor, last) = ledger.with(|state| (state.durable, state.floor, state.last));
    let durable = recovery.durable_version;
    if recovery.fell_back {
        assert_always!(disk.faulty(), "an open falls back only on a faulty disk");
        assert_reachable!("an open fell back to the older header");
    }
    // On the faulty disk rot can take the newest header after its commit
    // read it back: the open then takes the older one, as after a torn
    // header, and the journal replays what it lost. On the honest disk
    // nothing explains it.
    if durable < acked {
        assert_reachable!("an open on a faulty disk lost the newest header");
    }
    assert_always!(
        durable >= acked || disk.faulty(),
        "an open keeps every version a commit called durable (on a faulty disk, the journal replays it)",
        { "durable" => durable, "acked" => acked }
    );
    assert_always!(
        durable + 1 >= floor,
        "the journal holds every batch the store needs",
        { "durable" => durable, "floor" => floor }
    );
    assert_always!(
        durable <= last,
        "the store holds no version the journal never made durable",
        { "durable" => durable, "last" => last }
    );
    ledger.with(|state| state.durable = state.durable.min(durable));
    replay(&mut store, ledger, log, disk, durable, last).await?;
    Ok(store)
}

/// Replay the batches after `durable` up to `last` from the journal, each
/// checked against the ledger; on a faulty disk a batch the journal lost
/// comes from the ledger, the healthy peer.
async fn replay(
    store: &mut Store,
    ledger: &Ledger,
    log: &mut Log,
    disk: Disk,
    durable: Version,
    last: Version,
) -> Result<(), Ended> {
    let mut replayed = 0;
    for version in durable + 1..=last {
        let Some(bytes) = ledger.with(|state| state.batches.get(&version).cloned()) else {
            // No batch at this version: the versions have gaps.
            continue;
        };
        let held = match log.read(version).await {
            Ok(entry) => {
                assert_always!(
                    entry.payload == bytes,
                    "the journal returns the batch it was given"
                );
                entry.payload
            }
            Err(JournalReadError::Io(error)) => return Err(io(error)),
            Err(error) => {
                // The ledger is the healthy peer.
                assert_always!(
                    disk.faulty(),
                    "the journal loses no batch on an honest disk",
                    { "error" => error.to_string() }
                );
                assert_reachable!("a replay took a batch from the peer");
                bytes
            }
        };
        apply(store, ledger, version, &held, disk).await?;
        replayed += 1;
    }
    if replayed > 0 {
        assert_reachable!("an open replayed batches from the journal");
    }
    Ok(())
}

/// Delete the store and build it again from the ledger at its last version,
/// with `create_at`, as a replica does from a healthy peer. A crash in the
/// middle leaves `rebuilding` set, and the next boot starts over.
async fn rebuild_store(ctx: &SimContext, ledger: &Ledger) -> Result<Store, Ended> {
    let provider = ctx.storage().clone();
    let path = format!("{STORE_DIR}/versioned");
    if provider.exists(&path).await.map_err(io)? {
        provider.delete(&path).await.map_err(io)?;
    }
    let (last, image) = ledger.with(|state| (state.last, state.state(state.last)));
    let store = if last == 0 {
        Store::create(provider, STORE_DIR, STORE_ID, config()).await
    } else {
        Store::create_at(provider, STORE_DIR, STORE_ID, config(), last, image).await
    };
    let store = store.map_err(io)?;
    ledger.with(|state| {
        state.rebuilding = false;
        state.created = true;
        state.durable = last;
        state.next_floor = store.replay_from();
    });
    assert_reachable!("the node rebuilt its store from the ledger");
    Ok(store)
}

/// Apply the batch `bytes` at `version` to the store.
async fn apply(
    store: &mut Store,
    ledger: &Ledger,
    version: Version,
    bytes: &[u8],
    disk: Disk,
) -> Result<(), Ended> {
    match store.apply(version, &batch_of(&decode(bytes))).await {
        Ok(()) => {
            ledger.with(|state| state.applied += 1);
            Ok(())
        }
        Err(ApplyError::Damaged(damage)) => damaged(disk, &damage.to_string()),
        Err(error @ ApplyError::Io(_)) => Err(io(error)),
        Err(error) => {
            assert_always!(false, "the store applies every batch the node gives it", {
                "error" => error.to_string()
            });
            Err(io(error))
        }
    }
}

/// The store reported damage: on the faulty disk, a verdict the node acts on.
fn damaged<T>(disk: Disk, what: &str) -> Result<T, Ended> {
    assert_always!(disk.faulty(), "the store reports damage only on a faulty disk", {
        "damage" => what
    });
    assert_reachable!("the store found a page damaged");
    Err(Ended::Damaged)
}

/// Every rule of the store, at every readable version.
async fn check(store: &mut Store, disk: Disk) -> Result<(), Ended> {
    match store.check_invariants().await {
        Ok(()) => Ok(()),
        Err(CheckError::Unreadable(what)) => damaged(disk, &what),
        Err(CheckError::Broken(rule)) => {
            assert_always!(false, "the store keeps its rules", { "rule" => rule });
            Err(Ended::Damaged)
        }
    }
}

/// A random key: short keys over a small alphabet, so that keys are
/// prefixes of each other, the empty key, and keys of the largest size.
fn key(ctx: &SimContext) -> Vec<u8> {
    let max = config().max_key;
    match ctx.random().random_range(0..20) {
        0 => Vec::new(),
        1 => vec![b'k'; max],
        _ => {
            let len = ctx.random().random_range(1..4);
            (0..len)
                .map(|_| b"abcd"[ctx.random().random_range(0..4)])
                .collect()
        }
    }
}

fn value(ctx: &SimContext, version: Version) -> Vec<u8> {
    let max = config().max_value;
    let len = match ctx.random().random_range(0..10) {
        0 => 0,
        1 => max,
        _ => ctx.random().random_range(1..max / 2),
    };
    (0..len)
        .map(|at| u8::try_from((version + at as u64) % 251).expect("a byte"))
        .collect()
}

/// A random batch: puts, clears and range clears; an empty one now and then.
fn draw(ctx: &SimContext, version: Version) -> Vec<Op> {
    let len = match ctx.random().random_range(0..12) {
        0 => 0,
        1 => ctx.random().random_range(20..60),
        _ => ctx.random().random_range(1..8),
    };
    (0..len)
        .map(|_| match ctx.random().random_range(0..20) {
            0 => {
                let (a, b) = (key(ctx), key(ctx));
                let (start, end) = if a <= b { (a, b) } else { (b, a) };
                Op::ClearRange(start, ctx.random().random_bool(0.8).then_some(end))
            }
            1..=4 => Op::Clear(key(ctx)),
            _ => Op::Put(key(ctx), value(ctx, version)),
        })
        .collect()
}

/// One step: a batch through the journal into the store, and now and then a
/// commit, a horizon move, reads and a check.
async fn step(
    ctx: &SimContext,
    store: &mut Store,
    log: &mut Log,
    ledger: &Ledger,
    disk: Disk,
) -> Result<(), Ended> {
    let version = store.applied_version() + ctx.random().random_range(1..3);
    let ops = draw(ctx, version);
    if ops.is_empty() {
        assert_reachable!("the node applied an empty batch");
    }
    let bytes = encode(&ops);
    let mut batch = JournalBatch::new();
    let floor = ledger.with(|state| state.next_floor.max(state.floor));
    batch.truncate_prefix(floor);
    batch.put(version, version, id_of(version), bytes.clone());
    ledger.with(|state| state.pending = Some((version, bytes.clone())));
    match log.commit(batch).await {
        Ok(()) => ledger.with(|state| {
            state.ack(version, bytes.clone());
            state.truncate(floor);
        }),
        Err(JournalCommitError::Io { .. }) => return Err(Ended::Io("journal commit".into())),
        Err(error) => {
            assert_always!(false, "the journal takes every batch", {
                "error" => error.to_string()
            });
            return Err(io(error));
        }
    }
    apply(store, ledger, version, &bytes, disk).await?;
    if ctx.random().random_bool(0.3) {
        let window = ctx.random().random_range(0..40);
        let horizon = store
            .applied_version()
            .saturating_sub(window)
            .max(store.horizon());
        store.set_horizon(horizon).map_err(io)?;
    }
    if ctx.random().random_bool(0.15) {
        ledger.with(|state| state.committing = true);
        match store.commit().await {
            Ok(()) => ledger.with(|state| {
                state.committing = false;
                state.durable = store.durable_version();
                state.next_floor = store.replay_from();
            }),
            Err(error @ (CommitError::Io(_) | CommitError::Poisoned)) => return Err(io(error)),
        }
    }
    for _ in 0..ctx.random().random_range(0..3) {
        read(ctx, store, ledger, disk).await?;
    }
    if ctx.random().random_bool(0.05) {
        check(store, disk).await?;
    }
    Ok(())
}

/// A version to read at: anywhere in the window, at its edges, or just
/// outside it.
fn version_to_read(ctx: &SimContext, store: &Store) -> Version {
    let (horizon, applied) = (store.horizon(), store.applied_version());
    match ctx.random().random_range(0..8) {
        0 => horizon,
        1 => horizon.saturating_sub(1),
        2 => applied,
        3 => applied + 1,
        _ => ctx.random().random_range(horizon..applied + 1),
    }
}

/// Judge a refusal of a read at `version`: below the horizon, not applied
/// yet, or damage on the faulty disk. `Ok(true)` when the read must answer.
fn judge_refusal(
    store: &Store,
    version: Version,
    error: Option<ReadError>,
    disk: Disk,
) -> Result<bool, Ended> {
    let (horizon, applied) = (store.horizon(), store.applied_version());
    let readable = horizon <= version && version <= applied;
    match error {
        None => {
            assert_always!(readable, "a read is answered only inside the window", {
                "version" => version, "horizon" => horizon, "applied" => applied
            });
            Ok(true)
        }
        Some(ReadError::BelowHorizon { .. }) => {
            assert_always!(
                version < horizon,
                "a read is refused below the horizon only"
            );
            assert_reachable!("a read below the horizon was refused");
            Ok(false)
        }
        Some(ReadError::NotApplied { .. }) => {
            assert_always!(
                version > applied,
                "a read is refused past the last version only"
            );
            assert_reachable!("a read past the last version was refused");
            Ok(false)
        }
        Some(ReadError::Damaged(damage)) => damaged(disk, &damage.to_string()),
        Some(error @ (ReadError::Io(_) | ReadError::Poisoned)) => Err(io(error)),
    }
}

/// One read at a random version, judged against the ledger: a get, or a
/// scan in several pages, between which the horizon may move.
async fn read(
    ctx: &SimContext,
    store: &mut Store,
    ledger: &Ledger,
    disk: Disk,
) -> Result<(), Ended> {
    let version = version_to_read(ctx, store);
    if ctx.random().random_bool(0.5) {
        let key = key(ctx);
        let answer = store.get(&key, version).await;
        let (got, error) = match answer {
            Ok(got) => (Some(got), None),
            Err(error) => (None, Some(error)),
        };
        if judge_refusal(store, version, error, disk)? {
            let want = ledger.with(|state| state.get(&key, version));
            assert_always!(got == Some(want), "a get answers the value at its version");
        }
        return Ok(());
    }
    let limit = ctx.random().random_range(1..9);
    let start = key(ctx);
    let mut from = start.clone();
    let want: Vec<_> = ledger.with(|state| state.state(version.min(state.last)));
    let mut pages = 0;
    loop {
        let answer = store.scan(from.clone().., version, limit).await;
        let (page, error) = match answer {
            Ok(page) => (Some(page), None),
            Err(error) => (None, Some(error)),
        };
        if !judge_refusal(store, version, error, disk)? {
            if pages > 0 {
                assert_reachable!("a scan was refused between two of its pages");
            }
            return Ok(());
        }
        let page = page.expect("answered");
        let expected: Vec<_> = want
            .iter()
            .filter(|(key, _)| *key >= from)
            .take(limit)
            .cloned()
            .collect();
        assert_always!(
            page.entries == expected,
            "a scan answers the pairs at its version"
        );
        if page.entries.len() < limit {
            assert_always!(page.next.is_none(), "a short page ends the scan");
        }
        pages += 1;
        let Some(next) = page.next else {
            if pages > 2 {
                assert_reachable!("a scan read three pages or more");
            }
            return Ok(());
        };
        from = next;
        // The horizon may pass the scan's version between two pages.
        if ctx.random().random_bool(0.3) {
            let horizon =
                (store.horizon() + ctx.random().random_range(0..4)).min(store.applied_version());
            store.set_horizon(horizon).map_err(io)?;
        }
    }
}

/// The workload: keeps the run going, then checks that the node worked.
pub struct VersionedWorkload;

#[async_trait]
impl Workload for VersionedWorkload {
    fn name(&self) -> &'static str {
        "versioned_client"
    }

    /// Run for [`RUN_FOR`], then wait until the node has applied batches
    /// again: once the faults stop it must get back to work, however long
    /// its last outage was. The runner's stall budget is the far limit.
    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let sleep = |d| async move {
            ctx.time()
                .sleep(d)
                .await
                .map_err(|e| invalid_state(format!("sleep failed: {e}")))
        };
        sleep(RUN_FOR).await?;
        let ledger = Ledger::shared(ctx.state());
        let before = ledger.applied();
        while ledger.applied() < before + 20 {
            sleep(Duration::from_millis(100)).await?;
        }
        assert_reachable!("the node applied batches after the run ended");
        Ok(())
    }

    async fn check(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let applied = ctx
            .state()
            .get::<Ledger>(LEDGER)
            .map_or(0, |ledger| ledger.applied());
        assert_sometimes!(
            applied > 100,
            "the node applied more than 100 batches in a run"
        );
        assert_always!(applied > 0, "the node applies batches in every run");
        Ok(())
    }
}

/// Aimed rot on the faulty disk: one byte of the store's file on the durable
/// image, anywhere (a node, a chunk of the map, a page of the record, a
/// header), now and then two bytes in both header slots, and then often a
/// crash. The random families rarely land on a page the store reads again;
/// these do, so every read path must catch the damage by its checksum.
pub struct StoreStrike;

#[async_trait]
impl FaultInjector for StoreStrike {
    fn name(&self) -> &'static str {
        "versioned_strike"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        let path = format!("{STORE_DIR}/versioned");
        let page = config().page_size as u64;
        while !ctx.chaos_shutdown().is_cancelled() {
            let wait = Duration::from_millis(ctx.random().random_range(300..3000));
            let _ = ctx.time().sleep(wait).await;
            let Some(ip) = ctx.process_ips().into_iter().next() else {
                continue;
            };
            if ctx.is_dead(&ip) {
                continue;
            }
            let Ok(image) = ctx.durable_bytes(&ip, &path) else {
                continue;
            };
            let len = image.len() as u64;
            if len < 2 * page {
                continue;
            }
            let spots = if ctx.random().random_bool(0.05) {
                assert_reachable!("a strike rotted both headers of the store");
                vec![8, page + 8]
            } else {
                vec![ctx.random().random_range(0..len)]
            };
            if spots
                .iter()
                .any(|at| ctx.corrupt_bytes(&ip, &path, *at..*at + 1).is_err())
            {
                continue;
            }
            assert_reachable!("a strike rotted a byte of the store");
            if ctx.random().random_bool(0.5) {
                ctx.crash_for(&ip, Duration::from_millis(50))?;
            }
        }
        Ok(())
    }
}

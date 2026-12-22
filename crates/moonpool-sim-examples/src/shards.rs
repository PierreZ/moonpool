//! A small program that is right by construction, on the surface of
//! `shard!` and `record!`: a self-test of the fault engine.
//!
//! Six [`ShardNode`]s each hold a copy of the shard [`SHARD`] in two files
//! of their own: [`RECORDS`] records, each at two locations (a slot of the
//! index and a slot of the data), declared with `record!` before the writes.
//! The workload writes new versions of the records into a shared truth in
//! memory, and each node brings its files up to it. A node reads every
//! record on each turn of its loop and writes again each one that does not
//! read. There is no network and no storage library, so the program stays
//! small enough to be sure that it is right: a run where the fault engine
//! says that a shard went below its rule shows a fault of the engine, or of
//! the simulated disk.
//!
//! The shard keeps a majority (`Keep::Majority`). A node lists itself as a
//! member once its whole copy is durable and undamaged, and takes itself out
//! when it finds that a wipe took its files. A [`ShardStrike`] rots bytes of the records
//! that the nodes declared, and lets the engine refuse it.
//!
//! What the run checks:
//!
//! - **The engine's own checks**: no set of the shard goes below its rule,
//!   and every shard is back within it after the faults stop.
//! - **Safe, by the nodes alone.** Each node reports the records that it
//!   cannot read and the ones that it writes again. No record is unreadable
//!   on more members at once than a majority can lose. A report comes after
//!   the damage, and a node stops counting a record when it writes it again,
//!   so the count is never above the damage on the disks. It shares no code
//!   with the fault engine.
//! - **It heals.** Once the faults have stopped for a while, every node is a
//!   member and reads every record at the last version on a new turn, and the
//!   engine counts no copy lost.
//!
//! A node lives on after a disk error, and never crashes itself. The engine
//! admits such an error at the price of a crash and keeps that room until the
//! machine restarts, so two of them hold back the other faults until then.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_sim::shard::Keep;
use moonpool_sim::{
    FaultContext, FaultInjector, OpenOptions, Process, RandomProvider, SimContext,
    SimulationResult, StorageFile, StorageProvider, TimeProvider, Workload, assert_always,
    assert_reachable, assert_sometimes, record, shard,
};

use crate::support::unless_shutdown;

/// The shard that the nodes hold.
pub const SHARD: &str = "shards/main";

/// The nodes of the group.
pub const NODES: usize = 6;

/// The records of the shard.
const RECORDS: u64 = 16;

/// The directory of a node's store, and its two files.
const DIR: &str = "main";
const INDEX: &str = "main/index";
const DATA: &str = "main/data";

/// The bytes of one record in the index, and in the data: whole sectors.
const INDEX_SLOT: usize = 512;
const DATA_SLOT: usize = 1536;

/// How long the faults run: the builder's `chaos_duration`.
pub const CHAOS: Duration = Duration::from_secs(30);

/// How long before the end the nodes must have read every record again: a few
/// turns.
const LAST_LOOK: Duration = Duration::from_secs(3);

/// The quiet tail after the faults. It outlasts the longest recovery delay
/// of a reboot (10 s), with room to write a copy again.
const TAIL: Duration = Duration::from_secs(15);

/// The state key of what the nodes share.
const CLUSTER: &str = "shards_cluster";

/// The bytes of version `version` of the record `id` in a slot of `len`
/// bytes: the version, then bytes that both decide. A slot that holds
/// anything else is damaged, so no checksum is needed.
fn slot_of(id: u64, version: u64, len: usize) -> Vec<u8> {
    let mut state = (id + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ version.rotate_left(32);
    let mut bytes = version.to_le_bytes().to_vec();
    while bytes.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend(state.to_le_bytes());
    }
    bytes.truncate(len);
    bytes
}

/// The version that the slot `bytes` of the record `id` holds; `None` when
/// the slot is damaged.
fn version_in(id: u64, bytes: &[u8]) -> Option<u64> {
    let version = u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?);
    (bytes == slot_of(id, version, bytes.len())).then_some(version)
}

/// Where the slot of the record `id` starts, in a file of `len`-byte slots.
fn offset(id: u64, len: usize) -> u64 {
    id * len as u64
}

/// What the nodes and the workload share across reboots.
#[derive(Clone, Default)]
pub struct Cluster(Arc<Mutex<ClusterState>>);

#[derive(Default)]
struct ClusterState {
    /// The last version of each record that the workload wrote.
    truth: BTreeMap<u64, u64>,
    /// The nodes that hold a whole copy: the members that `shard!` lists.
    members: BTreeSet<String>,
    /// For each node that runs, the records that it could not read and did
    /// not write again yet.
    bad: BTreeMap<String, BTreeSet<u64>>,
    /// For each node, the version that it read of each record on its last
    /// turn. The workload clears it before the last look, so that only a turn
    /// after the faults counts.
    read: BTreeMap<String, BTreeMap<u64, u64>>,
    /// A record was unreadable on as many members as the rule allows.
    at_limit: bool,
}

impl Cluster {
    /// The iteration's cluster, published on first use.
    #[must_use]
    pub fn shared(state: &moonpool_sim::StateHandle) -> Self {
        if let Some(cluster) = state.get::<Self>(CLUSTER) {
            return cluster;
        }
        let cluster = Self::default();
        state.publish(CLUSTER, cluster.clone());
        cluster
    }

    fn with<T>(&self, f: impl FnOnce(&mut ClusterState) -> T) -> T {
        f(&mut self
            .0
            .lock()
            .expect("cluster lock poisoned: prior task panicked"))
    }

    /// List `me` among the members, or take it out, and declare the shard.
    fn declare(&self, me: &str, member: bool) {
        let members = self.with(|state| {
            if member {
                state.members.insert(me.to_string());
            } else {
                state.members.remove(me);
            }
            state.judge();
            state.members.clone()
        });
        shard!(SHARD, keep = Keep::Majority, members = members);
    }
}

impl ClusterState {
    /// No record is unreadable on more members than a majority can lose.
    fn judge(&mut self) {
        let of = self.members.len();
        // The rule, written again here: the check shares no code with the
        // fault engine.
        let may_lose = of.saturating_sub(of / 2 + 1);
        for id in 0..RECORDS {
            let on = self
                .members
                .iter()
                .filter(|node| self.bad.get(*node).is_some_and(|bad| bad.contains(&id)))
                .count();
            assert_always!(
                on <= may_lose,
                "shards: a majority of the members can read each record",
                { "record" => id, "unreadable" => on, "members" => of }
            );
            self.at_limit |= on > 0 && on == may_lose;
        }
    }

    /// Node `me` read its files: `bad` are the records that do not read.
    fn found(&mut self, me: &str, bad: BTreeSet<u64>) {
        self.bad.insert(me.to_string(), bad);
        self.judge();
    }

    /// Node `me` writes the record `id` again now. Whether the write lands,
    /// the disk shows, and the next turn reports it.
    fn rewrites(&mut self, me: &str, id: u64) {
        if let Some(bad) = self.bad.get_mut(me) {
            bad.remove(&id);
        }
    }
}

/// What a node knows of its damage ends with its boot. It stays a member: a
/// crash keeps the files, and the engine judges every fault on them.
struct Forget {
    cluster: Cluster,
    me: String,
}

impl Drop for Forget {
    fn drop(&mut self) {
        self.cluster.with(|state| state.bad.remove(&self.me));
    }
}

/// The two open files of a node's copy.
struct Store<F> {
    index: F,
    data: F,
    /// The records that a write or a sync failed on, or that no sync covered
    /// yet: the disk may not hold what a read shows, so only a new write and
    /// a sync that succeeds make them durable.
    unsynced: BTreeSet<u64>,
}

/// Read a slot whole. A file that ends too early is an error, as a sector
/// that does not read is.
async fn read_slot<F: StorageFile>(file: &F, id: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; len];
    let mut done = 0;
    while done < len {
        let n = file
            .read_at(offset(id, len) + done as u64, &mut bytes[done..])
            .await?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        done += n;
    }
    Ok(bytes)
}

/// Write a slot whole.
async fn write_slot<F: StorageFile>(file: &F, id: u64, bytes: &[u8]) -> io::Result<()> {
    let mut done = 0;
    while done < bytes.len() {
        let n = file
            .write_at(offset(id, bytes.len()) + done as u64, &bytes[done..])
            .await?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        done += n;
    }
    Ok(())
}

impl<F: StorageFile> Store<F> {
    /// The version of the record `id`; `None` when one of its slots does not
    /// read, is damaged, or holds another version than the other slot.
    async fn read(&self, id: u64) -> Option<u64> {
        let index = read_slot(&self.index, id, INDEX_SLOT).await.ok()?;
        let data = read_slot(&self.data, id, DATA_SLOT).await.ok()?;
        let version = version_in(id, &index)?;
        (version_in(id, &data) == Some(version)).then_some(version)
    }

    /// Write version `version` of the record `id` at both of its locations.
    async fn write(&mut self, id: u64, version: u64) -> io::Result<()> {
        self.unsynced.insert(id);
        let (index, data) = (offset(id, INDEX_SLOT), offset(id, DATA_SLOT));
        record!(
            SHARD,
            id,
            [
                (INDEX, index..index + INDEX_SLOT as u64),
                (DATA, data..data + DATA_SLOT as u64)
            ]
        );
        write_slot(&self.index, id, &slot_of(id, version, INDEX_SLOT)).await?;
        write_slot(&self.data, id, &slot_of(id, version, DATA_SLOT)).await
    }

    /// Make every write durable.
    async fn sync(&mut self) -> io::Result<()> {
        self.index.sync_all().await?;
        self.data.sync_all().await?;
        self.unsynced.clear();
        Ok(())
    }
}

/// Open the files of a member; `None` when the disk does not hold them. The
/// last boot may have ended after a failed sync, with the page cache kept: a
/// read would then show bytes that the disk does not hold, so the cache goes
/// first.
async fn open<P: StorageProvider>(provider: &P) -> io::Result<Option<Store<P::File>>> {
    if !(provider.exists(INDEX).await? && provider.exists(DATA).await?) {
        return Ok(None);
    }
    let store = Store {
        index: provider.open(INDEX, OpenOptions::read_write()).await?,
        data: provider.open(DATA, OpenOptions::read_write()).await?,
        unsynced: BTreeSet::new(),
    };
    store.index.drop_cache().await?;
    store.data.drop_cache().await?;
    Ok(Some(store))
}

/// Write a whole copy from the truth, durable when this returns. The node is
/// not a member meanwhile, so nothing counts on the copy.
async fn build<P: StorageProvider>(provider: &P, cluster: &Cluster) -> io::Result<Store<P::File>> {
    provider.create_dir_all(DIR).await?;
    for path in [INDEX, DATA] {
        if provider.exists(path).await? {
            provider.delete(path).await?;
        }
    }
    let new = || OpenOptions::create_write().read(true);
    let mut store = Store {
        index: provider.open(INDEX, new()).await?,
        data: provider.open(DATA, new()).await?,
        unsynced: BTreeSet::new(),
    };
    let truth = cluster.with(|state| state.truth.clone());
    for id in 0..RECORDS {
        store
            .write(id, truth.get(&id).copied().unwrap_or(0))
            .await?;
    }
    store.sync().await?;
    provider.sync_dir(DIR).await?;
    provider.sync_dir(".").await?;
    Ok(store)
}

/// One turn of a node with a whole copy: read every record, then write again what does not
/// read, what is behind the truth, and what a failed sync may have lost.
async fn turn<F: StorageFile>(store: &mut Store<F>, cluster: &Cluster, me: &str) -> io::Result<()> {
    let mut held = BTreeMap::new();
    let mut bad = BTreeSet::new();
    for id in 0..RECORDS {
        if let Some(version) = store.read(id).await {
            held.insert(id, version);
        } else {
            assert_reachable!("shards: a node found a damaged record");
            bad.insert(id);
        }
    }
    let truth = cluster.with(|state| {
        state.found(me, bad);
        state.truth.clone()
    });
    for id in 0..RECORDS {
        let want = truth.get(&id).copied().unwrap_or(0);
        assert_always!(
            held.get(&id).is_none_or(|version| *version <= want),
            "shards: a record reads a version that was written",
            { "record" => id }
        );
        if held.get(&id) != Some(&want) || store.unsynced.contains(&id) {
            cluster.with(|state| state.rewrites(me, id));
            store.write(id, want).await?;
        }
    }
    if !store.unsynced.is_empty() {
        store.sync().await?;
    }
    cluster.with(|state| state.read.insert(me.to_string(), held));
    Ok(())
}

/// A node of the shard.
pub struct ShardNode;

/// The life of one boot. It ends only on an error before the copy is open.
async fn live(ctx: &SimContext, cluster: &Cluster, me: &str) -> io::Result<()> {
    let provider = ctx.storage();
    let member = cluster.with(|state| state.members.contains(me));
    let opened = if member { open(provider).await? } else { None };
    let mut store = if let Some(store) = opened {
        store
    } else {
        // The first boot, a build that a crash cut short, or a wipe.
        if member {
            assert_reachable!("shards: a member lost its copy and writes it again");
            cluster.declare(me, false);
        }
        let mut store = build(provider, cluster).await?;
        // A fault on a node that is not a member costs the shard nothing, so
        // the engine admits any. The copy joins only once it is whole: the
        // same instant shows no damage on its disk and lists it.
        while provider
            .record_damage()
            .is_ok_and(|damage| damage.costs_copy_of(SHARD) || !damage.damaged.is_empty())
        {
            assert_reachable!("shards: a new copy is damaged before it joins");
            turn(&mut store, cluster, me).await?;
            store.sync().await?;
        }
        cluster.declare(me, true);
        store
    };
    loop {
        if turn(&mut store, cluster, me).await.is_err() {
            assert_reachable!("shards: a node lives on after a disk error");
        }
        let pause = Duration::from_millis(ctx.random().random_range(20..120));
        let _ = ctx.time().sleep(pause).await;
    }
}

#[async_trait]
impl Process for ShardNode {
    fn name(&self) -> &'static str {
        "shard_node"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let cluster = Cluster::shared(ctx.state());
        let me = ctx.my_ip().to_string();
        let _forget = Forget {
            cluster: cluster.clone(),
            me: me.clone(),
        };
        while unless_shutdown(ctx, live(ctx, &cluster, &me))
            .await
            .is_some()
        {
            let _ = ctx.time().sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }
}

/// Writes new versions of the records while the faults run, waits for the
/// nodes to heal, and checks that they did.
pub struct ShardWorkload;

#[async_trait]
impl Workload for ShardWorkload {
    fn name(&self) -> &'static str {
        "shard_client"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let cluster = Cluster::shared(ctx.state());
        let mut elapsed = Duration::ZERO;
        while elapsed < CHAOS {
            let pause = Duration::from_millis(ctx.random().random_range(20..300));
            let _ = ctx.time().sleep(pause).await;
            elapsed += pause;
            let id = ctx.random().random_range(0..RECORDS);
            cluster.with(|state| *state.truth.entry(id).or_insert(0) += 1);
        }
        let _ = ctx.time().sleep(TAIL.saturating_sub(LAST_LOOK)).await;
        cluster.with(|state| state.read.clear());
        let _ = ctx.time().sleep(LAST_LOOK).await;
        Ok(())
    }

    async fn check(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let cluster = Cluster::shared(ctx.state());
        let nodes: BTreeSet<String> = ctx
            .topology()
            .ips_in_group("shard_node")
            .into_iter()
            .collect();
        let (members, behind, at_limit) = cluster.with(|state| {
            let mut behind = Vec::new();
            for node in &nodes {
                for id in 0..RECORDS {
                    let want = state.truth.get(&id).copied().unwrap_or(0);
                    let read = state.read.get(node).and_then(|read| read.get(&id));
                    if read != Some(&want) {
                        behind.push(format!("{node} {id}: want {want}, read {read:?}"));
                    }
                }
            }
            (state.members.clone(), behind, state.at_limit)
        });
        assert_always!(
            members == nodes,
            "shards: after the faults, every node is a member",
            { "members" => format!("{members:?}") }
        );
        assert_always!(
            behind.is_empty(),
            "shards: after the faults, every node reads the last versions",
            { "behind" => format!("{behind:?}") }
        );
        let lost = ctx.shards().lost(SHARD);
        assert_always!(
            lost.is_empty(),
            "shards: after the faults, the engine counts no copy lost",
            { "lost" => format!("{lost:?}") }
        );
        assert_sometimes!(at_limit, "shards: a record at the limit of its rule");
        Ok(())
    }
}

/// Rots bytes of the records that the nodes declared.
pub struct ShardStrike;

#[async_trait]
impl FaultInjector for ShardStrike {
    fn name(&self) -> &'static str {
        "shard_strike"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        let nodes = ctx.process_ips();
        while !ctx.chaos_shutdown().is_cancelled() {
            let wait = Duration::from_millis(ctx.random().random_range(5..100));
            let _ = ctx.time().sleep(wait).await;
            let node = &nodes[ctx.random().random_range(0..nodes.len())];
            if ctx.is_dead(node) {
                continue;
            }
            let held = ctx.record_copies(node)?;
            if held.is_empty() {
                continue;
            }
            let copy = &held[ctx.random().random_range(0..held.len())];
            let (path, bytes) = &copy.locations[ctx.random().random_range(0..copy.locations.len())];
            let at = ctx.random().random_range(bytes.clone());
            // The engine refuses the rot when the record may not be lost
            // now; bytes past the durable end are not there.
            let _ = ctx.corrupt_bytes(node, path, at..at + 1);
        }
        Ok(())
    }
}

//! Helical damage: every record of a shard damaged, each on a different
//! machine, and the shard still whole.
//!
//! Three [`HelixNode`]s each hold a copy of the shard [`SHARD`] in a
//! `moonpool-journal` on their own disk: the same [`POSITIONS`] positions,
//! each a record of the shard (`JournalConfig::shard`). The workload writes
//! new versions of the positions into a shared truth, as a client would;
//! each node brings its journal up to it. A node reads every position on
//! each turn of its loop, and puts again each one its journal reports
//! damaged, as a replica that reads a damaged slot from its peers and
//! writes it back.
//!
//! The shard keeps a majority (`Keep::Majority`, one copy of three may be
//! lost), declared with `shard!` by the nodes, so the fault engine judges
//! every fault against each record apart. A [`HelixStrike`] aims rot at the
//! records the nodes declared, never at the journal's format: it asks the
//! simulator for the copy of each record on a node's disk, rots one byte of
//! one, and lets the engine refuse it. Attrition crashes and wipes the
//! nodes, and the storage faults that change bytes for good (misdirected
//! and phantom writes, unreadable sectors) and the crash physics run too.
//!
//! What the run checks:
//!
//! - **The helix.** At one moment every node holds a damaged record and
//!   half of the records are damaged on some node, with no whole copy lost
//!   ("helical damage: ..."). A record damaged on one node, repaired, then
//!   damaged on another ("the helix turns").
//! - **Safe, by the journals alone.** No position is unreadable on two
//!   nodes at once. Each node reports the positions its journal finds
//!   damaged (or all of them while it rebuilds a refused or wiped copy) and
//!   the ones it writes again; the check counts the nodes that found a
//!   position bad and did not write it again yet. A report comes after the
//!   damage, and a node stops counting a position when it sends the put
//!   that repairs it: the put's bytes then hold the position, and if a
//!   fault takes them (a crash, a failed writeback) the node finds the
//!   position damaged again at its next read or open. So a count of two is
//!   two damaged copies at once. It shares no code with the fault engine.
//! - **A lost copy costs no record.** When a node loses its whole copy (a
//!   wipe, an open that refuses, a record that lost both its copies), its
//!   disk shows that loss, and the disks of the two others hold every record.
//! - **Nothing is forgotten.** What a commit acknowledged, or a read
//!   returned, is read again or reported damaged on that node.
//! - **It heals.** After the faults stop, every node reads every position
//!   at the truth's version, with its exact payload, in one turn.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_journal::{
    Batch, CommitError, ID_SIZE, Id, Journal, JournalConfig, JournalId, OpenError, ReadError,
};
use moonpool_sim::shard::Keep;
use moonpool_sim::{
    FaultContext, FaultInjector, Process, RandomProvider, RecordCopy, SimContext,
    SimStorageProvider, SimulationResult, TimeProvider, Workload, assert_always, assert_reachable,
    assert_sometimes, shard,
};

use crate::journal::{identity_lost, newest_copies};
use crate::support::unless_shutdown;

/// The shard the nodes hold.
pub const SHARD: &str = "helix";

/// The positions of the shard: each one a record.
pub const POSITIONS: u64 = 24;

/// The journal's directory on each node's disk.
const DIR: &str = "helix";

/// The journal's identity.
const ID: JournalId = JournalId(0x0068_656C_6978);

/// The state key of the cluster.
const CLUSTER: &str = "helix_cluster";

/// How long the faults run: the builder's `chaos_duration`.
pub const CHAOS: Duration = Duration::from_secs(30);

/// How long the workload runs: the faults, then a quiet tail to heal in.
/// The tail outlasts the longest recovery delay of a reboot (10 s) with
/// room for the open: a node killed as the faults stop is back and healed
/// before the check.
pub const RUN_FOR: Duration = Duration::from_secs(45);

/// The id of version `version` of `position`.
fn id_of(position: u64, version: u64) -> Id {
    let mut id = [0; ID_SIZE];
    id[..8].copy_from_slice(&position.to_le_bytes());
    id[8..16].copy_from_slice(&version.to_le_bytes());
    id[16..].copy_from_slice(&(position ^ version.rotate_left(29)).to_le_bytes());
    id
}

/// The payload of version `version` of `position`: 50 to 3000 bytes, each
/// a function of both.
fn payload_of(position: u64, version: u64) -> Vec<u8> {
    let seed = position.wrapping_mul(0x9E37_79B9) ^ version.wrapping_mul(0x85EB_CA6B);
    let len = 50 + usize::try_from(seed % 2950).expect("small");
    (0..len)
        .map(|at| u8::try_from((seed.wrapping_add(at as u64 * 7)) % 251).expect("below 251"))
        .collect()
}

/// The journal of a node: one copy of the shard.
fn config() -> JournalConfig {
    JournalConfig {
        shard: Some(SHARD.to_string()),
        ..JournalConfig::small()
    }
}

/// What the nodes and the workload share across reboots.
#[derive(Clone, Default)]
pub struct Cluster(Arc<Mutex<ClusterState>>);

#[derive(Default)]
struct ClusterState {
    /// The version of each position the workload wrote last.
    truth: BTreeMap<u64, u64>,
    /// The nodes that hold a whole copy: the members `shard!` lists.
    whole: BTreeSet<String>,
    /// The nodes that held a copy once: one that finds no journal lost it.
    held: BTreeSet<String>,
    /// For each node, the positions its journal found damaged and that it
    /// did not write again yet.
    bad: BTreeMap<String, BTreeSet<u64>>,
    /// For each node, what it read last of each position: its version,
    /// and the payload was exact.
    read: BTreeMap<String, BTreeMap<u64, u64>>,
    /// Records damaged on one node, by the node, as the simulator counts
    /// them, for the turn of the helix.
    damaged_on: BTreeMap<u64, String>,
    /// Records repaired since they were damaged on the node in
    /// `damaged_on`.
    cleared: BTreeSet<u64>,
    /// The disk of each node that opened a journal.
    disks: BTreeMap<String, SimStorageProvider>,
    /// The truth is at its last version, and the faults stopped.
    settled: bool,
    /// The nodes that read every position whole at its last version, in one
    /// turn that began after the truth settled.
    healed: BTreeSet<String>,
    /// The helix was reached in this run.
    reached: bool,
    /// For each node, what its copy showed lost when it listed itself
    /// whole, until the next watch reads it: the code listed that damage,
    /// and no fault the engine judged put it on a member.
    listed: BTreeMap<String, Lost>,
    /// For each member, what its copy showed lost at the last watch.
    seen: BTreeMap<String, Lost>,
}

/// What one copy shows lost, as the simulator counts it.
#[derive(Clone, Default)]
struct Lost {
    /// The records damaged on their own.
    ids: BTreeSet<u64>,
    /// The whole copy: every record.
    whole: bool,
}

impl Lost {
    fn of(damage: &moonpool_sim::RecordDamage) -> Self {
        Self {
            ids: damage
                .damaged
                .iter()
                .filter(|(shard, _)| shard == SHARD)
                .map(|(_, id)| *id)
                .collect(),
            whole: damage.costs_copy_of(SHARD),
        }
    }

    fn holds(&self, id: u64) -> bool {
        self.whole || self.ids.contains(&id)
    }

    fn is_empty(&self) -> bool {
        !self.whole && self.ids.is_empty()
    }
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
}

impl ClusterState {
    /// Node `me` found `positions` damaged: no other node may hold one of
    /// them damaged too.
    fn found_bad(&mut self, me: &str, positions: impl IntoIterator<Item = u64>) {
        for position in positions {
            self.bad.entry(me.to_string()).or_default().insert(position);
            let holders: Vec<&String> = self
                .bad
                .iter()
                .filter(|(_, bad)| bad.contains(&position))
                .map(|(node, _)| node)
                .collect();
            assert_always!(
                holders.len() <= 1,
                "helix: no position is damaged on two nodes at once",
                { "position" => position, "nodes" => format!("{holders:?}") }
            );
        }
    }

    /// Node `me` sends the put that writes `positions` again: it no longer
    /// knows them damaged. Whether the put lands, the disk shows, and the
    /// node's next read or open reports it.
    fn rewriting(&mut self, me: &str, positions: impl IntoIterator<Item = u64>) {
        if let Some(bad) = self.bad.get_mut(me) {
            for position in positions {
                bad.remove(&position);
            }
        }
    }

    /// Node `me` holds `position` intact again: durable at `version`.
    fn repaired(&mut self, me: &str, position: u64, version: u64) {
        self.rewriting(me, [position]);
        self.read
            .entry(me.to_string())
            .or_default()
            .insert(position, version);
    }
}

/// A node of the shard.
pub struct HelixNode;

/// What a node knows of its damage dies with its boot: a put the kill cut
/// short may have landed whole, so a node that is down claims nothing. It
/// stays a member: a crash keeps the copy on its disk, and the engine judges
/// every fault on it (a wipe of a down member too) against the rule. Only a
/// node that rebuilds its copy takes itself out of the members.
struct Forget {
    cluster: Cluster,
    me: String,
}

impl Drop for Forget {
    fn drop(&mut self) {
        self.cluster.with(|state| {
            state.bad.remove(&self.me);
        });
    }
}

/// Why one opening of the journal ended.
enum Ended {
    /// An I/O error: open the journal again.
    Io,
    /// The journal answered `DoubleFault` for this position: the copy is lost,
    /// as after an open that refuses.
    Lost(u64),
}

impl From<std::io::Error> for Ended {
    fn from(_: std::io::Error) -> Self {
        Self::Io
    }
}

impl From<OpenError> for Ended {
    fn from(_: OpenError) -> Self {
        Self::Io
    }
}

impl From<CommitError> for Ended {
    fn from(error: CommitError) -> Self {
        match error {
            CommitError::DoubleFault { key } => Self::Lost(key),
            _ => Self::Io,
        }
    }
}

/// Declare the shard with the nodes whole now: `me` added or taken out.
/// A node that adds itself notes what its copy shows lost at that moment:
/// the damage the code lists, which the engine never judged.
fn declare(provider: &SimStorageProvider, cluster: &Cluster, me: &str, whole: bool) {
    let listed = whole.then(|| {
        provider
            .record_damage()
            .map_or_else(|_| Lost::default(), |damage| Lost::of(&damage))
    });
    let members = cluster.with(|state| {
        if let Some(lost) = listed {
            state.whole.insert(me.to_string());
            state.listed.insert(me.to_string(), lost);
        } else {
            state.whole.remove(me);
            state.listed.remove(me);
        }
        state.whole.clone()
    });
    shard!(SHARD, keep = Keep::Majority, members = members);
}

/// The records of the shard that `disk` holds.
fn records_on(disk: &SimStorageProvider) -> BTreeSet<u64> {
    disk.record_copies()
        .expect("a node reads its own disk's records")
        .into_iter()
        .filter(|copy| copy.shard == SHARD)
        .map(|copy| copy.id)
        .collect()
}

/// An open gives the copy up. A node that acknowledged records may do so only
/// when its disk shows the copy lost.
fn gives_up(cluster: &Cluster, me: &str, lost: bool) {
    let held = cluster.with(|state| state.read.contains_key(me));
    assert_always!(
        lost || !held,
        "helix: an open gives up only a copy that the disk shows lost",
        { "node" => me }
    );
}

/// A running journal says that `position` lost both copies of its identity.
/// The key of a position is 8 bytes.
fn judge_lost(ctx: &SimContext, position: u64) {
    assert_always!(
        identity_lost(ctx, (SHARD, position), 8),
        "helix: a running journal loses the identity of a record only when both copies are damaged",
        { "position" => position }
    );
}

/// This node lost its whole copy: the disk of each other node still holds
/// every record.
fn others_hold_all(ctx: &SimContext, cluster: &Cluster) {
    let me = ctx.my_ip().to_string();
    let holds_all = |disk: &SimStorageProvider| {
        let whole = disk
            .record_damage()
            .is_ok_and(|damage| Lost::of(&damage).is_empty());
        // A disk that a wipe emptied shows no damage, and no record.
        whole && records_on(disk) == (0..POSITIONS).collect()
    };
    let others: Vec<(String, SimStorageProvider)> = cluster.with(|state| {
        let members = state.whole.iter().filter(|node| **node != me);
        members
            .filter_map(|node| Some((node.clone(), state.disks.get(node)?.clone())))
            .collect()
    });
    assert_always!(
        others.len() == 2 && others.iter().all(|(_, disk)| holds_all(disk)),
        "helix: when a node loses its copy, the two others hold every record",
        { "others" => format!("{:?}", others.iter().map(|(node, _)| node).collect::<Vec<_>>()) }
    );
}

/// Open the journal, or rebuild it from the truth when there is none or
/// the open refuses it: a node that lost its copy fetches it again.
async fn open(ctx: &SimContext, cluster: &Cluster) -> Result<Journal<SimStorageProvider>, Ended> {
    let me = ctx.my_ip().to_string();
    let provider = ctx.storage().clone();
    cluster.with(|state| state.disks.insert(me.clone(), provider.clone()));
    match Journal::<_>::open(provider.clone(), DIR, ID, config()).await {
        Ok(Some((journal, recovery))) => {
            // A crash cut a rebuild between the new journal and its one
            // commit: this copy holds nothing yet.
            if !cluster.with(|state| state.read.contains_key(&me)) {
                assert_reachable!("helix: a node found a rebuild that a crash cut short");
                drop(journal);
                return rebuild(ctx, cluster).await;
            }
            let corrupt: Vec<u64> = recovery.corrupt.iter().map(|(p, _)| *p).collect();
            cluster.with(|state| {
                // What the node knew died with its boot: a put the crash
                // cut short may have landed whole. It knows again what
                // this open finds, and what its next reads find.
                state.bad.remove(&me);
                state.found_bad(&me, corrupt);
            });
            declare(&provider, cluster, &me, true);
            Ok(journal)
        }
        Ok(None) => {
            // No journal: the first boot, or a wipe took the copy.
            gives_up(cluster, &me, records_on(&provider).is_empty());
            rebuild(ctx, cluster).await
        }
        Err(OpenError::Io(error)) => Err(error.into()),
        Err(error) if error.is_evidence() => {
            let damage = provider.record_damage();
            let lost = damage.is_ok_and(|damage| damage.costs_copy_of(SHARD));
            gives_up(cluster, &me, lost);
            assert_reachable!("helix: a node refused its copy and rebuilt it");
            rebuild(ctx, cluster).await
        }
        Err(error) => {
            assert_always!(false, "helix: an open recovers or refuses on evidence", {
                "error" => error
            });
            Err(Ended::Io)
        }
    }
}

/// Write the whole copy again from the truth. While it does, the node is
/// out of the members and every position counts as damaged on it.
async fn rebuild(
    ctx: &SimContext,
    cluster: &Cluster,
) -> Result<Journal<SimStorageProvider>, Ended> {
    let me = ctx.my_ip().to_string();
    let provider = ctx.storage().clone();
    // A crash can cut the first build of a node: it held nothing before.
    let lost = cluster.with(|state| state.held.contains(&me));
    if lost {
        others_hold_all(ctx, cluster);
    }
    declare(&provider, cluster, &me, false);
    cluster.with(|state| {
        // Nothing that this copy acknowledged counts for the next one.
        state.read.remove(&me);
        if lost {
            state.found_bad(&me, 0..POSITIONS);
        }
    });
    moonpool_journal::destroy(&provider, DIR).await?;
    let mut journal = Journal::<_>::create(provider.clone(), DIR, ID, config(), b"").await?;
    // The node holds nothing until the commit lands: every position stays
    // counted damaged on it until the commit returns. It is out of the
    // members meanwhile, so the engine keeps the other copies whole.
    let truth = cluster.with(|state| state.truth.clone());
    let mut batch = Batch::new();
    for position in 0..POSITIONS {
        let version = truth.get(&position).copied().unwrap_or(0);
        batch.put(
            position,
            version,
            id_of(position, version),
            payload_of(position, version),
        );
    }
    journal.commit(batch).await?;
    cluster.with(|state| {
        for position in 0..POSITIONS {
            let version = truth.get(&position).copied().unwrap_or(0);
            state.repaired(&me, position, version);
        }
        state.held.insert(me.clone());
    });
    declare(&provider, cluster, &me, true);
    Ok(journal)
}

/// Read every position and judge what the journal answers. Gives the version
/// of each one that reads whole, and the damaged ones.
async fn look(
    ctx: &SimContext,
    journal: &mut Journal<SimStorageProvider>,
    cluster: &Cluster,
) -> Result<(BTreeMap<u64, u64>, BTreeSet<u64>), Ended> {
    let me = ctx.my_ip().to_string();
    let replay = journal.replay(.., u64::MAX).await?.entries;
    let mut held: BTreeMap<u64, u64> = BTreeMap::new();
    let (mut damaged, mut lost) = (BTreeMap::new(), BTreeSet::new());
    let mut unread = BTreeSet::new();
    for (position, read) in replay {
        match read {
            Ok(entry) => {
                let version = u64::from_le_bytes(entry.id[8..16].try_into().expect("8 bytes"));
                assert_always!(
                    entry.id == id_of(position, version)
                        && entry.payload == payload_of(position, version),
                    "helix: a position reads a version written there, whole",
                    { "position" => position }
                );
                held.insert(position, version);
            }
            Err(ReadError::Damaged { id, .. }) => {
                let version = u64::from_le_bytes(id[8..16].try_into().expect("8 bytes"));
                damaged.insert(position, version);
            }
            Err(ReadError::Io { .. }) => {
                unread.insert(position);
            }
            Err(ReadError::Empty { .. }) => {}
            Err(ReadError::DoubleFault { key }) => {
                judge_lost(ctx, key);
                lost.insert(key);
            }
        }
    }
    // What a commit acknowledged, or a read returned, is there: whole or
    // reported damaged, never gone and never older.
    let known = cluster.with(|state| state.read.get(&me).cloned().unwrap_or_default());
    for (position, version) in known {
        let shown = held.get(&position).or_else(|| damaged.get(&position));
        assert_always!(
            shown.is_some_and(|shown| *shown >= version)
                || lost.contains(&position)
                || unread.contains(&position),
            "helix: an acknowledged version is read or reported damaged, never forgotten",
            { "position" => position, "acknowledged" => version, "read" => format!("{shown:?}") }
        );
    }
    if let Some(position) = lost.first() {
        return Err(Ended::Lost(*position));
    }
    Ok((held, damaged.into_keys().collect()))
}

/// One turn: read every position, then put again what is damaged,
/// missing or behind the truth.
async fn turn(
    ctx: &SimContext,
    journal: &mut Journal<SimStorageProvider>,
    cluster: &Cluster,
) -> Result<(), Ended> {
    let me = ctx.my_ip().to_string();
    let (truth, settled) = cluster.with(|state| (state.truth.clone(), state.settled));
    let (held, damaged) = look(ctx, journal, cluster).await?;
    if !damaged.is_empty() {
        assert_reachable!("helix: a node found a damaged position");
    }
    cluster.with(|state| state.found_bad(&me, damaged.iter().copied()));
    let mut batch = Batch::new();
    let mut puts = Vec::new();
    for position in 0..POSITIONS {
        let want = truth.get(&position).copied().unwrap_or(0);
        if held.get(&position) != Some(&want) {
            batch.put(
                position,
                want,
                id_of(position, want),
                payload_of(position, want),
            );
            puts.push((position, want));
        }
    }
    if puts.is_empty() && settled {
        cluster.with(|state| state.healed.insert(me.clone()));
    }
    if !puts.is_empty() {
        cluster.with(|state| state.rewriting(&me, puts.iter().map(|(position, _)| *position)));
        journal.commit(batch).await?;
    }
    cluster.with(|state| {
        // A position that reads whole is not damaged any more, whatever
        // healed it: a put, an open that wrote its hint back, a scrub.
        for (position, version) in held {
            if let Some(bad) = state.bad.get_mut(&me) {
                bad.remove(&position);
            }
            state
                .read
                .entry(me.clone())
                .or_default()
                .insert(position, version);
        }
        for (position, version) in puts {
            state.repaired(&me, position, version);
        }
    });
    // Now and then: find damage before a read does, and drop dead records.
    match ctx.random().random_range(0..8) {
        0 => {
            let scrub = journal
                .scrub(ctx.random().random_range(4096..262_144))
                .await
                .map_err(|_| Ended::Io)?;
            let found: Vec<u64> = scrub.damaged.iter().map(|(p, _)| *p).collect();
            cluster.with(|state| state.found_bad(&me, found));
        }
        // Damage on a dead record goes only with its pair.
        1 if journal.needs_merge() => {
            journal
                .merge(ctx.random().random_range(4096..262_144))
                .await?;
        }
        _ => {}
    }
    Ok(())
}

#[async_trait]
impl Process for HelixNode {
    fn name(&self) -> &'static str {
        "helix_node"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let cluster = Cluster::shared(ctx.state());
        let _forget = Forget {
            cluster: cluster.clone(),
            me: ctx.my_ip().to_string(),
        };
        loop {
            let life = async {
                let mut journal = open(ctx, &cluster).await?;
                loop {
                    newest_copies(ctx, SHARD);
                    match turn(ctx, &mut journal, &cluster).await {
                        Ok(()) => {}
                        Err(Ended::Lost(position)) => {
                            judge_lost(ctx, position);
                            let damage = ctx.storage().record_damage();
                            assert_always!(
                                damage.is_ok_and(|damage| damage.costs_copy_of(SHARD)),
                                "helix: the engine counts the whole copy of a node that lost a record"
                            );
                            drop(journal);
                            journal = rebuild(ctx, &cluster).await?;
                            assert_reachable!(
                                "helix: a running node lost a record and rebuilt its copy"
                            );
                        }
                        Err(ended @ Ended::Io) => return Err(ended),
                    }
                    let pause = Duration::from_millis(ctx.random().random_range(20..120));
                    let _ = ctx.time().sleep(pause).await;
                }
            };
            let ended: Option<Result<(), Ended>> = unless_shutdown(ctx, life).await;
            match ended {
                None => return Ok(()),
                // An I/O error poisons the journal: open it again.
                Some(Err(Ended::Io | Ended::Lost(_)) | Ok(())) => {
                    let _ = ctx.time().sleep(Duration::from_millis(10)).await;
                }
            }
        }
    }
}

/// Writes new versions of the positions while the faults run, then waits
/// for the nodes to heal, and checks that they did.
pub struct HelixWorkload;

#[async_trait]
impl Workload for HelixWorkload {
    fn name(&self) -> &'static str {
        "helix_client"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let cluster = Cluster::shared(ctx.state());
        let mut elapsed = Duration::ZERO;
        while elapsed < CHAOS {
            let pause = Duration::from_millis(ctx.random().random_range(50..400));
            let _ = ctx.time().sleep(pause).await;
            elapsed += pause;
            let position = ctx.random().random_range(0..POSITIONS);
            cluster.with(|state| *state.truth.entry(position).or_insert(0) += 1);
        }
        cluster.with(|state| state.settled = true);
        let _ = ctx.time().sleep(RUN_FOR.saturating_sub(CHAOS)).await;
        Ok(())
    }

    async fn check(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let cluster = Cluster::shared(ctx.state());
        let nodes = ctx.topology().ips_in_group("helix_node");
        // Every node reads every position at the truth's version, with
        // nothing left damaged: the faults stopped fifteen seconds ago.
        let (behind, reached) = cluster.with(|state| {
            let mut behind = Vec::new();
            for node in &nodes {
                if !state.healed.contains(node) {
                    behind.push(format!("{node}: no whole read since the faults"));
                }
                let bad = state.bad.get(node).cloned().unwrap_or_default();
                for position in 0..POSITIONS {
                    let want = state.truth.get(&position).copied().unwrap_or(0);
                    let read = state.read.get(node).and_then(|read| read.get(&position));
                    if bad.contains(&position) || read != Some(&want) {
                        behind.push(format!("{node} {position}: want {want}, read {read:?}"));
                    }
                }
            }
            (behind, state.reached)
        });
        assert_always!(
            behind.is_empty(),
            "helix: after the faults, every node reads each last version",
            { "behind" => format!("{behind:?}") }
        );
        assert_sometimes!(reached, "helix: a seed reached the helical damage");
        Ok(())
    }
}

/// Rot aimed by the records the nodes declared, and a watch on what the
/// simulator counts, for the helix and its turn.
pub struct HelixStrike;

impl HelixStrike {
    /// Look at what the disks show now, in records.
    fn watch(ctx: &FaultContext, nodes: &[String]) -> SimulationResult<()> {
        let cluster = Cluster::shared(ctx.state());
        let mut damaged: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        let mut every_node = true;
        let mut whole_lost = false;
        // The rule holds over the members: a node out of them (it rebuilds
        // its copy) may show any damage. A node that is down stays a
        // member.
        let members = cluster.with(|state| state.whole.clone());
        let mut now: BTreeMap<&String, Lost> = BTreeMap::new();
        for node in nodes {
            let damage = ctx.record_damage(node)?;
            whole_lost |= damage.costs_copy_of(SHARD);
            let lost = Lost::of(&damage);
            every_node &= !lost.ids.is_empty();
            for id in &lost.ids {
                damaged.entry(*id).or_default().push(node.clone());
            }
            if members.contains(node) {
                now.insert(node, lost);
            }
        }
        // A member's loss that is new since the last watch, and that it did
        // not hold when it listed itself, is a fault the engine admitted on
        // a member: no other member may hold that record lost. A node that
        // lists itself with damage brings it in by the code's own act (the
        // engine counts it so, and judges every later fault with it).
        let before: BTreeMap<String, Lost> = cluster.with(|state| {
            state.seen.retain(|node, _| members.contains(node));
            members
                .iter()
                .map(|node| {
                    let before = state
                        .listed
                        .remove(node)
                        .or_else(|| state.seen.get(node).cloned())
                        .unwrap_or_default();
                    (node.clone(), before)
                })
                .collect()
        });
        for (node, lost) in &now {
            let before = before.get(*node).cloned().unwrap_or_default();
            let fresh: Vec<u64> = lost
                .ids
                .iter()
                .copied()
                .filter(|id| !before.holds(*id))
                .collect();
            let clash = |holds: &dyn Fn(&Lost) -> bool| -> Vec<&String> {
                now.iter()
                    .filter(|(other, lost)| *other != node && holds(lost))
                    .map(|(other, _)| *other)
                    .collect()
            };
            for id in fresh {
                let others = clash(&|other| other.holds(id));
                assert_always!(
                    others.is_empty(),
                    "helix: the engine never damages a record on two nodes",
                    { "id" => id, "nodes" => format!("{node} new, {others:?}") }
                );
            }
            if lost.whole && !before.whole {
                let others = clash(&|other| !other.is_empty());
                assert_always!(
                    others.is_empty(),
                    "helix: the engine never damages a record on two nodes",
                    { "whole" => (*node).clone(), "nodes" => format!("{others:?}") }
                );
            }
        }
        cluster.with(|state| {
            for (node, lost) in now {
                state.seen.insert(node.clone(), lost);
            }
        });
        cluster.with(|state| {
            for (id, on) in &damaged {
                let Some(node) = on.first() else { continue };
                match state.damaged_on.get(id) {
                    Some(before) if before != node && state.cleared.contains(id) => {
                        assert_reachable!(
                            "helix turns: a repaired record is damaged on another node"
                        );
                        state.cleared.remove(id);
                    }
                    _ => {}
                }
                state.damaged_on.insert(*id, node.clone());
            }
            for id in state.damaged_on.keys().copied().collect::<Vec<_>>() {
                if !damaged.contains_key(&id) {
                    state.cleared.insert(id);
                }
            }
            let share = damaged.len() * 2 >= usize::try_from(POSITIONS).expect("small");
            if every_node && share && !whole_lost && !nodes.is_empty() {
                if !state.reached {
                    assert_reachable!(
                        "helical damage: a damaged record on every node, half damaged"
                    );
                }
                state.reached = true;
            }
        });
        Ok(())
    }
}

#[async_trait]
impl FaultInjector for HelixStrike {
    fn name(&self) -> &'static str {
        "helix_strike"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        let nodes = ctx.process_ips();
        while !ctx.chaos_shutdown().is_cancelled() {
            // The nodes heal what they find (a put, a scrub that rewrites
            // a hint or padding, a merge): strikes come often enough that
            // damage on every node at once still happens.
            let wait = Duration::from_millis(ctx.random().random_range(5..50));
            let _ = ctx.time().sleep(wait).await;
            Self::watch(ctx, &nodes)?;
            let Some(node) = nodes.get(ctx.random().random_range(0..nodes.len().max(1))) else {
                continue;
            };
            if ctx.is_dead(node) {
                continue;
            }
            let held: Vec<RecordCopy> = ctx
                .record_copies(node)?
                .into_iter()
                .filter(|copy| copy.shard == SHARD)
                .collect();
            if held.is_empty() {
                continue;
            }
            let copy = &held[ctx.random().random_range(0..held.len())];
            let (path, bytes) = &copy.locations[ctx.random().random_range(0..copy.locations.len())];
            let at = ctx.random().random_range(bytes.clone());
            // The engine refuses the rot when the record, or the copy, may
            // not be lost now; bytes past the durable end are not there.
            let _ = ctx.corrupt_bytes(node, path, at..at + 1);
        }
        // The last look, as the faults stop.
        Self::watch(ctx, &nodes)
    }
}

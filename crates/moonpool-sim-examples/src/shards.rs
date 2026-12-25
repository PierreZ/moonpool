//! A program that is right by construction, on the surface of `shard!` and
//! `record!`: a self-test of the fault engine.
//!
//! Six [`ShardNode`]s hold the copies of a few shards. A node keeps the
//! records of its copy in two files of a directory: `RECORDS` records, each at
//! two locations (a slot of the index and a slot of the data), declared with
//! `record!` before the writes. The workload writes new versions of the
//! records into a shared truth in memory, and each node brings its files up
//! to it. In most shards, a node reads every record on each turn of its loop
//! and writes again each one that does not read. There is no network and no
//! storage library, so the program stays small enough to be sure that it is right: a
//! run where the fault engine says that a shard went below its rule shows a
//! fault of the engine, or of the simulated disk.
//!
//! A node lists itself in a shard once its whole copy is durable and
//! undamaged, and takes itself out when it finds that a wipe took its files.
//! A [`ShardStrike`] rots bytes of the records that the nodes declared, and
//! of the labels, or makes them read wrong for a boot or two, and lets the
//! engine refuse it.
//!
//! Each seed draws a subset of this (`Plan`):
//!
//! - **Several shards** on the same machines, each with its rule: a
//!   majority, every copy, or a number of copies.
//! - **Moves.** A spare writes a whole copy before any declaration names it.
//!   Then the shard moves (`sets = [old, new]`, with an `epoch`), and later
//!   the move ends. The node that left deletes its store, and may build it
//!   again for a later move. A move can also only add a node, or only take one
//!   out, or be called off while the spare writes. Then a crash cuts the
//!   copy, and the node deletes what is left.
//! - **A machine that no declaration named** joins on its own read alone. The
//!   engine holds the whole of such a machine, so what the node read is there.
//! - **A rule that changes** to fewer copies or to more.
//! - **Odd writes.** Records that share a sector, so a write is shorter than
//!   one, and a tail past the last record that is cut off with no sync.
//! - **A label.** Each copy has a third file, which holds no record and which
//!   the node claims for the shard (`record::claim`) before the first record.
//!   Damage there costs the whole copy.
//! - **A store that repairs nothing** (`repairs = false`). The node reads the
//!   records of such a shard only when it opens the copy, and one sound slot
//!   of the two is enough for a record: that is what `repairs = false` tells
//!   the engine. It refuses a copy with a record that has no sound slot, or
//!   with a sector that does not read where no record is, because nobody
//!   knows what that sector held. It then deletes the copy and writes a new
//!   one. While the copy is open, it only writes new versions. It opens each
//!   copy again from time to time, as a program that restarts its store. It
//!   reads around a label with wrong bytes. In half of the seeds it also stops
//!   to use a slot that did not read: it writes the record only in the other
//!   one, and declares it there alone. The slot that it left may read again at
//!   a later boot, with an old version (`FaultContext::corrupt_reads`), so the
//!   newer slot of the two is the record.
//! - **The answer to a disk error**: the node goes on, crashes itself at
//!   once, or goes on and maybe crashes itself later.
//!
//! Most faults land while nothing else happens. So the [`ShardStrike`] also
//! kills a node at the moment that the program acts, between the decision of
//! the kill and its landing: the operator asks for every copy, a move ends,
//! or a client writes. In that last case it kills a second node in the same
//! tick, so that the engine reads the disks before the first kill lands. And a
//! node that meets a disk error may ask for more copies, and writes without a
//! sync before it crashes itself.
//!
//! What the run checks:
//!
//! - **The engine's own checks**: no set of a shard goes below its rule, and
//!   every shard is back within it after the faults stop.
//! - **Safe, by the nodes alone.** Each node reports the records that it
//!   cannot read and the ones that it writes again. No record is unreadable
//!   on more members of a set at once than the rule lets the set lose. A
//!   report comes after the damage, and a node stops counting a record when
//!   it writes it again, so the count is never above the damage on the
//!   disks. It shares no code with the fault engine.
//!   One loss counts as the program's own: a node crashes itself after a disk
//!   error, and a set can lose fewer copies now than at some moment since the
//!   last clean turn of that node. The engine may have admitted the error at
//!   that moment. A turn is clean when no disk operation of the boot has
//!   failed yet, so after one error no later turn of the boot is clean, also
//!   when the disk only shows an old unreadable sector again. The room shrinks
//!   when a rule asks for more copies, when a member leaves, and when a node
//!   that no set named joins one. The check leaves such a node out until it
//!   reads every record of the shard, and until then only the engine's own
//!   check judges the engine there.
//! - **No record goes back.** When a store that repairs nothing opens a copy
//!   that the engine counts as good, each record there is at least as new as
//!   the last version that the node made durable in it. So damage that went
//!   away gives back only what the store still holds.
//! - **A wipe takes no copy that a new rule asks for**, when the rule comes
//!   before the wipe lands.
//! - **It heals.** The faults run in one window or in two, and after each one
//!   the engine checks that every shard is within its rule again. Once the
//!   last window has ended for a while, no move is open, every node that a
//!   shard names is a member and reads every record at the last version on a
//!   new turn, and the engine counts no copy lost.
//!
//! The engine admits a disk error at the price of a crash and keeps that
//! room until the machine restarts, so two nodes that live on after one hold
//! back the other faults until then.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::channel::oneshot;
use moonpool_sim::shard::Keep;
use moonpool_sim::{
    FaultContext, FaultInjector, OpenOptions, Process, RandomProvider, RebootKind, SimContext,
    SimStorageProvider, SimulationResult, StorageFile, StorageProvider, TimeProvider, Workload,
    assert_always, assert_reachable, assert_sometimes, chaos_ended_at, record, shard,
};

use crate::support::unless_shutdown;

/// The nodes of the group.
pub const NODES: usize = 6;

/// The records of a shard.
const RECORDS: u64 = 16;

/// The bytes of one record in the index, and in the data. Whole sectors in
/// half of the seeds. In the others, records share sectors, so a torn write
/// of one record can damage the durable bytes of its neighbours.
const SLOTS: [[usize; 2]; 4] = [[512, 1536], [512, 1536], [200, 1536], [200, 700]];

/// The bytes of a label.
const LABEL: usize = 512;

/// How long the faults run in one window: the builder's `chaos_duration`.
pub const CHAOS: Duration = Duration::from_secs(30);

/// How long before the end the nodes must have read every record again: a few
/// turns.
const LAST_LOOK: Duration = Duration::from_secs(3);

/// The quiet gap between two windows of faults. It outlasts the longest
/// recovery delay of a reboot (10 s), with room to write a copy again and to
/// end a move.
pub const GAP: Duration = Duration::from_secs(20);

/// The quiet tail after the last window. Without the [`LAST_LOOK`] it is still
/// longer than a [`GAP`]: a quiet time of that length says that no window
/// follows.
const TAIL: Duration = Duration::from_secs(24);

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

/// What a node does when the disk fails one of its writes or syncs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OnError {
    /// Goes on.
    LiveOn,
    /// Crashes itself at once.
    Crash,
    /// Goes on, and maybe crashes itself some turns later.
    CrashLater,
}

/// What this seed runs: every node and the workload read the same plan.
#[derive(Clone, Copy)]
struct Plan {
    moves: bool,
    rules: bool,
    on_error: OnError,
    files: Files,
}

/// What the files of a copy look like in this seed.
#[derive(Clone, Copy)]
struct Files {
    /// The bytes of a record in the index, and in the data.
    slots: [usize; 2],
    /// A node also writes past the last record, and cuts that tail off again
    /// with no sync.
    tails: bool,
    /// Each copy has a third file, the label, with no record in it: the node
    /// claims it for the shard.
    labels: bool,
    /// A store that repairs nothing goes on with one slot of a record when the
    /// other one does not read.
    leaves_slots: bool,
}

/// What the nodes and the workload share across reboots.
#[derive(Clone)]
pub struct Cluster {
    plan: Plan,
    shards: Arc<Mutex<Vec<ShardState>>>,
    /// The nodes that rest between two turns and wait for news.
    resting: Arc<Mutex<Vec<oneshot::Sender<()>>>>,
}

/// One shard: where it lives, its truth, and what the nodes say of it.
struct ShardState {
    /// Its name, and the directory of its copies.
    name: &'static str,
    keep: Keep,
    /// The nodes repair damage in an open copy. When they do not, a copy with
    /// one damaged record is a lost copy.
    repairs: bool,
    /// The epoch of its declarations: it grows with each change of the sets
    /// or of the rule.
    epoch: u64,
    /// The nodes that hold it.
    placed: BTreeSet<String>,
    /// The nodes that hold it once the open move ends.
    next: Option<BTreeSet<String>>,
    /// A move that waits for the copy of its spare: the spare, and the node
    /// that leaves, if one does.
    planned: Option<(String, Option<String>)>,
    /// The spare of the planned move made the files of its copy, and writes
    /// the records.
    building: bool,
    /// The nodes with a whole copy.
    whole: BTreeSet<String>,
    /// The last version of each record that the workload wrote.
    truth: BTreeMap<u64, u64>,
    /// For each node that runs, the records that it could not read and did
    /// not write again yet.
    bad: BTreeMap<String, BTreeSet<u64>>,
    /// The nodes that could not read the label of their copy and did not write
    /// it again yet. The file holds no record, so the damage costs the whole
    /// copy.
    no_label: BTreeSet<String>,
    /// For each node, the version that it read of each record on its last
    /// turn. The workload clears it before the last look, so that only a turn
    /// after the faults counts.
    read: BTreeMap<String, BTreeMap<u64, u64>>,
    /// A record was unreadable on as many members as the rule allows.
    at_limit: bool,
    /// The rules that damage which is still there may have landed under, and
    /// the most copies that a set could lose just before it shrank: a stricter
    /// rule or a smaller set cannot take back what was allowed before it. Both
    /// hold until each of the nodes in `unsure` read its whole copy sound.
    earlier: Vec<Keep>,
    before_shrink: usize,
    unsure: BTreeSet<String>,
    /// The nodes that crashed themselves after the program made their copy
    /// needed more, until they read their whole copy sound. A disk error is
    /// judged at the price of a crash at that moment, so what the crash
    /// tears later is the program's own loss.
    own: BTreeSet<String>,
    /// For each node, the most copies that a set with it could lose at any
    /// moment since its last clean turn, or since its boot: a disk error since
    /// then may have been judged at any of these moments. `usize::MAX` once no
    /// set held the node.
    room: BTreeMap<String, usize>,
    /// The nodes that some declaration of the shard named so far.
    named: BTreeSet<String>,
    /// For each node, the last version of each record that it synced in its
    /// copy.
    durable: BTreeMap<String, BTreeMap<u64, u64>>,
}

/// How many of `of` members the rule lets a shard lose. The rule, written
/// again here: the check shares no code with the fault engine.
fn may_lose(keep: Keep, of: usize) -> usize {
    match keep {
        Keep::Majority => of.saturating_sub(of / 2 + 1),
        Keep::AtLeast(copies) => of.saturating_sub(copies),
        _ => 0,
    }
}

impl Cluster {
    /// The iteration's cluster, drawn and published on first use.
    #[must_use]
    pub fn shared(ctx: &SimContext) -> Self {
        if let Some(cluster) = ctx.state().get::<Self>(CLUSTER) {
            return cluster;
        }
        let nodes = ctx.topology().ips_in_group("shard_node");
        let random = ctx.random();
        let mut shards = Vec::new();
        // The nodes of a shard start at a drawn place in the group, so two
        // shards share some of their machines and not others.
        let mut place = |name, keep, count: usize| {
            let first = random.random_range(0..nodes.len());
            let placed = nodes.iter().cycle().skip(first).take(count);
            let mut shard = ShardState::new(name, keep, placed.cloned().collect());
            shard.repairs = random.random_bool(0.7);
            shards.push(shard);
        };
        place("main", Keep::Majority, random.random_range(3..NODES + 1));
        if random.random_bool(0.5) {
            place("all", Keep::All, random.random_range(1..3));
        }
        if random.random_bool(0.8) {
            let count = random.random_range(2..NODES);
            place("some", Keep::AtLeast(random.random_range(1..count)), count);
        }
        let cluster = Self {
            plan: Plan {
                moves: random.random_bool(0.7),
                rules: random.random_bool(0.7),
                on_error: match random.random_range(0..3) {
                    0 => OnError::LiveOn,
                    1 => OnError::Crash,
                    _ => OnError::CrashLater,
                },
                files: Files {
                    slots: SLOTS[random.random_range(0..SLOTS.len())],
                    tails: random.random_bool(0.5),
                    labels: random.random_bool(0.5),
                    leaves_slots: random.random_bool(0.5),
                },
            },
            shards: Arc::new(Mutex::new(shards)),
            resting: Arc::new(Mutex::new(Vec::new())),
        };
        ctx.state().publish(CLUSTER, cluster.clone());
        cluster
    }

    /// Ends when the operator has news ([`tell`](Self::tell)).
    fn news(&self) -> oneshot::Receiver<()> {
        let (send, news) = oneshot::channel();
        let mut resting = self
            .resting
            .lock()
            .expect("resting lock poisoned: prior task panicked");
        resting.retain(|node| !node.is_canceled());
        resting.push(send);
        news
    }

    /// Wake each node that rests between two turns.
    fn tell(&self) {
        let mut resting = self
            .resting
            .lock()
            .expect("resting lock poisoned: prior task panicked");
        for node in std::mem::take(&mut *resting) {
            // A node that is gone needs no news.
            let _ = node.send(());
        }
    }

    fn all<T>(&self, f: impl FnOnce(&mut Vec<ShardState>) -> T) -> T {
        f(&mut self
            .shards
            .lock()
            .expect("cluster lock poisoned: prior task panicked"))
    }

    fn with<T>(&self, shard: usize, f: impl FnOnce(&mut ShardState) -> T) -> T {
        self.all(|shards| f(&mut shards[shard]))
    }

    fn names(&self) -> Vec<&'static str> {
        self.all(|shards| shards.iter().map(|shard| shard.name).collect())
    }
}

/// How many copies each of `sets` that holds `me` may lose, for the strictest
/// one. No set needs a node that none of them holds.
fn room_beside(me: &str, keep: Keep, sets: &[BTreeSet<String>]) -> usize {
    let mine = sets.iter().filter(|set| set.contains(me));
    mine.map(|set| may_lose(keep, set.len()))
        .min()
        .unwrap_or(usize::MAX)
}

impl ShardState {
    fn new(name: &'static str, keep: Keep, placed: BTreeSet<String>) -> Self {
        Self {
            name,
            keep,
            repairs: true,
            epoch: 0,
            placed,
            next: None,
            planned: None,
            building: false,
            whole: BTreeSet::new(),
            truth: BTreeMap::new(),
            bad: BTreeMap::new(),
            no_label: BTreeSet::new(),
            read: BTreeMap::new(),
            at_limit: false,
            earlier: Vec::new(),
            before_shrink: 0,
            unsure: BTreeSet::new(),
            own: BTreeSet::new(),
            room: BTreeMap::new(),
            named: BTreeSet::new(),
            durable: BTreeMap::new(),
        }
    }

    /// The sets that must each keep their copies: the members among the
    /// nodes that hold the shard, and among the ones a move brings.
    fn sets(&self) -> Vec<BTreeSet<String>> {
        std::iter::once(&self.placed)
            .chain(&self.next)
            .map(|set| set & &self.whole)
            .collect()
    }

    /// `me` boots, or ends a clean turn: no disk error is open.
    fn is_clean(&mut self, me: &str) {
        let room = room_beside(me, self.keep, &self.sets());
        self.room.insert(me.to_string(), room);
    }

    /// `me` crashes itself. When a set needs its copy more than at some
    /// moment since the last clean turn, the loss is the program's own.
    fn crashes(&mut self, me: &str) {
        let now = room_beside(me, self.keep, &self.sets());
        if self.room.get(me).is_some_and(|most| now < *most) {
            self.own.insert(me.to_string());
        }
    }

    fn declare(&mut self) {
        let sets = self.sets();
        for (me, most) in &mut self.room {
            *most = room_beside(me, self.keep, &sets).max(*most);
        }
        self.named.extend(sets.iter().flatten().cloned());
        shard!(
            self.name,
            keep = self.keep,
            sets = sets,
            repairs = self.repairs,
            epoch = self.epoch
        );
    }

    /// Whether `me` holds a copy of the shard, or writes one for a move.
    fn wants(&self, me: &str) -> bool {
        self.placed.contains(me)
            || self.next.as_ref().is_some_and(|next| next.contains(me))
            || self.planned.as_ref().is_some_and(|(spare, _)| spare == me)
    }

    /// The copy of `me` is whole: list it. When a move waited for it, the
    /// move starts. A move may have taken `me` out while it wrote the copy:
    /// it then deletes the copy on its next turn.
    fn joins(&mut self, me: &str) {
        if !self.wants(me) {
            return;
        }
        self.whole.insert(me.to_string());
        if let Some((spare, leaver)) = self.planned.take_if(|(spare, _)| spare == me) {
            let mut next = self.placed.clone();
            if let Some(leaver) = leaver {
                next.remove(&leaver);
            } else {
                assert_reachable!("shards: a set grows");
            }
            next.insert(spare);
            self.next = Some(next);
            self.epoch += 1;
        }
        self.judge();
        self.declare();
    }

    /// Nothing is known of the damage of `me` any more: its boot ended, or its
    /// copy is gone.
    fn forgets(&mut self, me: &str) {
        self.bad.remove(me);
        self.no_label.remove(me);
    }

    /// `me` lost its copy: take it out. What it could not read went with it.
    fn leaves(&mut self, me: &str) {
        self.whole.remove(me);
        self.forgets(me);
        self.judge();
        self.declare();
    }

    /// The open move ends: only the new nodes hold the shard.
    fn end_move(&mut self) {
        if let Some(next) = self.next.take() {
            assert_reachable!("shards: a move ends");
            self.placed = next;
            self.whole = &self.whole & &self.placed;
            self.epoch += 1;
            self.judge();
            self.declare();
        }
    }

    /// How many copies a set of `of` members may lose, under the rule or an
    /// earlier one.
    fn allowed(&self, of: usize) -> usize {
        let earlier = self.earlier.iter().map(|keep| may_lose(*keep, of));
        earlier.fold(may_lose(self.keep, of), usize::max)
    }

    /// The rule or the size of a set changes now: what was allowed until here
    /// stays allowed until each node reads its copy sound.
    fn all_unsure(&mut self) {
        self.unsure = &self.placed | self.next.as_ref().unwrap_or(&self.placed);
    }

    /// The rule becomes `keep`.
    fn change_rule(&mut self, keep: Keep) {
        self.earlier.push(self.keep);
        self.all_unsure();
        self.keep = keep;
        self.epoch += 1;
        self.declare();
    }

    /// A move to one node fewer starts. No new copy is needed, so nothing
    /// waits.
    fn shrink(&mut self, leaver: &str) {
        assert_reachable!("shards: a set shrinks");
        for set in self.sets() {
            self.before_shrink = self.before_shrink.max(self.allowed(set.len()));
        }
        self.all_unsure();
        let mut next = self.placed.clone();
        next.remove(leaver);
        self.next = Some(next);
        self.epoch += 1;
        self.judge();
        self.declare();
    }

    /// Whether the shard can live on one node fewer: a majority stays one of
    /// three at least, a number of copies keeps a node to spare, and a shard
    /// that needs every copy keeps one node.
    fn can_shrink(&self) -> bool {
        match self.keep {
            Keep::Majority => self.placed.len() > 3,
            Keep::AtLeast(copies) => self.placed.len() > copies + 1,
            _ => self.placed.len() > 1,
        }
    }

    /// The operator sees a node in trouble and asks for more copies: the
    /// shard may lose `spare` of them from now on. Whether the rule changed.
    fn ask_more(&mut self, spare: usize) -> bool {
        if let Keep::AtLeast(now) = self.keep
            && now + spare < self.placed.len()
        {
            assert_reachable!("shards: a rule asks for more copies");
            self.change_rule(Keep::AtLeast(self.placed.len() - spare));
            return true;
        }
        false
    }

    /// No record is unreadable on more members of a set than the rule lets
    /// it lose.
    fn judge(&mut self) {
        self.unsure.retain(|node| self.whole.contains(node));
        if self.unsure.is_empty() {
            self.earlier.clear();
            self.before_shrink = 0;
        }
        for set in self.sets() {
            let limit = self.allowed(set.len()).max(self.before_shrink);
            for id in 0..RECORDS {
                let on = set
                    .iter()
                    .filter(|node| !self.own.contains(*node))
                    .filter(|node| {
                        self.no_label.contains(*node)
                            || self.bad.get(*node).is_some_and(|bad| bad.contains(&id))
                    })
                    .count();
                assert_always!(
                    on <= limit,
                    "shards: the rule of a shard holds for each record",
                    { "shard" => self.name, "record" => id, "unreadable" => on, "members" => set.len() }
                );
                self.at_limit |= on > 0 && on == limit;
            }
        }
    }

    /// Node `me` read its files, in a turn that started at epoch `started`:
    /// `bad` are the records that do not read, and `labelled` says whether the
    /// label does. A store that repairs nothing reads around its label.
    fn found(&mut self, me: &str, started: u64, mut bad: BTreeSet<u64>, labelled: bool) {
        if !self.repairs && !bad.is_empty() {
            // The node refuses the copy, so each of its records is lost.
            bad = (0..RECORDS).collect();
        }
        let labelled = labelled || !self.repairs;
        if labelled {
            self.no_label.remove(me);
        } else {
            self.no_label.insert(me.to_string());
        }
        if bad.is_empty() && labelled {
            self.own.remove(me);
            if started == self.epoch {
                self.unsure.remove(me);
            }
        }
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

    /// What keeps the shard from being healed: an open move, a node with no
    /// whole copy, a record that a node did not read at its last version.
    fn unhealed(&self) -> Vec<String> {
        let mut left = Vec::new();
        if self.next.is_some() || self.planned.is_some() {
            left.push("a move is open".to_string());
        }
        for node in &self.placed {
            if !self.whole.contains(node) {
                left.push(format!("{node} is not a member"));
            }
            for id in 0..RECORDS {
                let want = self.truth.get(&id).copied().unwrap_or(0);
                let read = self.read.get(node).and_then(|read| read.get(&id));
                if read != Some(&want) {
                    left.push(format!("{node} {id}: want {want}, read {read:?}"));
                }
            }
        }
        left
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
        self.cluster.all(|shards| {
            for shard in shards {
                shard.forgets(&self.me);
            }
        });
    }
}

/// The open files of a node's copy of a shard.
struct Store<F> {
    shard: usize,
    name: &'static str,
    /// The bytes of a record in each file.
    slots: [usize; 2],
    index: F,
    data: F,
    /// The label, in a seed where a copy has one.
    label: Option<F>,
    /// The label must be written again.
    owes_label: bool,
    /// The records that a write or a sync failed on, or that no sync covered
    /// yet: the disk may not hold what a read shows, so only a new write and
    /// a sync that succeeds make them durable.
    unsynced: BTreeSet<u64>,
    /// A read of this boot failed: a disk error is open, as after a write or
    /// a sync that failed.
    failed: bool,
    /// For a store that repairs nothing: the version of each record that the
    /// node read when it opened the copy, or wrote since.
    known: BTreeMap<u64, u64>,
    /// For a store that repairs nothing: the turns until the node opens the
    /// copy again.
    turns: u32,
    /// For a store that repairs nothing: the records that it writes in one
    /// slot only, and which one (0 is the index), because the other one did not
    /// read.
    alone: BTreeMap<u64, usize>,
}

/// The two files with the records of a copy of the shard `name`.
fn paths(name: &str) -> [String; 2] {
    [format!("{name}/index"), format!("{name}/data")]
}

/// The file that says whose copy its directory holds, before the first record
/// is there.
fn label_path(name: &str) -> String {
    format!("{name}/label")
}

/// The bytes of a label.
fn label_of(name: &str) -> Vec<u8> {
    let mut bytes = name.as_bytes().to_vec();
    bytes.resize(LABEL, b'.');
    bytes
}

/// Read a slot whole. A file that ends too early is `UnexpectedEof`.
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
    fn new(
        (shard, name): (usize, &'static str),
        slots: [usize; 2],
        [index, data]: [F; 2],
        label: Option<F>,
    ) -> Self {
        Self {
            shard,
            name,
            slots,
            index,
            data,
            label,
            owes_label: false,
            unsynced: BTreeSet::new(),
            failed: false,
            known: BTreeMap::new(),
            turns: 0,
            alone: BTreeMap::new(),
        }
    }

    /// The bytes of a slot, if it reads. A file that ends too early lost
    /// bytes, and that is no disk error.
    fn sound(&mut self, slot: io::Result<Vec<u8>>) -> Option<Vec<u8>> {
        let eof = io::ErrorKind::UnexpectedEof;
        self.failed |= slot.as_ref().is_err_and(|error| error.kind() != eof);
        slot.ok()
    }

    /// The version of the record `id`; `None` when one of its slots does not
    /// read or is damaged. An update writes one slot after the other, so a
    /// boot that ended between the two leaves two sound slots: the record is
    /// then at the older version, and the turn writes it again.
    async fn read(&mut self, id: u64) -> Option<u64> {
        let [index_slot, data_slot] = self.slots;
        let index = read_slot(&self.index, id, index_slot).await;
        let index = self.sound(index)?;
        let data = read_slot(&self.data, id, data_slot).await;
        let data = self.sound(data)?;
        Some(version_in(id, &index)?.min(version_in(id, &data)?))
    }

    /// The version of the record `id` in a store that repairs nothing: one
    /// sound slot is enough. When the two differ, the newer one is the record:
    /// a crash came between two writes, the disk lost one, or the node left the
    /// other slot and it reads again now. The node then writes both again.
    async fn read_either(&mut self, id: u64, leaves_slots: bool) -> Option<u64> {
        let [index_slot, data_slot] = self.slots;
        let index = read_slot(&self.index, id, index_slot).await;
        let index = self.sound(index).and_then(|slot| version_in(id, &slot));
        let data = read_slot(&self.data, id, data_slot).await;
        let data = self.sound(data).and_then(|slot| version_in(id, &slot));
        if index.is_some() != data.is_some() {
            assert_reachable!("shards: a node reads around a damaged slot");
            if leaves_slots {
                self.alone.insert(id, usize::from(index.is_none()));
            }
        } else if index != data {
            assert_reachable!("shards: a slot reads with an old version");
            self.unsynced.insert(id);
        }
        index.max(data)
    }

    /// Write version `version` of the record `id` at both of its locations, or
    /// at the one that the node still uses.
    async fn write(&mut self, id: u64, version: u64) -> io::Result<()> {
        self.unsynced.insert(id);
        self.known.insert(id, version);
        let [index_slot, data_slot] = self.slots;
        let (index, data) = (offset(id, index_slot), offset(id, data_slot));
        let [index_path, data_path] = paths(self.name);
        let index_at = (index_path, index..index + index_slot as u64);
        let data_at = (data_path, data..data + data_slot as u64);
        match self.alone.get(&id) {
            Some(0) => {
                record!(self.name, id, [index_at]);
                return write_slot(&self.index, id, &slot_of(id, version, index_slot)).await;
            }
            Some(_) => {
                record!(self.name, id, [data_at]);
                return write_slot(&self.data, id, &slot_of(id, version, data_slot)).await;
            }
            None => record!(self.name, id, [index_at, data_at]),
        }
        write_slot(&self.index, id, &slot_of(id, version, index_slot)).await?;
        write_slot(&self.data, id, &slot_of(id, version, data_slot)).await
    }

    /// Write `len` bytes past the last record of the data, and cut them off
    /// again with no sync: a crash may bring the length back, or cut the write.
    async fn tail(&mut self, len: usize) -> io::Result<()> {
        let end = offset(RECORDS, self.slots[1]);
        let wrote = self.data.write_at(end, &vec![0xA5; len]).await;
        self.data.set_len(end).await?;
        assert_reachable!("shards: a node cuts a tail with no sync");
        wrote.map(|_| ())
    }

    /// Whether every byte that no record names reads, right or wrong: the
    /// label, and what a crash brought back behind the last record. A sector
    /// that does not read can hold anything.
    async fn reads_the_rest(&mut self) -> bool {
        let [index_slot, data_slot] = self.slots;
        let mut parts = vec![
            (&self.index, offset(RECORDS, index_slot)),
            (&self.data, offset(RECORDS, data_slot)),
        ];
        parts.extend(self.label.iter().map(|label| (label, 0)));
        let mut reads = true;
        for (file, mut at) in parts {
            let mut bytes = [0; LABEL];
            loop {
                match file.read_at(at, &mut bytes).await {
                    Ok(0) => break,
                    Ok(n) => at += n as u64,
                    Err(_) => {
                        reads = false;
                        break;
                    }
                }
            }
        }
        self.failed |= !reads;
        reads
    }

    /// Whether the label is there, if the copy has one.
    async fn reads_label(&mut self) -> bool {
        let Some(label) = &self.label else {
            return true;
        };
        let bytes = read_slot(label, 0, LABEL).await;
        let reads = self.sound(bytes) == Some(label_of(self.name));
        if !reads {
            assert_reachable!("shards: a node found a damaged label");
        }
        reads
    }

    /// Write the label again.
    async fn write_label(&mut self) -> io::Result<()> {
        self.owes_label = true;
        match &self.label {
            Some(label) => write_slot(label, 0, &label_of(self.name)).await,
            None => Ok(()),
        }
    }

    /// Read every record: the versions, and the records that do not read. In a
    /// store that `repairs` damage, a record needs both of its slots.
    /// `leaves_slots` is for the other stores ([`Files::leaves_slots`]).
    async fn read_all(
        &mut self,
        repairs: bool,
        leaves_slots: bool,
    ) -> (BTreeMap<u64, u64>, BTreeSet<u64>) {
        let mut held = BTreeMap::new();
        let mut bad = BTreeSet::new();
        for id in 0..RECORDS {
            let version = if repairs {
                self.read(id).await
            } else {
                self.read_either(id, leaves_slots).await
            };
            if let Some(version) = version {
                held.insert(id, version);
            } else {
                assert_reachable!("shards: a node found a damaged record");
                bad.insert(id);
            }
        }
        (held, bad)
    }

    /// Whether a write waits for a sync.
    fn owes(&self) -> bool {
        self.owes_label || !self.unsynced.is_empty()
    }

    /// Make every write durable, and say so in the `durable` versions of the
    /// node.
    async fn sync(&mut self, cluster: &Cluster, me: &str) -> io::Result<()> {
        if let Some(label) = &self.label {
            label.sync_all().await?;
        }
        self.owes_label = false;
        self.index.sync_all().await?;
        self.data.sync_all().await?;
        let synced = std::mem::take(&mut self.unsynced);
        cluster.with(self.shard, |state| {
            let durable = state.durable.entry(me.to_string()).or_default();
            for id in synced {
                if let Some(version) = self.known.get(&id) {
                    durable.insert(id, *version);
                }
            }
        });
        Ok(())
    }
}

/// Open the files of a member; `None` when the disk does not hold them. The
/// last boot may have ended after a failed sync, with the page cache kept: a
/// read would then show bytes that the disk does not hold, so the cache goes
/// first.
async fn open<P: StorageProvider>(
    provider: &P,
    cluster: &Cluster,
    (shard, name): (usize, &'static str),
) -> io::Result<Option<Store<P::File>>> {
    let [index, data] = paths(name);
    let label = cluster.plan.files.labels.then(|| label_path(name));
    for path in [&index, &data].into_iter().chain(&label) {
        if !provider.exists(path).await? {
            return Ok(None);
        }
    }
    let label = match label {
        Some(path) => Some(provider.open(&path, OpenOptions::read_write()).await?),
        None => None,
    };
    let index = provider.open(&index, OpenOptions::read_write()).await?;
    let data = provider.open(&data, OpenOptions::read_write()).await?;
    let store = Store::new(
        (shard, name),
        cluster.plan.files.slots,
        [index, data],
        label,
    );
    store.index.drop_cache().await?;
    store.data.drop_cache().await?;
    if let Some(label) = &store.label {
        label.drop_cache().await?;
    }
    Ok(Some(store))
}

/// Delete the store of the shard `name`, if the disk holds any of it.
async fn delete<P: StorageProvider>(provider: &P, name: &str) -> io::Result<()> {
    // Said before the first delete, since a crash may leave one file, and also
    // with no file to delete: a crash may have taken the names of a store that
    // no record and no label said the owner of.
    record::give_up(name);
    let mut held = Vec::new();
    for path in paths(name).into_iter().chain([label_path(name)]) {
        if provider.exists(&path).await? {
            held.push(path);
        }
    }
    if held.is_empty() {
        return Ok(());
    }
    for path in held {
        provider.delete(&path).await?;
    }
    provider.sync_dir(name).await
}

/// Write a whole copy from the truth, durable when this returns. The node is
/// not a member meanwhile, so nothing counts on the copy.
async fn build<P: StorageProvider>(
    provider: &P,
    cluster: &Cluster,
    me: &str,
    (shard, name): (usize, &'static str),
) -> io::Result<Store<P::File>> {
    cluster.with(shard, |state| {
        state.forgets(me);
        state.durable.remove(me);
    });
    delete(provider, name).await?;
    provider.create_dir_all(name).await?;
    let new = || OpenOptions::create_write().read(true);
    let [index, data] = paths(name);
    let label = if cluster.plan.files.labels {
        let path = label_path(name);
        let label = provider.open(&path, new()).await?;
        record::claim(name, &path);
        write_slot(&label, 0, &label_of(name)).await?;
        label.sync_all().await?;
        provider.sync_dir(name).await?;
        provider.sync_dir(".").await?;
        Some(label)
    } else {
        None
    };
    let index = provider.open(&index, new()).await?;
    let data = provider.open(&data, new()).await?;
    let mut store = Store::new(
        (shard, name),
        cluster.plan.files.slots,
        [index, data],
        label,
    );
    let truth = cluster.with(shard, |state| {
        state.building |= state.planned.as_ref().is_some_and(|(spare, _)| spare == me);
        state.truth.clone()
    });
    for id in 0..RECORDS {
        store
            .write(id, truth.get(&id).copied().unwrap_or(0))
            .await?;
    }
    store.sync(cluster, me).await?;
    provider.sync_dir(name).await?;
    provider.sync_dir(".").await?;
    Ok(store)
}

/// One turn of a node with a whole copy: read every record, then write again
/// what does not read, what is behind the truth, and what a failed sync may
/// have lost. A store that repairs nothing goes by what it knows instead of a
/// read. Whether every record was there already.
async fn turn<F: StorageFile>(
    store: &mut Store<F>,
    cluster: &Cluster,
    me: &str,
) -> io::Result<bool> {
    let shard = store.shard;
    let (started, repairs) = cluster.with(shard, |state| (state.epoch, state.repairs));
    let mut whole = true;
    let held = if repairs {
        let (held, bad) = store.read_all(true, false).await;
        let labelled = store.reads_label().await;
        store.owes_label |= !labelled;
        cluster.with(shard, |state| state.found(me, started, bad, labelled));
        held
    } else {
        store.known.clone()
    };
    let truth = cluster.with(shard, |state| state.truth.clone());
    for id in 0..RECORDS {
        let want = truth.get(&id).copied().unwrap_or(0);
        assert_always!(
            held.get(&id).is_none_or(|version| *version <= want),
            "shards: a record reads a version that was written",
            { "shard" => store.name, "record" => id }
        );
        if held.get(&id) != Some(&want) || store.unsynced.contains(&id) {
            whole = false;
            cluster.with(shard, |state| state.rewrites(me, id));
            store.write(id, want).await?;
        }
    }
    if store.owes_label {
        whole = false;
        cluster.with(shard, |state| state.no_label.remove(me));
        store.write_label().await?;
    }
    if store.owes() {
        store.sync(cluster, me).await?;
    }
    if repairs {
        cluster.with(shard, |state| state.read.insert(me.to_string(), held));
    }
    Ok(whole)
}

/// A node opens a copy of a shard whose nodes repair nothing: read every
/// record once. Whether the copy is good; the node refuses it otherwise.
async fn load(
    provider: &SimStorageProvider,
    store: &mut Store<SimFile>,
    cluster: &Cluster,
    me: &str,
    random: &impl RandomProvider,
) -> bool {
    let shard = store.shard;
    let started = cluster.with(shard, |state| state.epoch);
    let (held, mut bad) = store.read_all(false, cluster.plan.files.leaves_slots).await;
    if !store.reads_the_rest().await {
        // About one seed in a thousand gets here, so no run must reach it.
        assert_reachable!("shards: a node refuses a copy with a sector that does not read");
        bad = (0..RECORDS).collect();
    }
    // The label holds no record: the node reads around wrong bytes there, and
    // writes it again.
    let labelled = store.reads_label().await;
    store.owes_label |= !labelled;
    let good = bad.is_empty();
    if let Ok(damage) = provider.record_damage()
        && !damage.costs_copy_of(store.name)
    {
        let durable = cluster.with(shard, |state| state.durable.get(me).cloned());
        for (id, version) in durable.unwrap_or_default() {
            if damage.damaged.contains(&(store.name.to_string(), id)) {
                continue;
            }
            assert_always!(
                held.get(&id).is_none_or(|held| *held >= version),
                "shards: a record of a good copy never goes back",
                { "shard" => store.name, "record" => id, "durable" => version, "held" => format!("{:?}", held.get(&id)) }
            );
        }
    }
    cluster.with(shard, |state| {
        state.found(me, started, bad, labelled);
        state.read.insert(me.to_string(), held.clone());
    });
    store.known = held;
    store.turns = random.random_range(1..40);
    good
}

/// The first look of a boot at the shard `at`, or the first after a move
/// brought it here: open the copy, or write a new one and list the node.
async fn settle(
    provider: &SimStorageProvider,
    cluster: &Cluster,
    me: &str,
    at: (usize, &'static str),
    random: &impl RandomProvider,
) -> io::Result<Store<SimFile>> {
    let (member, repairs) = cluster.with(at.0, |state| (state.whole.contains(me), state.repairs));
    // A disk error stays open when the store that met it is replaced.
    let mut failed = false;
    if member {
        if let Some(mut store) = open(provider, cluster, at).await? {
            if repairs || load(provider, &mut store, cluster, me, random).await {
                return Ok(store);
            }
            failed = store.failed;
            assert_reachable!("shards: a node refuses a copy that it cannot repair");
        }
        assert_reachable!("shards: a member lost its copy and writes it again");
        cluster.with(at.0, |state| state.leaves(me));
    }
    // The first boot, a build that a crash cut short, a wipe, or a spare.
    let mut store = build(provider, cluster, me, at).await?;
    if cluster.all(|shards| shards.iter().all(|shard| !shard.named.contains(me))) {
        // No declaration named this machine yet, so the engine must keep the
        // whole of it: a copy that the node read whole is whole when it joins.
        if repairs {
            while !turn(&mut store, cluster, me).await? {}
        } else {
            while !load(provider, &mut store, cluster, me, random).await {
                failed |= store.failed;
                store = build(provider, cluster, me, at).await?;
            }
        }
        store.failed |= failed;
        assert_reachable!("shards: a new machine joins on its own read");
        cluster.with(at.0, |state| state.joins(me));
        return Ok(store);
    }
    // A fault on a node that is not a member costs the shard nothing, so
    // the engine admits any. The copy joins only once it is whole: the
    // same instant shows no damage on its disk and lists it.
    while provider.record_damage().is_ok_and(|damage| {
        damage.costs_copy_of(at.1) || damage.damaged.iter().any(|(shard, _)| shard == at.1)
    }) {
        assert_reachable!("shards: a new copy is damaged before it joins");
        if repairs {
            turn(&mut store, cluster, me).await?;
            store.sync(cluster, me).await?;
        } else {
            store = build(provider, cluster, me, at).await?;
        }
    }
    store.failed |= failed;
    cluster.with(at.0, |state| state.joins(me));
    Ok(store)
}

/// A file of a node's disk.
type SimFile = <SimStorageProvider as StorageProvider>::File;

/// What a node holds open, by shard: `None` once it knows that its disk
/// holds nothing of a shard that is not here.
type Stores = BTreeMap<usize, Option<Store<SimFile>>>;

/// A node's work on one shard: settle, take a turn, or delete the store that
/// a move left here.
async fn work(
    provider: &SimStorageProvider,
    cluster: &Cluster,
    me: &str,
    (at, stores): ((usize, &'static str), &mut Stores),
    random: &impl RandomProvider,
) -> io::Result<()> {
    if !cluster.with(at.0, |state| state.wants(me)) {
        if !matches!(stores.get(&at.0), Some(None)) {
            stores.remove(&at.0);
            cluster.with(at.0, |state| state.forgets(me));
            delete(provider, at.1).await?;
            stores.insert(at.0, None);
        }
        return Ok(());
    }
    // A move may have ended, and a new one chosen this node, since its last
    // turn: a store that is open and not listed is one that it left.
    let listed = cluster.with(at.0, |state| state.whole.contains(me));
    let mut failed = false;
    if let Some(Some(store)) = stores.get_mut(&at.0) {
        // Every write must be durable before the node opens the copy again.
        // The workload asks for it when it wants a last look.
        let (repairs, asked) =
            cluster.with(at.0, |state| (state.repairs, !state.read.contains_key(me)));
        store.turns = store.turns.saturating_sub(1);
        if !repairs && !store.owes() && (asked || store.turns == 0) {
            failed = store.failed;
            stores.remove(&at.0);
        }
    }
    if !(listed && matches!(stores.get(&at.0), Some(Some(_)))) {
        let mut store = settle(provider, cluster, me, at, random).await?;
        store.failed |= failed;
        stores.insert(at.0, Some(store));
    }
    if let Some(Some(store)) = stores.get_mut(&at.0) {
        turn(store, cluster, me).await?;
    }
    Ok(())
}

/// A node of the group.
pub struct ShardNode;

/// What one boot of a node knows.
struct Boot {
    stores: Stores,
    /// A disk operation of this boot failed.
    failed: bool,
}

/// Crash this node with a restart soon after, and wait for it. A write to
/// each copy goes ahead of the crash and is not synced.
async fn crash(ctx: &SimContext, cluster: &Cluster, me: &str, boot: &mut Boot) {
    arrive(ctx, cluster, me, boot).await;
    cluster.all(|shards| shards.iter_mut().for_each(|shard| shard.crashes(me)));
    let delay = Duration::from_millis(ctx.random().random_range(10..2000));
    if ctx.crash_self(RebootKind::Crash, Some(delay)).is_ok() {
        assert_reachable!("shards: a node crashes itself after a disk error");
        std::future::pending::<()>().await;
    }
}

/// A new version of a record arrives while the node rests: it writes it at
/// once to each copy it holds, and reads and syncs on its next turn.
async fn arrive(ctx: &SimContext, cluster: &Cluster, me: &str, boot: &mut Boot) {
    let id = ctx.random().random_range(0..RECORDS);
    for (shard, store) in &mut boot.stores {
        let Some(store) = store else { continue };
        let version = cluster.with(*shard, |state| {
            (state.wants(me) && state.whole.contains(me)).then(|| {
                state.rewrites(me, id);
                let version = state.truth.entry(id).or_insert(0);
                *version += 1;
                *version
            })
        });
        if let Some(version) = version {
            // A write that failed is not synced: the next turn writes it.
            boot.failed |= store.write(id, version).await.is_err();
            if cluster.plan.files.tails && ctx.random().random_bool(0.3) {
                let len = ctx.random().random_range(1..2000);
                boot.failed |= store.tail(len).await.is_err();
            }
        }
    }
}

/// The life of one boot.
async fn live(ctx: &SimContext, cluster: &Cluster, me: &str) {
    let mut boot = Boot {
        stores: Stores::new(),
        failed: false,
    };
    cluster.all(|shards| shards.iter_mut().for_each(|shard| shard.is_clean(me)));
    let mut crash_in = None;
    loop {
        for at in cluster.names().into_iter().enumerate() {
            let work = work(
                ctx.storage(),
                cluster,
                me,
                (at, &mut boot.stores),
                ctx.random(),
            );
            if work.await.is_ok() {
                continue;
            }
            boot.failed = true;
            if cluster.plan.rules && ctx.random().random_bool(0.5) {
                let spare = ctx.random().random_range(0..2);
                cluster.all(|shards| {
                    for shard in shards {
                        shard.ask_more(spare);
                    }
                });
            }
            match cluster.plan.on_error {
                OnError::Crash => crash(ctx, cluster, me, &mut boot).await,
                OnError::CrashLater if crash_in.is_none() && ctx.random().random_bool(0.5) => {
                    crash_in = Some(ctx.random().random_range(1..20u32));
                }
                _ => assert_reachable!("shards: a node lives on after a disk error"),
            }
        }
        if let Some(turns) = &mut crash_in {
            *turns -= 1;
            if *turns == 0 {
                crash(ctx, cluster, me, &mut boot).await;
            }
        }
        boot.failed |= boot.stores.values().flatten().any(|store| store.failed);
        if !boot.failed {
            cluster.all(|shards| shards.iter_mut().for_each(|shard| shard.is_clean(me)));
        }
        let pause = Duration::from_millis(ctx.random().random_range(20..120));
        moonpool_sim::select! {
            _ = ctx.time().sleep(pause) => {}
            _ = cluster.news() => arrive(ctx, cluster, me, &mut boot).await,
        }
    }
}

#[async_trait]
impl Process for ShardNode {
    fn name(&self) -> &'static str {
        "shard_node"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let cluster = Cluster::shared(ctx);
        let me = ctx.my_ip().to_string();
        let _forget = Forget {
            cluster: cluster.clone(),
            me: me.clone(),
        };
        let _ = unless_shutdown(ctx, live(ctx, &cluster, &me)).await;
        Ok(())
    }
}

/// Writes new versions of the records, moves the shards and changes their
/// rules while the faults run, waits for the nodes to heal, and checks that
/// they did.
pub struct ShardWorkload;

/// Plan a move of `state` to a node that does not hold it, end the open one,
/// or change its rule.
fn operate(ctx: &SimContext, plan: Plan, state: &mut ShardState) {
    let random = ctx.random();
    if state.next.is_some() {
        state.end_move();
        return;
    }
    if plan.moves && state.planned.is_none() && random.random_bool(0.5) {
        let nodes = ctx.topology().ips_in_group("shard_node");
        let (held, spares): (Vec<_>, Vec<_>) = nodes
            .into_iter()
            .partition(|node| state.placed.contains(node));
        if held.is_empty() {
            return;
        }
        let leaver = held[random.random_range(0..held.len())].clone();
        // A shard swaps a node most of the time, and sometimes only takes one
        // more or gives one up.
        let change = random.random_range(0..4);
        if change == 0 && state.can_shrink() {
            state.shrink(&leaver);
        } else if !spares.is_empty() {
            let spare = spares[random.random_range(0..spares.len())].clone();
            state.building = false;
            state.planned = Some((spare, (change != 1).then_some(leaver)));
        }
        return;
    }
    if plan.rules
        && let Keep::AtLeast(now) = state.keep
    {
        let copies = random.random_range(1..state.placed.len());
        if copies > now {
            assert_reachable!("shards: a rule asks for more copies");
        }
        if copies != now {
            state.change_rule(Keep::AtLeast(copies));
        }
    }
}

#[async_trait]
impl Workload for ShardWorkload {
    fn name(&self) -> &'static str {
        "shard_client"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let cluster = Cluster::shared(ctx);
        let count = cluster.names().len();
        let random = ctx.random();
        loop {
            let pause = Duration::from_millis(random.random_range(20..300));
            let _ = ctx.time().sleep(pause).await;
            let shard = random.random_range(0..count);
            if let Some(ended) = chaos_ended_at() {
                if ctx.time().now().saturating_sub(ended) + LAST_LOOK >= TAIL {
                    break;
                }
                // The faults are quiet: a move that is open ends, and no new
                // one starts.
                cluster.with(shard, ShardState::end_move);
                continue;
            }
            let id = random.random_range(0..RECORDS);
            cluster.with(shard, |state| *state.truth.entry(id).or_insert(0) += 1);
            if random.random_bool(0.1) {
                cluster.with(shard, |state| operate(ctx, cluster.plan, state));
            }
        }
        cluster.all(|shards| shards.iter_mut().for_each(|shard| shard.read.clear()));
        let _ = ctx.time().sleep(LAST_LOOK).await;
        Ok(())
    }

    async fn check(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let cluster = Cluster::shared(ctx);
        for name in cluster.names() {
            let lost = ctx.shards().lost(name);
            assert_always!(
                lost.is_empty(),
                "shards: after the faults, the engine counts no copy lost",
                { "shard" => name, "lost" => format!("{lost:?}") }
            );
        }
        cluster.all(|shards| {
            for shard in shards.iter() {
                let left = shard.unhealed();
                assert_always!(
                    left.is_empty(),
                    "shards: after the faults, every node holds the last versions",
                    { "shard" => shard.name, "left" => format!("{left:?}") }
                );
                assert_sometimes!(shard.at_limit, "shards: a record at the limit of its rule");
            }
        });
        Ok(())
    }
}

/// Rots bytes of the records that the nodes declared, or makes them read
/// wrong for a boot or two, and kills a node at the
/// moment that the operator acts.
pub struct ShardStrike;

/// Kill a node at the moment that the operator or a client acts: the kill is
/// decided now and lands one tick later, and the program learns of the act
/// between the two.
async fn strike_with_operator(
    ctx: &FaultContext,
    cluster: &Cluster,
    node: &str,
) -> SimulationResult<()> {
    match ctx.random().random_range(0..4) {
        0 if cluster.plan.rules => wipe_and_ask(ctx, cluster, node).await?,
        1 => {
            // A node that a move takes out starts to delete its store.
            let moving = cluster.all(|shards| {
                shards.iter().enumerate().find_map(|(at, state)| {
                    let leaver = state.placed.difference(state.next.as_ref()?).next()?;
                    Some((at, leaver.clone()))
                })
            });
            if let Some((shard, leaver)) = moving
                && !ctx.is_dead(&leaver)
            {
                ctx.reboot(&leaver, RebootKind::Crash)?;
                cluster.with(shard, ShardState::end_move);
                cluster.tell();
            }
        }
        2 => call_off_a_move(ctx, cluster).await?,
        _ => {
            ctx.reboot(node, RebootKind::Crash)?;
            cluster.tell();
            // The node still runs in this tick, and what it writes now never
            // reaches its disk. The engine reads the disks again to judge a
            // second kill, and it judges the rules in the step after that.
            let _ = ctx.time().sleep(Duration::ZERO).await;
            let mut others = ctx.process_ips().into_iter();
            if let Some(second) = others.find(|ip| ip != node && !ctx.is_dead(ip)) {
                ctx.reboot(&second, RebootKind::Crash)?;
                let _ = ctx.time().sleep(Duration::ZERO).await;
            }
        }
    }
    Ok(())
}

/// Crash a spare while it writes its copy for a move, and call the move off:
/// the node then deletes what the crash left of the copy.
async fn call_off_a_move(ctx: &FaultContext, cluster: &Cluster) -> SimulationResult<()> {
    let planned = || {
        cluster.all(|shards| {
            shards.iter().enumerate().find_map(|(at, state)| {
                let (spare, _) = state.planned.as_ref()?;
                state.building.then(|| (at, spare.clone()))
            })
        })
    };
    for _ in 0..1000 {
        if let Some((shard, spare)) = planned()
            && !ctx.is_dead(&spare)
        {
            assert_reachable!("shards: a move is called off while its spare writes");
            ctx.reboot(&spare, RebootKind::Crash)?;
            cluster.with(shard, |state| {
                state.planned = None;
                state.building = false;
            });
            break;
        }
        let _ = ctx.time().sleep(Duration::from_micros(100)).await;
    }
    Ok(())
}

/// Wipe `node`, and ask for every copy before the wipe lands: the copies
/// that the new rules ask for stay.
async fn wipe_and_ask(ctx: &FaultContext, cluster: &Cluster, node: &str) -> SimulationResult<()> {
    let holds = |name: &str| -> SimulationResult<bool> {
        Ok(ctx
            .record_copies(node)?
            .iter()
            .any(|copy| copy.shard == name))
    };
    ctx.reboot(node, RebootKind::CrashAndWipe)?;
    let asked: Vec<&'static str> = cluster.all(|shards| {
        shards
            .iter_mut()
            .filter_map(|shard| {
                let changed = shard.ask_more(0);
                // A set that grows may still lose one copy under a rule that
                // asks for every copy of the smaller set.
                let needed = room_beside(node, shard.keep, &shard.sets()) == 0;
                (changed && needed).then_some(shard.name)
            })
            .collect()
    });
    for name in asked {
        if !holds(name)? {
            continue;
        }
        // The kill lands before this ends, and the restart comes later.
        let _ = ctx.time().sleep(Duration::from_millis(1)).await;
        assert_always!(
            holds(name)?,
            "shards: a wipe takes no copy that a new rule asks for",
            { "shard" => name, "node" => node }
        );
    }
    Ok(())
}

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
            if let Some(cluster) = ctx.state().get::<Cluster>(CLUSTER)
                && ctx.random().random_bool(0.03)
            {
                strike_with_operator(ctx, &cluster, node).await?;
                continue;
            }
            let held = ctx.record_copies(node)?;
            if held.is_empty() {
                continue;
            }
            let copy = &held[ctx.random().random_range(0..held.len())];
            let (path, bytes) = if ctx.random().random_bool(0.1) {
                (label_path(&copy.shard), 0..LABEL as u64)
            } else {
                let at = ctx.random().random_range(0..copy.locations.len());
                copy.locations[at].clone()
            };
            let at = ctx.random().random_range(bytes);
            // The engine refuses the rot when the record, or the copy, may not
            // be lost now. Bytes past the durable end are not there, and in
            // some seeds no label is.
            if ctx.random().random_bool(0.5) {
                let _ = ctx.corrupt_bytes(node, &path, at..at + 1);
            } else {
                let boots = ctx.random().random_range(1..3);
                let _ = ctx.corrupt_reads(node, &path, at..at + 1, boots);
            }
        }
        Ok(())
    }
}

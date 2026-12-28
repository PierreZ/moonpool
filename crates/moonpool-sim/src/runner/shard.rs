//! The simulator's side of [`moonpool_buggify::shard!`]: the run's fault
//! engine and its record of every declaration.
//!
//! The code under test declares each shard with `shard!`: the machines that
//! hold a whole copy, and the rule ([`Keep`]) of the copies it must keep.
//! The harness says, for each machine group, who gives the rule
//! ([`GroupFaults`]): nobody (`Random`), the harness once (`Static`), or the
//! code (`Dynamic`). The run keeps both in one [`ShardBook`], around one
//! [`Engine`], read-only for harnesses and oracles
//! through [`SimContext::shards`](crate::SimContext::shards) and
//! [`FaultContext::shards`](crate::FaultContext::shards).
//!
//! # The one rule
//!
//! Every reboot, wipe and storage fault asks the engine first. A fault is
//! allowed when every set of every shard on the target still keeps the
//! copies that its rule needs. The engine counts a copy as lost when its
//! machine is down with no time to come back, when its machine has a wipe
//! decided, when it is empty after a wipe (until a later declaration adds
//! the machine back: a restated set refills nothing), when its disk shows damage in the bytes the shard
//! publishes (until the bytes are rewritten, truncated, deleted or no
//! longer published), or when a crash is decided on its machine and those
//! bytes hold writes not synced yet. A machine down with a time to come
//! back keeps its copies: a reboot is a pause.
//!
//! A fault on a copy that is already lost costs nothing, so faults pile up
//! there, and the engine waits for the repair before it takes more. A fault
//! that the code causes itself (a self-crash) is recorded, not judged. The
//! network is not judged: it keeps its own random faults.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use moonpool_buggify::shard::{Declaration, Keep, Replica, Sink};

use crate::chaos::state_handle::StateHandle;
use crate::engine::{Aim, CopyRead, Engine, Fault, Kind, Live, Quorum, Refusal, Span, set_label};
use crate::providers::ScriptedResolver;
use crate::sim::WeakSimWorld;

/// The run's state key the [`ShardBook`] is published under. The runner
/// publishes a fresh book for every iteration.
pub const SHARD_BOOK_KEY: &str = "moonpool:shard-book";

/// Who gives the rule of a machine group, and so what the fault engine may
/// do to it. Set with
/// [`SimulationBuilder::faults`](crate::SimulationBuilder::faults).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupFaults {
    /// Nobody: the group holds nothing to protect, and takes any fault at
    /// any time. The engine still keeps the rule of a shard that the code
    /// declares there, but it holds no machine before that call.
    #[default]
    Random,
    /// Nobody, whatever the code declares: any fault at any time. A shard that
    /// the code declares only on machines of such groups is recorded, and the
    /// engine does not judge it. It is for a harness that must be able to lose
    /// every machine, such as a demo where a person stops them.
    Unprotected,
    /// The harness, once: the group is one shard whose members are the
    /// machines of the group, with this rule, from time zero.
    Static(Keep),
    /// The code, with `shard!`. A machine of the group loses no data until
    /// a declaration names it: the code may hold data there that it has
    /// not declared yet, also a machine the group spawns later. A machine
    /// that a declaration named and that a later call leaves out of every
    /// shard is a spare and takes any fault.
    Dynamic,
}

/// The fault configuration of one machine group: who gives its rule, and
/// the kinds of fault the engine may draw for it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GroupConfig {
    /// Who gives the rule.
    pub faults: GroupFaults,
    /// The kinds of fault allowed; `None` for every kind.
    pub only: Option<Vec<Kind>>,
}

/// What the book and the engine did so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShardCounts {
    /// `shard!` calls recorded.
    pub declarations: u64,
    /// Moves started (a declaration with more than one set after one with
    /// one set).
    pub moves_started: u64,
    /// Moves done (a declaration with one set after one with more).
    pub moves_done: u64,
    /// Declarations dropped because their epoch was below the highest
    /// epoch the shard saw: the calls of a deposed caller.
    pub stale: u64,
    /// Declarations with no rule for a shard that had none: errors of the
    /// code under test, reported by the run.
    pub no_rule: u64,
    /// Declarations with a member that names no address (not an IP, and a
    /// host the name table does not know): errors of the code under test,
    /// reported by the run.
    pub unresolved: u64,
    /// Faults the engine allowed, by kind.
    pub allowed: BTreeMap<Kind, u64>,
    /// Faults the engine refused, by kind.
    pub refused: BTreeMap<Kind, u64>,
    /// Faults the code caused itself, recorded with no judgement.
    pub recorded: u64,
}

impl ShardCounts {
    /// The faults the engine refused, of every kind.
    #[must_use]
    pub fn refused_total(&self) -> u64 {
        self.refused.values().sum()
    }

    /// The faults of `kind` the engine allowed.
    #[must_use]
    pub fn allowed_of(&self, kind: Kind) -> u64 {
        self.allowed.get(&kind).copied().unwrap_or_default()
    }

    /// The faults of `kind` the engine refused.
    #[must_use]
    pub fn refused_of(&self, kind: Kind) -> u64 {
        self.refused.get(&kind).copied().unwrap_or_default()
    }
}

/// One shard's run, for the report: the time it spent with room for 0, 1
/// and 2 or more losses, and the faults the engine admitted on its copies
/// and the faults that waited for a repair because of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShardReport {
    /// Simulated time with room for no loss (`[0]`), one loss (`[1]`), and
    /// two losses or more (`[2]`).
    pub room: [Duration; 3],
    /// Faults the engine admitted on a machine that holds a copy, by kind.
    pub admitted: BTreeMap<Kind, u64>,
    /// Faults the engine refused because this shard needs the copy, by
    /// kind: they wait for a repair.
    pub waited: BTreeMap<Kind, u64>,
    /// The processes that declared the shard, by IP (`"outside a process"`
    /// for a call with no process): more than one is legal (a leader and a
    /// move starter), and a stale caller overwrites a newer call. A stale
    /// caller that restarted on the same IP does not show here.
    pub declared_by: BTreeSet<String>,
    /// The runs in which more than one process declared the shard: 1 for
    /// one run, summed by [`absorb`](Self::absorb).
    pub runs_declared_by_several: u64,
}

impl ShardReport {
    /// Add `other` into this report.
    pub fn absorb(&mut self, other: &Self) {
        for (sum, add) in self.room.iter_mut().zip(other.room) {
            *sum += add;
        }
        for (kind, count) in &other.admitted {
            *self.admitted.entry(*kind).or_default() += count;
        }
        for (kind, count) in &other.waited {
            *self.waited.entry(*kind).or_default() += count;
        }
        self.declared_by.extend(other.declared_by.iter().cloned());
        self.runs_declared_by_several += other.runs_declared_by_several;
    }
}

/// One declaration, as recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardEvent {
    /// Simulated time of the call.
    pub at: Duration,
    /// The shard's name.
    pub name: String,
    /// The calling process's IP, or `None` outside a process.
    pub process: Option<String>,
    /// The call site, `file:line`.
    pub site: &'static str,
    /// The rule, when the call gave one.
    pub keep: Option<Keep>,
    /// The sets (the members first), or `None` for a shard that is gone.
    pub sets: Option<Vec<Vec<Replica>>>,
    /// The caller's epoch, when the call gave one.
    pub epoch: Option<u128>,
    /// Whether the run dropped the call: its epoch was below the highest
    /// epoch the shard saw.
    pub stale: bool,
}

/// A shard as the book holds it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardState {
    /// What the shard must keep.
    pub keep: Keep,
    /// The sets that each keep their copies, as the code named them: the
    /// members first, then the sets of a move. Never empty.
    pub sets: Vec<Vec<Replica>>,
}

impl ShardState {
    /// The current members: the first set.
    #[must_use]
    pub fn members(&self) -> &[Replica] {
        self.sets.first().map_or(&[], Vec::as_slice)
    }

    /// Whether the shard is moving: it has more than one set.
    #[must_use]
    pub fn is_moving(&self) -> bool {
        self.sets.len() > 1
    }

    /// Every replica of every set, sorted and without duplicates.
    #[must_use]
    pub fn replicas(&self) -> Vec<Replica> {
        let all: BTreeSet<Replica> = self.sets.iter().flatten().cloned().collect();
        all.into_iter().collect()
    }
}

/// A set of a shard that keeps fewer clean copies than its rule needs
/// ([`Shards::below_rule`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BelowRule {
    /// The shard's name. A group whose machines no declaration named yet is
    /// here under a name that [`Shards::get`] does not know.
    pub shard: String,
    /// The index of the set in [`ShardState::sets`]: 0 for the members.
    pub set: usize,
    /// The clean copies that the set keeps.
    pub keeps: usize,
    /// The machines of the set.
    pub of: usize,
    /// The clean copies that the rule needs.
    pub needs: usize,
}

impl BelowRule {
    /// The set that the fault engine names as `(shard, set, keeps, of, needs)`.
    pub(crate) fn of_engine(
        (shard, set, keeps, of, needs): (String, usize, usize, usize, usize),
    ) -> Self {
        Self {
            shard,
            set,
            keeps,
            of,
            needs,
        }
    }
}

impl std::fmt::Display for BelowRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            shard,
            set,
            keeps,
            of,
            needs,
        } = self;
        let set = set_label(*set);
        write!(
            f,
            "shard `{shard}` keeps {keeps} clean copies of {of}{set} and needs {needs}"
        )
    }
}

/// The process IP a replica names: a plain IP (`"10.0.1.1"`) or an IP and a
/// port (`"10.0.1.1:4500"`). A host name has none: the name table resolves
/// it (see [`ShardBook::resolve_names`]).
#[must_use]
pub fn replica_ip(replica: &Replica) -> Option<IpAddr> {
    let address = replica.address();
    address.parse::<IpAddr>().ok().or_else(|| {
        address
            .parse::<std::net::SocketAddr>()
            .ok()
            .map(|socket| socket.ip())
    })
}

/// The name of the shard a [`GroupFaults::Static`] group makes.
fn static_name(group: &str) -> String {
    format!("group {group}")
}

/// The name of the guard a [`GroupFaults::Dynamic`] group holds on each of
/// its machines until a declaration names that machine.
fn guard_name(group: &str) -> String {
    format!("group {group}, machines no declaration named")
}

/// What a disk shows for the copies it holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CopyMarks {
    /// The shards whose whole copy is damaged.
    pub(crate) damaged: BTreeSet<String>,
    /// Among the damaged ones, the shards whose copy the code has nothing
    /// to rebuild from ([`Engine::set_ruined`]).
    pub(crate) ruined: BTreeSet<String>,
    /// The shards whose whole copy a crash could tear.
    pub(crate) dirty: BTreeSet<String>,
    /// For the other shards, the records lost on their own.
    pub(crate) records: BTreeMap<String, crate::engine::Records>,
    /// What is damaged only by a hole that the code declared itself
    /// ([`CopyRead::holed`]).
    pub(crate) holed: BTreeMap<String, BTreeSet<Option<u64>>>,
    /// The shards that some byte of the disk carries a `record!` key of.
    pub(crate) keyed: BTreeSet<String>,
}

/// Who placed the new damage that a read of the disks shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Shows {
    /// The engine, which judged it.
    #[default]
    Judged,
    /// The kill of the machine, which just landed.
    Torn,
    /// A scenario, with no judgement: nobody lost it.
    Unjudged,
}

#[derive(Debug, Default)]
struct Book {
    engine: Engine,
    shards: BTreeMap<String, ShardState>,
    events: Vec<ShardEvent>,
    counts: ShardCounts,
    /// What the reads of the disks show now ([`ShardBook::reading`]).
    shows: Shows,
    /// The machines of each dynamic group that no declaration named yet:
    /// they hold the group's guard.
    guards: BTreeMap<String, BTreeSet<IpAddr>>,
    /// The machines a declaration named: they hold no guard, also when
    /// their group spawns them after the call.
    named: BTreeSet<IpAddr>,
    /// The machines of the `Unprotected` groups.
    unprotected: BTreeSet<IpAddr>,
    /// The shards a group makes (a `Static` group's shard, a `Dynamic`
    /// group's guard): a retired machine leaves them.
    group_shards: BTreeSet<String>,
    /// Each group's fault configuration, for the machines it spawns later.
    configs: BTreeMap<String, GroupConfig>,
    /// The name table a replica named by `host:port` is resolved through.
    names: Option<ScriptedResolver>,
    /// Each shard's run so far, for the report.
    reports: BTreeMap<String, ShardReport>,
    /// The highest epoch each shard saw, kept after the shard is gone.
    epochs: BTreeMap<String, u128>,
    /// The simulated time of the last tick.
    last_tick: Option<Duration>,
    /// Each shard's room at the last tick, and the engine's version then.
    rooms: BTreeMap<String, usize>,
    rooms_version: Option<u64>,
    /// The unexplained breaches at the last tick.
    breaches: Vec<(String, usize, usize, usize, usize)>,
    /// The simulated time the disks were last read for the rule check.
    last_read: Option<Duration>,
    /// The world, to read the disks for a fresh answer.
    world: Option<WeakSimWorld>,
}

impl Book {
    /// The process IP of `replica`, through the name table for a host name.
    fn ip_of(&self, replica: &Replica) -> Option<IpAddr> {
        if let Some(ip) = replica_ip(replica) {
            return Some(ip);
        }
        let names = self.names.as_ref()?;
        let (host, _) = moonpool_core::split_host_port(replica.address()).ok()?;
        names.addresses(host).and_then(|ips| ips.first().copied())
    }

    /// Whether nobody protects a shard on the machines `named`: the group of
    /// each one is [`GroupFaults::Unprotected`]. One machine of another group is
    /// enough for the engine to judge the shard.
    fn is_unprotected(&self, named: &BTreeSet<IpAddr>) -> bool {
        !named.is_empty() && named.is_subset(&self.unprotected)
    }

    /// Gives the engine the `sets` of the shard `name` to judge, on the
    /// machines `named`, or takes the shard out of it when nobody protects
    /// them. `false` for a shard with no rule.
    fn give_to_engine(
        &mut self,
        name: &str,
        keep: Option<Keep>,
        named: &BTreeSet<IpAddr>,
        sets: Vec<BTreeSet<IpAddr>>,
    ) -> bool {
        if keep.is_some() && self.is_unprotected(named) {
            self.engine.gone(name);
            crate::assert_reachable!("shard: the shard of an unprotected group is not judged");
            return true;
        }
        self.engine.declare_sets(name, keep, sets).is_ok()
    }

    /// Lift the guard of each machine in `named` ([`GroupFaults::Dynamic`]).
    fn lift_guards(&mut self, named: &BTreeSet<IpAddr>) {
        self.named.extend(named.iter().copied());
        let touched: Vec<String> = self
            .guards
            .iter()
            .filter(|(_, ips)| !ips.is_disjoint(named))
            .map(|(group, _)| group.clone())
            .collect();
        for group in touched {
            let guard_shard = guard_name(&group);
            let left: BTreeSet<IpAddr> = self.guards[&group].difference(named).copied().collect();
            if left.is_empty() {
                self.guards.remove(&group);
                self.engine.gone(&guard_shard);
                self.group_shards.remove(&guard_shard);
                crate::assert_reachable!("shard: a dynamic group's guard lifts");
            } else {
                self.engine
                    .declare(&guard_shard, None, left.iter().copied(), None)
                    .expect("the guard has its rule");
                self.guards.insert(group, left);
                crate::assert_reachable!("shard: a dynamic group's guard lifts from one machine");
            }
        }
    }

    /// The machines of `replicas`, and the replicas that name no address:
    /// not an IP, and a host the name table does not know. An address the
    /// engine does not know yet counts: a workload may declare a machine
    /// it spawned before the machine boots.
    fn ips(&self, replicas: &[Replica]) -> (Vec<IpAddr>, Vec<String>) {
        let mut ips = Vec::new();
        let mut unknown = Vec::new();
        for replica in replicas {
            match self.ip_of(replica) {
                Some(ip) => ips.push(ip),
                None => unknown.push(replica.address().to_string()),
            }
        }
        (ips, unknown)
    }
}

/// The run's record of every shard declaration, around the fault engine.
///
/// One per iteration, published under [`SHARD_BOOK_KEY`]. Read it through
/// [`Shards`]; the runner and the simulator write it.
#[derive(Debug, Clone, Default)]
pub struct ShardBook(Arc<Mutex<Book>>);

impl ShardBook {
    /// A fresh book with no machine and no shard.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The book published in `state`, if any.
    #[must_use]
    pub fn of(state: &StateHandle) -> Option<Self> {
        state.get::<ShardBook>(SHARD_BOOK_KEY)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Book> {
        self.0.lock().expect("Mutex poisoned: prior task panicked")
    }

    /// Resolve replicas named by `host:port` through `names`, a table of
    /// the run's names: a host name it knows counts as its first address,
    /// read each time the engine judges.
    pub fn resolve_names(&self, names: ScriptedResolver) {
        self.lock().names = Some(names);
    }

    /// Add the machines of a group, with its fault configuration. Called
    /// again for machines a workload spawns into the group: a `Static`
    /// group's shard grows, and a `Dynamic` group's guard takes each
    /// machine no declaration named yet.
    pub(crate) fn add_group(&self, group: &str, ips: &[IpAddr], config: &GroupConfig) {
        let mut book = self.lock();
        let book = &mut *book;
        book.configs.insert(group.to_string(), config.clone());
        for ip in ips {
            book.engine.add_machine(*ip);
            if let Some(kinds) = &config.only {
                book.engine.limit(*ip, kinds);
            }
        }
        match config.faults {
            GroupFaults::Random => {}
            GroupFaults::Unprotected => book.unprotected.extend(ips),
            GroupFaults::Static(keep) => {
                let name = static_name(group);
                if let Some(shard) = book.shards.get_mut(&name) {
                    // The group grows: the new machines join with whole
                    // copies, and a copy a wipe erased stays erased.
                    for ip in ips {
                        shard.sets[0].push(Replica::from(*ip));
                        book.engine.add_member(&name, *ip);
                    }
                } else {
                    let members: Vec<Replica> = ips.iter().copied().map(Replica::from).collect();
                    book.engine
                        .declare(&name, Some(keep), ips.iter().copied(), None)
                        .expect("the rule is given");
                    book.group_shards.insert(name.clone());
                    book.shards.insert(
                        name,
                        ShardState {
                            keep,
                            sets: vec![members],
                        },
                    );
                }
            }
            GroupFaults::Dynamic => {
                let ips: Vec<IpAddr> = ips
                    .iter()
                    .copied()
                    .filter(|ip| !book.named.contains(ip))
                    .collect();
                if ips.is_empty() {
                    return;
                }
                let name = guard_name(group);
                let guard = book.guards.entry(group.to_string()).or_default();
                let fresh = guard.is_empty();
                guard.extend(ips.iter().copied());
                if fresh {
                    book.engine
                        .declare(&name, Some(Keep::All), ips.iter().copied(), None)
                        .expect("the rule is given");
                    book.group_shards.insert(name);
                } else {
                    for ip in ips {
                        book.engine.add_member(&name, ip);
                    }
                }
            }
        }
    }

    /// The machines whose group's `only` leaves out damage: no storage
    /// fault may touch their disks.
    pub(crate) fn immune(&self) -> BTreeSet<IpAddr> {
        let book = self.lock();
        book.engine
            .machines()
            .filter(|ip| !book.engine.allows_kind(*ip, Kind::Damage))
            .collect()
    }

    /// A workload spawned the machine `ip` into `group`: it joins with
    /// the group's fault configuration.
    pub(crate) fn spawned(&self, group: &str, ip: IpAddr) {
        let config = self.lock().configs.get(group).cloned().unwrap_or_default();
        self.add_group(group, &[ip], &config);
    }

    /// Whether `declaration` repeats the terms that its shard has now: the
    /// same sets, rule and way of repair. Code that restates its shards at
    /// each turn makes many of these. `false` while a wipe is decided: the
    /// call can cancel it, for a loss that no read showed yet.
    pub(crate) fn restates(&self, declaration: &Declaration) -> bool {
        let book = self.lock();
        let Declaration {
            name,
            keep,
            sets: Some(sets),
            repairs,
            ..
        } = declaration
        else {
            return false;
        };
        let wiping = |ip| book.engine.live(ip) == Live::Wiping;
        if book.engine.machines().any(wiping) {
            return false;
        }
        let sets: Vec<BTreeSet<IpAddr>> = (sets.iter())
            .map(|set| book.ips(set).0.into_iter().collect())
            .collect();
        // Nothing of a shard that nobody protects is ever judged.
        if book.is_unprotected(&sets.iter().flatten().copied().collect()) {
            return true;
        }
        book.engine.restates(name, *keep, &sets)
            && repairs.is_none_or(|repairs| repairs == book.engine.repairs(name))
    }

    /// Record one declaration of `declarer` at `at`.
    pub(crate) fn declare(&self, declarer: Option<IpAddr>, at: Duration, declaration: Declaration) {
        let mut book = self.lock();
        let book = &mut *book;
        book.counts.declarations += 1;
        // A call below the highest epoch the shard saw is a deposed
        // caller's: the newer call holds the truth, so the run drops it.
        let highest = book.epochs.get(&declaration.name).copied();
        let stale = declaration
            .epoch
            .zip(highest)
            .is_some_and(|(epoch, highest)| epoch < highest);
        book.events.push(ShardEvent {
            at,
            name: declaration.name.clone(),
            process: declarer.map(|ip| ip.to_string()),
            site: declaration.site,
            keep: declaration.keep,
            sets: declaration.sets.clone(),
            epoch: declaration.epoch,
            stale,
        });
        if stale {
            book.counts.stale += 1;
            tracing::debug!(shard = %declaration.name, epoch = ?declaration.epoch, ?highest, "shard: stale declaration dropped");
            crate::assert_reachable!("shard: a declaration below the highest epoch is dropped");
            return;
        }
        let Declaration {
            name,
            keep,
            sets,
            site,
            repairs,
            epoch,
        } = declaration;
        let report = book.reports.entry(name.clone()).or_default();
        report
            .declared_by
            .insert(declarer.map_or_else(|| "outside a process".to_string(), |ip| ip.to_string()));
        report.runs_declared_by_several = u64::from(report.declared_by.len() > 1);
        let Some(mut sets) = sets else {
            if let Some(epoch) = epoch {
                book.epochs.insert(name.clone(), epoch);
            }
            book.engine.gone(&name);
            book.shards.remove(&name);
            crate::assert_reachable!("shard: a shard is gone");
            return;
        };
        if sets.is_empty() {
            sets.push(Vec::new());
        }
        let mut unknown = Vec::new();
        let set_ips: Vec<BTreeSet<IpAddr>> = sets
            .iter()
            .map(|set| {
                let (ips, more) = book.ips(set);
                unknown.extend(more);
                ips.into_iter().collect()
            })
            .collect();
        // A member with no address leaves the shard with fewer copies than
        // the code declared, and the rule judged on the wrong set. The run
        // fails; the engine judges the rest of the set until it ends.
        if !unknown.is_empty() {
            book.counts.unresolved += 1;
            tracing::error!(shard = %name, site, ?unknown, "shard declared with a member that names no address");
            crate::assert_always!(false, "shard: a declared member names no address");
        }
        // A declaration that names a machine of a dynamic group lifts the
        // guard of that machine: the code gives its rules for it from now
        // on. The machines of the group that no declaration named yet keep
        // the guard, as the code may hold data there that it has not
        // declared. The guard lifts once the shard's own call is accepted.
        let named: BTreeSet<IpAddr> = set_ips.iter().flatten().copied().collect();
        let was_moving = book.shards.get(&name).is_some_and(ShardState::is_moving);
        // The engine may not know the rule: it does not judge a shard while
        // nobody protects its machines.
        let keep = keep.or_else(|| book.shards.get(&name).map(|shard| shard.keep));
        if !book.give_to_engine(&name, keep, &named, set_ips) {
            book.counts.no_rule += 1;
            tracing::error!(shard = %name, site, "shard declared with no rule: its first declaration must give `keep`");
            crate::assert_always!(
                false,
                format!(
                    "shard `{name}` declared with no rule at {site}: its first declaration must give `keep`"
                )
            );
            return;
        }
        // The epoch counts once the call is accepted: a call refused for
        // its missing rule must not hide the corrected call after it.
        if let Some(epoch) = epoch {
            book.epochs.insert(name.clone(), epoch);
        }
        book.lift_guards(&named);
        if let Some(repairs) = repairs {
            book.engine.set_repairs(&name, repairs);
        }
        let keep = keep.expect("the declaration was accepted, so the shard has a rule");
        let moving = sets.len() > 1;
        if moving && !was_moving {
            book.counts.moves_started += 1;
            crate::assert_reachable!("shard: a move starts");
        }
        if !moving && was_moving {
            book.counts.moves_done += 1;
            crate::assert_reachable!("shard: a move is done");
        }
        book.shards.insert(name, ShardState { keep, sets });
    }

    /// Judge `fault` with the one rule, with no count: for a judgement
    /// that decides no fault by itself (the weight of a sector).
    pub(crate) fn check(&self, fault: &Fault) -> Result<(), Refusal> {
        let book = self.lock();
        pure(|| book.engine.check(fault))
    }

    /// [`check`](Self::check) of the loss of each of `ids` on the copy of
    /// `shard` on `ip`: whether the rule allows each one.
    pub(crate) fn check_records(&self, ip: IpAddr, shard: &str, ids: &BTreeSet<u64>) -> bool {
        let book = self.lock();
        pure(|| book.engine.allows_records(ip, shard, ids.iter().copied()))
    }

    /// Judge `fault` with the one rule and count the answer. Read the state
    /// of the copies off the disks with [`refresh`](Self::refresh) first.
    pub(crate) fn judge(&self, fault: &Fault) -> Result<(), Refusal> {
        self.judge_by(fault, |engine| engine.check(fault))
    }

    /// Judge a disk error on `ip` at the price of the crash the code may
    /// answer it with ([`Engine::check_crash_error`]), and count the answer
    /// as a judgement of a reboot of `ip`.
    pub(crate) fn judge_crash_error(&self, ip: IpAddr) -> Result<(), Refusal> {
        self.judge_by(&Fault::Reboot(ip), |engine| engine.check_crash_error(ip))
    }

    fn judge_by(
        &self,
        fault: &Fault,
        check: impl FnOnce(&Engine) -> Result<(), Refusal>,
    ) -> Result<(), Refusal> {
        let mut book = self.lock();
        let book = &mut *book;
        let verdict = pure(|| check(&book.engine));
        let counts = match verdict {
            Ok(()) => &mut book.counts.allowed,
            Err(_) => &mut book.counts.refused,
        };
        *counts.entry(fault.kind()).or_default() += 1;
        match &verdict {
            Ok(()) => {
                let held: Vec<String> = match fault {
                    Fault::Damage(_, shard) => vec![shard.clone()],
                    _ => book
                        .engine
                        .shards()
                        .filter(|name| book.engine.holds(fault.machine(), name))
                        .map(str::to_string)
                        .collect(),
                };
                for name in held {
                    let report = book.reports.entry(name).or_default();
                    *report.admitted.entry(fault.kind()).or_default() += 1;
                }
            }
            Err(Refusal::Rule { shard, .. }) => {
                let report = book.reports.entry(shard.clone()).or_default();
                *report.waited.entry(fault.kind()).or_default() += 1;
            }
            Err(_) => {}
        }
        if let Err(refusal) = &verdict {
            tracing::debug!(%refusal, "fault engine: refused");
        }
        verdict
    }

    /// Judge `fault` and, when the rule allows it, apply it to the engine.
    pub(crate) fn admit(&self, fault: &Fault) -> Result<(), Refusal> {
        self.judge(fault)?;
        self.lock().engine.applied(fault);
        Ok(())
    }

    /// What `fault` would strike, when the rule allows it, with no count:
    /// for the weight of a choice (see [`Engine::aim`]).
    pub(crate) fn aim(&self, fault: &Fault) -> Result<Aim, Refusal> {
        let book = self.lock();
        pure(|| book.engine.aim(fault))
    }

    /// The sets a group of reboots can take below their rule for a while
    /// (see [`Engine::quorums`]).
    pub(crate) fn quorums(&self) -> Vec<Quorum> {
        let book = self.lock();
        pure(|| book.engine.quorums())
    }

    /// The engine admitted a disk error on `ip` at the price of the crash
    /// it may cause (see [`Engine::crash_paid`]).
    pub(crate) fn crash_paid(&self, ip: IpAddr) {
        self.lock().engine.crash_paid(ip);
    }

    /// Record a fault the code caused itself: counted, never refused.
    pub(crate) fn record(&self, fault: &Fault) {
        let mut book = self.lock();
        book.counts.recorded += 1;
        book.engine.record(fault);
    }

    /// The machine at `ip` went down with a time to come back, with no
    /// crash physics (a graceful exit, a kill that keeps the page cache, a
    /// restart in place): its copies stay whole.
    pub(crate) fn paused(&self, ip: IpAddr) {
        let mut book = self.lock();
        if book.engine.live(ip) == Live::Up {
            book.engine.crash_landed(ip);
        }
    }

    /// The kill that lands for a wipe decided for `ip` that a declaration
    /// cancelled: a crash, or a kill that keeps the page cache when a
    /// crash would tear a copy (see [`Engine::wipe_cancelled`]). `None`
    /// when no declaration cancelled it.
    pub(crate) fn cancelled_wipe(&self, ip: IpAddr) -> Option<crate::sim::ProcessKillKind> {
        let book = self.lock();
        book.engine.wipe_cancelled(ip).then(|| {
            if book.engine.live(ip) == Live::Crashing {
                crate::sim::ProcessKillKind::Crash
            } else {
                crate::sim::ProcessKillKind::KillKeepCache
            }
        })
    }

    /// A crash or a wipe decided for `ip` landed.
    pub(crate) fn crash_landed(&self, ip: IpAddr) {
        self.lock().engine.crash_landed(ip);
    }

    /// The machine at `ip` runs again.
    pub(crate) fn restarted(&self, ip: IpAddr) {
        self.lock().engine.restarted(ip);
    }

    /// Whether a crash of `ip` is decided and has not landed yet.
    pub(crate) fn crashing(&self, ip: IpAddr) -> bool {
        self.lock().engine.live(ip) == crate::engine::Live::Crashing
    }

    /// Whether the engine already holds `ip`'s copy of `shard` damaged.
    pub(crate) fn knows_damaged(&self, ip: IpAddr, shard: &str) -> bool {
        let book = self.lock();
        book.engine.holds(ip, shard) && book.engine.copy(ip, shard).damaged
    }

    /// Set what the disks show for every copy of the shards `names`
    /// (every shard for `None`): `read(ip)` answers the shards whose copy
    /// on `ip` shows damage, and those whose copy holds writes not synced.
    ///
    /// The disks are the truth: a copy that becomes dirty on a machine
    /// whose crash is decided counts as lost at once, as the crash will
    /// tear it. The simulator stops a machine from writing once its crash
    /// is decided (the kill lands one tick later), so this stays rare.
    pub(crate) fn refresh(
        &self,
        (names, only): (Option<&[String]>, Option<IpAddr>),
        read: &dyn Fn(IpAddr) -> CopyMarks,
    ) {
        // Which copies to read, under the lock; the disks are read with
        // the lock released, since `read` asks the book which shards a
        // disk holds whole.
        let held: Vec<(IpAddr, Vec<String>)> = {
            let book = self.lock();
            let names: Vec<String> = names.map_or_else(
                || book.engine.shards().map(str::to_string).collect(),
                <[String]>::to_vec,
            );
            book.engine
                .machines()
                .filter(|ip| only.is_none_or(|only| only == *ip))
                .map(|ip| {
                    let held: Vec<String> = names
                        .iter()
                        .filter(|name| book.engine.holds(ip, name))
                        .cloned()
                        .collect();
                    (ip, held)
                })
                .filter(|(_, held)| !held.is_empty())
                .collect()
        };
        let marks: Vec<(IpAddr, Vec<String>, CopyMarks)> = held
            .into_iter()
            .map(|(ip, held)| (ip, held, read(ip)))
            .collect();
        let mut book = self.lock();
        // The copies whose disk shows no key or claim of their shard,
        // judged once every disk of this read told whether the shard is
        // keyed: a later disk may be the first to show it.
        let mut unkeyed: Vec<(IpAddr, String)> = Vec::new();
        // The copies that the code itself holds with a part that never
        // landed come last. The disks are read before each fault is judged,
        // so a fault that this read is the first to show landed before the
        // code said so, and took its room first.
        let mut holed: Vec<(IpAddr, String, CopyRead)> = Vec::new();
        let shows = book.shows;
        for (ip, held, mut marks) in marks {
            match shows {
                Shows::Judged => book.engine.expect_damage(ip),
                Shows::Torn => book.engine.expect_torn(ip),
                Shows::Unjudged => {}
            }
            for name in held {
                let read = CopyRead {
                    damaged: marks.damaged.contains(&name),
                    ruined: marks.ruined.contains(&name),
                    dirty: marks.dirty.contains(&name),
                    records: marks.records.remove(&name).unwrap_or_default(),
                    holed: marks.holed.remove(&name).unwrap_or_default(),
                };
                let keyed = marks.keyed.contains(&name);
                if read.holed.is_empty() {
                    book.engine.copy_read(ip, &name, read);
                } else {
                    holed.push((ip, name.clone(), read));
                }
                if keyed {
                    book.engine.keyed(ip, &name);
                } else {
                    unkeyed.push((ip, name));
                }
            }
        }
        for (ip, name, read) in holed {
            book.engine.copy_read(ip, &name, read);
        }
        book.engine.expect_nothing();
        for (ip, name) in unkeyed {
            book.engine.unkeyed(ip, &name);
        }
    }

    /// Run `read`, whose reads of the disks show new damage from `shows`.
    pub(crate) fn reading(&self, shows: Shows, read: impl FnOnce()) {
        self.lock().shows = shows;
        read();
        self.lock().shows = Shows::Judged;
    }

    /// The records of `shard` to judge when a copy loses `span`
    /// ([`Engine::stakes_in`]).
    pub(crate) fn stakes_in(&self, shard: &str, span: &Span) -> BTreeSet<u64> {
        self.lock().engine.stakes_in(shard, span)
    }

    /// Whether the code of `name` repairs damage in its copies
    /// ([`Engine::repairs`]).
    pub(crate) fn repairs(&self, name: &str) -> bool {
        self.lock().engine.repairs(name)
    }

    /// Whether the engine knows the machine at `ip` up.
    pub(crate) fn is_up(&self, ip: IpAddr) -> bool {
        self.lock().engine.live(ip) == Live::Up
    }

    /// Whether the group of `ip` allows faults of `kind`.
    pub(crate) fn allows_kind(&self, ip: IpAddr, kind: Kind) -> bool {
        self.lock().engine.allows_kind(ip, kind)
    }

    /// The copies `name` can still lose.
    pub(crate) fn slack(&self, name: &str) -> Option<usize> {
        self.lock().engine.slack(name)
    }

    /// The machines whose copy of `name` is lost.
    pub(crate) fn lost(&self, name: &str) -> BTreeSet<IpAddr> {
        self.lock().engine.lost_copies(name)
    }

    /// The shards that `ip` holds a copy of.
    pub(crate) fn shards_of(&self, ip: IpAddr) -> Vec<String> {
        let book = self.lock();
        book.engine
            .shards()
            .filter(|name| book.engine.holds(ip, name))
            .map(str::to_string)
            .collect()
    }

    /// Whether `ip` holds a copy of `name`.
    pub(crate) fn holds(&self, ip: IpAddr, name: &str) -> bool {
        self.lock().engine.holds(ip, name)
    }

    /// The guard that a `Dynamic` group holds on `ip`, while no declaration
    /// named it.
    pub(crate) fn guard_of(&self, ip: IpAddr) -> Option<String> {
        self.lock()
            .guards
            .iter()
            .find(|(_, ips)| ips.contains(&ip))
            .map(|(group, _)| guard_name(group))
    }

    /// Use `world` to read the disks when a view asks for a fresh answer.
    pub(crate) fn set_world(&self, world: WeakSimWorld) {
        self.lock().world = Some(world);
    }

    /// Whether the disks should be read again at `now` for the rule check:
    /// at most once every 100 ms of simulated time. Notes the read.
    pub(crate) fn read_due(&self, now: Duration) -> bool {
        let mut book = self.lock();
        let due = book
            .last_read
            .is_none_or(|last| now.saturating_sub(last) >= Duration::from_millis(100));
        if due {
            book.last_read = Some(now);
        }
        due
    }

    /// One step of the run at `now`: count the time since the last step at
    /// each shard's room, and answer the sets below their rule that no fault
    /// of the code explains: `(shard, set, keeps, of, needs)`. Only a fault
    /// the engine never judged (damage placed past the rule, a world
    /// injection) can put a shard there.
    pub(crate) fn tick(&self, now: Duration) -> Vec<(String, usize, usize, usize, usize)> {
        let mut book = self.lock();
        let book = &mut *book;
        let elapsed = book
            .last_tick
            .map_or(Duration::ZERO, |last| now.saturating_sub(last));
        book.last_tick = Some(now);
        // The time since the last tick goes to the room each shard had
        // during it.
        for (name, room) in &book.rooms {
            book.reports.entry(name.clone()).or_default().room[(*room).min(2)] += elapsed;
        }
        let version = book.engine.version();
        if book.rooms_version == Some(version) {
            return book.breaches.clone();
        }
        book.rooms = book
            .engine
            .shards()
            .filter_map(|name| {
                book.engine
                    .slack(name)
                    .map(|slack| (name.to_string(), slack))
            })
            .collect();
        if book.rooms.values().any(|room| *room == 0) {
            crate::assert_reachable!("shard: a shard spends time with no room left");
        }
        book.breaches = pure(|| book.engine.unexplained_breaches());
        book.rooms_version = Some(book.engine.version());
        book.breaches.clone()
    }

    /// The machine at `ip` is retired: it leaves the shards its group
    /// makes (a `Static` group's shard, a `Dynamic` group's guard), so the
    /// group shrinks, and it is down for good. Read the disks first
    /// (`SimWorld::retired_in_shards`): the loss is judged against what is
    /// left now.
    pub(crate) fn retired(&self, ip: IpAddr) {
        let mut book = self.lock();
        let book = &mut *book;
        let left: Vec<String> = book
            .group_shards
            .iter()
            .filter(|name| book.engine.holds(ip, name))
            .cloned()
            .collect();
        for name in left {
            book.engine.remove_member(&name, ip);
            if let Some(shard) = book.shards.get_mut(&name) {
                for set in &mut shard.sets {
                    set.retain(|replica| replica_ip(replica) != Some(ip));
                }
            }
        }
        for guard in book.guards.values_mut() {
            guard.remove(&ip);
        }
        book.counts.recorded += 1;
        book.engine.record(&Fault::Stop(ip));
    }

    /// The sets below their rule now, whatever the cause:
    /// `(shard, set, keeps, of, needs)`.
    pub(crate) fn below_rule(&self) -> Vec<(String, usize, usize, usize, usize)> {
        let book = self.lock();
        pure(|| book.engine.below_rule())
    }

    /// Whether every set below its rule only waits for the first records of
    /// new copies ([`Engine::only_unborn_below_rule`](crate::engine::Engine)).
    pub(crate) fn only_unborn_below_rule(&self) -> bool {
        let book = self.lock();
        pure(|| book.engine.only_unborn_below_rule())
    }

    /// Each shard's run so far, by name.
    pub(crate) fn reports(&self) -> BTreeMap<String, ShardReport> {
        self.lock().reports.clone()
    }
}

/// The run's shards, read-only: what the code declared, what the engine
/// did, and the copies each shard can still lose.
#[derive(Debug, Clone)]
pub struct Shards {
    book: ShardBook,
}

impl Shards {
    pub(crate) fn new(book: ShardBook) -> Self {
        Self { book }
    }

    /// The shard `name` as the book holds it now, if it is declared.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<ShardState> {
        self.book.lock().shards.get(name).cloned()
    }

    /// The names of every shard declared now, sorted (a `Static` group is
    /// the shard `group <name>`).
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.book.lock().shards.keys().cloned().collect()
    }

    /// Every declaration of the run, oldest first.
    #[must_use]
    pub fn events(&self) -> Vec<ShardEvent> {
        self.book.lock().events.clone()
    }

    /// What the book and the engine did so far.
    #[must_use]
    pub fn counts(&self) -> ShardCounts {
        self.book.lock().counts.clone()
    }

    /// The copies the shard `name` can still lose now: over its sets, the
    /// least count of clean copies above what its rule needs. `None` for a
    /// shard that is not declared, or only on machines of
    /// [`GroupFaults::Unprotected`] groups.
    ///
    /// The copies are read off the disks first, so damage and repairs since
    /// the engine last judged a fault count.
    #[must_use]
    pub fn slack(&self, name: &str) -> Option<usize> {
        self.refresh(Some(&[name.to_string()]));
        self.book.slack(name)
    }

    /// The machines of the shard `name`, in any of its sets, whose copy is
    /// lost now: down for good, wiped and not refilled, or damaged. Empty
    /// for a shard that is not declared, or only on machines of
    /// [`GroupFaults::Unprotected`] groups. Like [`slack`](Self::slack), it
    /// reads the copies off the disks first. A workload uses it to give the
    /// code only what the code can heal from, such as a replica to add that
    /// holds no damage it cannot know of.
    #[must_use]
    pub fn lost(&self, name: &str) -> BTreeSet<IpAddr> {
        self.refresh(Some(&[name.to_string()]));
        self.book.lost(name)
    }

    /// The sets that keep fewer clean copies than their rule needs now,
    /// whatever the cause. The copies are read off the disks first.
    ///
    /// The run asserts at its end, and at the end of each quiet gap between two
    /// windows of faults, that there is none ("fault engine: every shard is
    /// back within its rule after the faults stop"). The code can put a shard
    /// here with no new fault: a call that asks for more copies counts the
    /// damage that the old rule had room for. So a workload that waits for a
    /// healthy system waits until this is empty. The list is true for this
    /// moment only: the code must stay within its rules until the run ends.
    ///
    /// The read can change what a decided fault does, as the read of
    /// [`slack`](Self::slack) can: a wipe of a copy that a shard turns out to
    /// need lands as a crash.
    #[must_use]
    pub fn below_rule(&self) -> Vec<BelowRule> {
        self.refresh(None);
        self.book
            .below_rule()
            .into_iter()
            .map(BelowRule::of_engine)
            .collect()
    }

    /// Reads the copies of `names` off the disks (every shard for `None`).
    fn refresh(&self, names: Option<&[String]>) {
        let world = self
            .book
            .lock()
            .world
            .as_ref()
            .and_then(|world| world.upgrade().ok());
        if let Some(world) = world {
            world.refresh_shard_copies(names);
        }
    }

    /// Each shard's run so far: the time at each room, and the faults
    /// admitted and the faults that waited, by kind.
    #[must_use]
    pub fn reports(&self) -> BTreeMap<String, ShardReport> {
        self.book.reports()
    }

    /// [`ShardBook::resolve_names`] on the run's book.
    pub fn resolve_names(&self, names: ScriptedResolver) {
        self.book.resolve_names(names);
    }
}

/// The simulator's [`Sink`]: records every declaration in the run's book.
pub(crate) struct ShardSink {
    book: ShardBook,
    world: WeakSimWorld,
}

impl ShardSink {
    pub(crate) fn new(book: ShardBook, world: WeakSimWorld) -> Self {
        Self { book, world }
    }
}

impl Sink for ShardSink {
    fn declare(&self, declaration: Declaration) {
        let world = self.world.upgrade();
        let at = world
            .as_ref()
            .map_or(Duration::ZERO, crate::sim::SimWorld::current_time);
        // The engine judges what the declaration changes from the disks as
        // they are now, not as its last read left them. A declaration that
        // changes nothing needs no read: the engine reads the disks before
        // each fault that it judges or records, and every 100 ms.
        let read = |world: &crate::sim::SimWorld, name: &String| {
            world.refresh_shard_copies(Some(std::slice::from_ref(name)));
        };
        let restates = self.book.restates(&declaration);
        if let Ok(world) = &world
            && !restates
        {
            read(world, &declaration.name);
        }
        let declarer = crate::executor::current_owner();
        tracing::debug!(
            shard = %declaration.name,
            site = declaration.site,
            process = ?declarer,
            sets = declaration.sets.as_ref().map_or(0, Vec::len),
            epoch = ?declaration.epoch,
            "shard declared"
        );
        let name = declaration.name.clone();
        let declare = || self.book.declare(declarer, at, declaration);
        match &world {
            Ok(world) => world.declare_in_families(&name, declare),
            Err(_) => declare(),
        }
        // A first call counts each listed machine whole, as no disk was
        // read for the shard yet: read them now, so a copy that holds no
        // record of a keyed shard counts empty before any fault is judged
        // or lands ([`Engine::unkeyed`]).
        if let Ok(world) = &world
            && !restates
        {
            read(world, &name);
        }
    }
}

impl crate::sim::SimWorld {
    /// Install a fresh shard book for a hand-driven world (no
    /// [`SimulationBuilder`](crate::SimulationBuilder) run): `shard!` calls
    /// on this thread land in it, and this world's faults ask its engine.
    /// `machines` are the IPs the engine may choose faults for. Returns the
    /// read-only view. The runner does this for every iteration on its own;
    /// remove the sink with [`moonpool_buggify::shard::clear_sink`] when
    /// done.
    #[must_use = "the view reads the book"]
    pub fn install_shard_book(&self, machines: &[IpAddr]) -> Shards {
        let book = ShardBook::new();
        book.add_group(
            "hand-driven",
            machines,
            &GroupConfig {
                faults: GroupFaults::Random,
                only: None,
            },
        );
        self.set_shard_book(Some(book.clone()));
        moonpool_buggify::shard::set_sink(Box::new(ShardSink::new(book.clone(), self.downgrade())));
        Shards::new(book)
    }
}

/// Run `gate` and assert it drew no randomness.
pub(crate) fn pure<T>(gate: impl FnOnce() -> T) -> T {
    let before = crate::sim::rng_call_count();
    let out = gate();
    crate::assert_always!(
        crate::sim::rng_call_count() == before,
        "fault engine: draws no randomness"
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([10, 0, 1, last])
    }

    fn declaration(
        name: &str,
        keep: Option<Keep>,
        members: &[u8],
        next: Option<&[u8]>,
    ) -> Declaration {
        let replicas = |set: &[u8]| set.iter().map(|last| Replica::from(ip(*last))).collect();
        Declaration {
            name: name.to_string(),
            keep,
            sets: Some(
                std::iter::once(replicas(members))
                    .chain(next.map(replicas))
                    .collect(),
            ),
            epoch: None,
            site: "test",
            repairs: None,
        }
    }

    fn gone(name: &str) -> Declaration {
        Declaration {
            name: name.to_string(),
            keep: None,
            sets: None,
            epoch: None,
            site: "test",
            repairs: None,
        }
    }

    fn book(machines: u8, faults: GroupFaults) -> ShardBook {
        let book = ShardBook::new();
        let ips: Vec<IpAddr> = (1..=machines).map(ip).collect();
        book.add_group("nodes", &ips, &GroupConfig { faults, only: None });
        book
    }

    /// The step check keeps its answer while the engine does not change, so
    /// a loss of records alone, with no whole copy lost, must count as a
    /// change, and so must their repair.
    #[test]
    fn the_step_check_sees_records_lost_and_repaired() {
        let book = book(3, GroupFaults::Dynamic);
        book.declare(
            None,
            Duration::ZERO,
            declaration("s", Some(Keep::Majority), &[1, 2, 3], None),
        );
        let shows = |damaged: &'static [u64]| {
            move |_: IpAddr| {
                let mut marks = CopyMarks::default();
                marks.keyed.insert("s".to_string());
                if !damaged.is_empty() {
                    marks.records.insert(
                        "s".to_string(),
                        crate::engine::Records {
                            damaged: damaged.iter().copied().collect(),
                            dirty: BTreeSet::new(),
                            ..crate::engine::Records::default()
                        },
                    );
                }
                marks
            }
        };
        let mut now = 0;
        let mut step = |damaged| {
            now += 1;
            book.refresh((None, None), &shows(damaged));
            book.tick(Duration::from_millis(now))
        };
        assert_eq!(step(&[]), Vec::new(), "every record is whole");
        assert_eq!(
            step(&[1]),
            vec![("s".to_string(), 0, 0, 3, 2)],
            "no copy keeps record 1, and no fault was judged"
        );
        assert_eq!(step(&[]), Vec::new(), "record 1 is written again");
    }

    #[test]
    fn a_new_call_overwrites_and_the_rule_is_remembered() {
        let book = book(4, GroupFaults::Dynamic);
        book.declare(
            None,
            Duration::ZERO,
            declaration("s", Some(Keep::Majority), &[1, 2, 3], None),
        );
        book.declare(
            None,
            Duration::ZERO,
            declaration("s", None, &[2, 3, 4], None),
        );
        let shards = Shards::new(book.clone());
        let state = shards.get("s").expect("declared");
        assert_eq!(state.keep, Keep::Majority, "the rule is remembered");
        assert_eq!(state.members().len(), 3);
        assert!(
            book.judge(&Fault::Wipe(ip(1))).is_ok(),
            "1 left the shard: a spare"
        );
        assert!(book.admit(&Fault::Wipe(ip(2))).is_ok());
        assert!(
            book.judge(&Fault::Wipe(ip(3))).is_err(),
            "the overwrite counts"
        );
    }

    fn at_epoch(mut declaration: Declaration, epoch: u128) -> Declaration {
        declaration.epoch = Some(epoch);
        declaration
    }

    #[test]
    fn a_call_below_the_highest_epoch_is_dropped() {
        let book = book(6, GroupFaults::Dynamic);
        let keep = Some(Keep::Majority);
        book.declare(
            None,
            Duration::ZERO,
            at_epoch(declaration("s", keep, &[1, 2, 3], None), 5),
        );
        // A deposed caller of epoch 4 brings back an old set: dropped.
        book.declare(
            None,
            Duration::ZERO,
            at_epoch(declaration("s", None, &[4, 5, 6], None), 4),
        );
        let shards = Shards::new(book.clone());
        let first = declaration("s", None, &[1, 2, 3], None).sets.expect("sets");
        assert_eq!(shards.get("s").map(|s| s.sets), Some(first));
        assert!(
            book.judge(&Fault::Wipe(ip(6))).is_err(),
            "a dropped call lifts no guard: 6 may still hold data"
        );
        // The same epoch overwrites, and so does a call with no epoch.
        book.declare(
            None,
            Duration::ZERO,
            at_epoch(declaration("s", None, &[2, 3, 4], None), 5),
        );
        assert_eq!(shards.get("s").map(|s| s.members().len()), Some(3));
        assert!(
            book.judge(&Fault::Wipe(ip(1))).is_ok(),
            "the call of epoch 5 counts"
        );
        book.declare(
            None,
            Duration::ZERO,
            declaration("s", None, &[1, 2, 3], None),
        );
        assert!(
            book.judge(&Fault::Wipe(ip(4))).is_ok(),
            "a call with no epoch overwrites"
        );
        // A gone of epoch 7, then a late call of epoch 6: the shard stays
        // gone.
        let mut gone7 = gone("s");
        gone7.epoch = Some(7);
        book.declare(None, Duration::ZERO, gone7);
        book.declare(
            None,
            Duration::ZERO,
            at_epoch(declaration("s", None, &[1, 2, 3], None), 6),
        );
        assert!(
            shards.get("s").is_none(),
            "a stale call does not bring the shard back"
        );
        let events = shards.events();
        assert_eq!(events.iter().filter(|e| e.stale).count(), 2);
        assert_eq!(shards.counts().stale, 2);
        assert_eq!(shards.counts().declarations, 6);
    }

    #[test]
    fn a_call_refused_for_no_rule_sets_no_epoch() {
        let book = book(3, GroupFaults::Dynamic);
        book.declare(
            None,
            Duration::ZERO,
            at_epoch(declaration("s", None, &[1, 2, 3], None), 5),
        );
        book.declare(
            None,
            Duration::ZERO,
            at_epoch(declaration("s", Some(Keep::Majority), &[1, 2, 3], None), 4),
        );
        let shards = Shards::new(book);
        assert_eq!(shards.counts().no_rule, 1);
        assert_eq!(shards.counts().stale, 0, "the refused call set no epoch");
        assert!(shards.get("s").is_some(), "the corrected call is declared");
    }

    #[test]
    fn every_set_of_a_list_keeps_its_copies() {
        let book = book(7, GroupFaults::Dynamic);
        let mut three = declaration("s", Some(Keep::Majority), &[1, 2, 3], Some(&[3, 4, 5]));
        three.sets.as_mut().expect("sets").push(
            [5, 6, 7]
                .iter()
                .map(|last| Replica::from(ip(*last)))
                .collect(),
        );
        book.declare(None, Duration::ZERO, three);
        let shards = Shards::new(book.clone());
        assert!(shards.get("s").is_some_and(|s| s.is_moving()));
        assert_eq!(shards.get("s").map(|s| s.replicas().len()), Some(7));
        assert!(
            book.admit(&Fault::Wipe(ip(6))).is_ok(),
            "set 2 keeps 2 of 3"
        );
        assert!(
            matches!(
                book.judge(&Fault::Wipe(ip(7))),
                Err(Refusal::Rule { set: 2, .. })
            ),
            "set 2 would keep 1 of 3"
        );
        assert_eq!(shards.counts().moves_started, 1);
        book.declare(
            None,
            Duration::ZERO,
            declaration("s", None, &[5, 6, 7], None),
        );
        assert_eq!(shards.counts().moves_done, 1);
    }

    #[test]
    fn a_wiped_machine_a_first_call_lists_counts_empty_once_a_disk_shows_keys() {
        let book = book(4, GroupFaults::Dynamic);
        // Other shards lift the guard of every machine; `u` then lets 1
        // and 2 go.
        book.declare(
            None,
            Duration::ZERO,
            declaration("t", Some(Keep::Majority), &[3, 4], None),
        );
        book.declare(
            None,
            Duration::ZERO,
            declaration("u", Some(Keep::Majority), &[1, 2], None),
        );
        book.declare(None, Duration::ZERO, gone("u"));
        // Machine 1 is wiped while it holds no copy, and machine 2 has a
        // wipe decided that has not landed yet.
        assert!(book.admit(&Fault::Wipe(ip(1))).is_ok(), "1 is a spare");
        book.crash_landed(ip(1));
        book.restarted(ip(1));
        assert!(book.admit(&Fault::Wipe(ip(2))).is_ok(), "2 is a spare");
        // The first call to `s` lists the wiped machine: no disk showed yet
        // that the code names the records of `s`, so it counts whole, and
        // the set keeps 2 of 3 with the decided wipe.
        book.declare(
            None,
            Duration::ZERO,
            declaration("s", Some(Keep::Majority), &[1, 2, 3], None),
        );
        assert!(book.cancelled_wipe(ip(2)).is_none());
        // The disks are read in the order of the machines: machine 1 shows
        // no key of `s` before machine 3 shows the first one.
        let keyed = |ip_: IpAddr| CopyMarks {
            keyed: if ip_ == ip(3) {
                BTreeSet::from(["s".to_string()])
            } else {
                BTreeSet::new()
            },
            ..CopyMarks::default()
        };
        book.refresh((None, None), &keyed);
        let lost = book.lost("s");
        assert!(lost.contains(&ip(1)), "the wiped copy holds nothing");
        assert!(
            book.cancelled_wipe(ip(2)).is_some(),
            "the wipe of 2 would leave one copy of three"
        );
        assert!(
            !book.lost("t").contains(&ip(3)),
            "a shard no disk shows keyed keeps the copies its calls name"
        );
    }

    #[test]
    fn a_declaration_with_no_rule_for_a_new_shard_is_counted() {
        let book = book(3, GroupFaults::Dynamic);
        book.declare(
            None,
            Duration::ZERO,
            declaration("s", None, &[1, 2, 3], None),
        );
        assert_eq!(Shards::new(book).counts().no_rule, 1);
    }

    #[test]
    fn a_dynamic_group_guards_each_machine_until_a_declaration_names_it() {
        let book = book(3, GroupFaults::Dynamic);
        assert!(book.judge(&Fault::Wipe(ip(1))).is_err(), "guarded");
        assert!(
            book.judge(&Fault::Reboot(ip(1))).is_ok(),
            "a reboot is a pause"
        );
        book.declare(
            None,
            Duration::ZERO,
            declaration("s", Some(Keep::Majority), &[1, 2], None),
        );
        assert!(
            book.judge(&Fault::Wipe(ip(3))).is_err(),
            "no declaration named 3 yet: it keeps its guard"
        );
        assert!(
            book.judge(&Fault::Wipe(ip(1))).is_err(),
            "a majority of two keeps both"
        );
        book.declare(
            None,
            Duration::ZERO,
            declaration("t", Some(Keep::Majority), &[3], None),
        );
        book.declare(None, Duration::ZERO, gone("t"));
        assert!(
            book.judge(&Fault::Wipe(ip(3))).is_ok(),
            "a machine a call left out of every shard takes any fault"
        );
        book.spawned("nodes", ip(4));
        assert!(
            book.judge(&Fault::Wipe(ip(4))).is_err(),
            "a machine spawned after a declaration keeps the guard too"
        );
        // A machine declared before it boots holds no guard once it does.
        book.declare(
            None,
            Duration::ZERO,
            declaration("v", Some(Keep::Majority), &[3, 5], None),
        );
        book.declare(None, Duration::ZERO, gone("v"));
        book.spawned("nodes", ip(5));
        assert!(
            book.judge(&Fault::Wipe(ip(5))).is_ok(),
            "a call named 5 before it booted"
        );
        assert_eq!(Shards::new(book).counts().unresolved, 0);
    }

    #[test]
    fn a_member_that_names_no_address_is_counted() {
        let book = book(3, GroupFaults::Dynamic);
        book.declare(
            None,
            Duration::ZERO,
            declaration("s", Some(Keep::Majority), &[1, 2], None),
        );
        let mut named = declaration("t", Some(Keep::Majority), &[1, 2], None);
        named
            .sets
            .as_mut()
            .expect("a shard with sets")
            .push(vec![Replica::from(ip(1)), Replica::new("nowhere:4500")]);
        book.declare(None, Duration::ZERO, named);
        assert_eq!(
            Shards::new(book).counts().unresolved,
            1,
            "a host the name table does not know names no address"
        );
    }

    #[test]
    fn the_report_names_each_process_that_declared_a_shard() {
        let book = book(3, GroupFaults::Dynamic);
        for declarer in [ip(1), ip(2), ip(1)] {
            book.declare(
                Some(declarer),
                Duration::ZERO,
                declaration("s", Some(Keep::Majority), &[1, 2, 3], None),
            );
        }
        let reports = Shards::new(book).reports();
        let by = &reports.get("s").expect("declared").declared_by;
        assert_eq!(
            by,
            &BTreeSet::from([ip(1).to_string(), ip(2).to_string()]),
            "two processes declared `s`"
        );
        assert_eq!(reports["s"].runs_declared_by_several, 1);
    }

    #[test]
    fn a_static_group_is_one_shard_from_time_zero() {
        let book = book(3, GroupFaults::Static(Keep::Majority));
        assert!(book.admit(&Fault::Wipe(ip(1))).is_ok());
        assert!(book.judge(&Fault::Wipe(ip(2))).is_err());
        assert_eq!(Shards::new(book).slack("group nodes"), Some(0));
    }

    #[test]
    fn a_random_group_takes_any_fault() {
        let book = book(3, GroupFaults::Random);
        for last in 1..=3 {
            assert!(book.admit(&Fault::Wipe(ip(last))).is_ok());
        }
    }

    #[test]
    fn a_shard_of_an_unprotected_group_is_recorded_and_not_judged() {
        let book = book(3, GroupFaults::Unprotected);
        let shards = Shards::new(book.clone());
        let declare = |members: &[u8], next: Option<&[u8]>, keep: Option<Keep>| {
            book.declare(None, Duration::ZERO, declaration("s", keep, members, next));
        };
        declare(&[1, 2], None, Some(Keep::All));
        declare(&[1, 2], Some(&[2, 3]), None);
        assert_eq!(shards.counts().moves_started, 1);
        assert_eq!(
            shards.slack("s"),
            None,
            "the engine does not know the shard"
        );
        for last in 1..=3 {
            assert!(book.admit(&Fault::Stop(ip(last))).is_ok());
        }
        assert_eq!(shards.counts().refused_total(), 0);
        assert_eq!(book.tick(Duration::from_secs(1)), []);
    }

    #[test]
    fn one_machine_that_is_protected_protects_its_whole_shard() {
        let book = book(2, GroupFaults::Unprotected);
        let dynamic = GroupConfig {
            faults: GroupFaults::Dynamic,
            only: None,
        };
        book.add_group("others", &[ip(3)], &dynamic);
        let declare = |members: &[u8], keep: Option<Keep>| {
            book.declare(None, Duration::ZERO, declaration("s", keep, members, None));
        };
        declare(&[1, 2], Some(Keep::All));
        assert!(book.judge(&Fault::Wipe(ip(1))).is_ok());
        // The rule of the first call holds from now on.
        declare(&[1, 3], None);
        assert!(book.judge(&Fault::Wipe(ip(1))).is_err());
        declare(&[1, 2], None);
        assert!(book.judge(&Fault::Wipe(ip(1))).is_ok());
    }

    #[test]
    fn only_limits_the_kinds_of_a_group() {
        let book = ShardBook::new();
        book.add_group(
            "matchmakers",
            &[ip(1)],
            &GroupConfig {
                faults: GroupFaults::Random,
                only: Some(vec![Kind::Reboot]),
            },
        );
        assert!(book.judge(&Fault::Reboot(ip(1))).is_ok());
        assert!(book.judge(&Fault::Wipe(ip(1))).is_err());
    }

    #[test]
    fn gone_frees_the_machines_and_a_move_counts_both_sets() {
        let book = book(4, GroupFaults::Dynamic);
        book.declare(
            None,
            Duration::ZERO,
            declaration("s", Some(Keep::AllBut(1)), &[1, 2, 3], Some(&[2, 3, 4])),
        );
        assert_eq!(Shards::new(book.clone()).counts().moves_started, 1);
        assert!(book.admit(&Fault::Wipe(ip(1))).is_ok());
        assert!(
            book.judge(&Fault::Wipe(ip(4))).is_ok(),
            "the next set can lose one"
        );
        assert!(book.judge(&Fault::Wipe(ip(2))).is_err());
        book.declare(
            None,
            Duration::ZERO,
            Declaration {
                name: "s".to_string(),
                keep: None,
                sets: None,
                epoch: None,
                site: "test",
                repairs: None,
            },
        );
        assert!(
            book.judge(&Fault::Wipe(ip(2))).is_ok(),
            "gone: nothing protects it"
        );
    }

    #[test]
    fn a_replica_address_may_carry_a_port() {
        assert_eq!(replica_ip(&Replica::new("10.0.1.1:4500")), Some(ip(1)));
        assert_eq!(replica_ip(&Replica::new("10.0.1.1")), Some(ip(1)));
        assert_eq!(replica_ip(&Replica::new("node-1:4500")), None);
    }
}

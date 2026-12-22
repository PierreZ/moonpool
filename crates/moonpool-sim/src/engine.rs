//! The fault engine: one rule decides every reboot, wipe and storage fault.
//!
//! This is the pure part of the engine. It has no clock, no executor and no
//! disk: the caller tells it what happens (a shard is declared, a crash
//! lands, a disk shows damage or a repair), and the engine answers which
//! faults are allowed now. It draws no random number of its own: to choose,
//! the caller gives the draw, so one seed gives one run.
//!
//! # The model
//!
//! A **machine** is one simulated process, named by its IP. A **shard** is a
//! named piece of data that a set of machines holds, with one [`Keep`] rule:
//! the copies it must keep. During a move a shard has more than one set
//! (`members` and `next`, or any list of sets), and each must keep its
//! copies.
//!
//! A **copy** is what one machine holds for one shard. A copy is lost when:
//!
//! - its machine is down with no time to come back ([`Fault::Stop`]), until
//!   an explicit restart;
//! - it is empty after a wipe: for a shard whose records the code names
//!   (`record!`, `record::claim`), until a keyed byte or a claimed file of
//!   the shard is on its disk again ([`Engine::keyed`]), and a listed
//!   copy whose disk shows none once the shard is keyed holds nothing
//!   ([`Engine::unkeyed`]); for another shard,
//!   until a later declaration adds the machine back (one that follows a
//!   declaration without it), and a declaration that lists it again, as
//!   the last one did, refills nothing;
//! - it is damaged, until the disk shows the repair ([`Engine::repaired`]);
//!   a copy the code has nothing to rebuild from ([`Engine::set_ruined`])
//!   cannot heal on its own, and the faults that turn damage into a loss
//!   are judged without it;
//! - its machine has a wipe that is decided and has not landed yet;
//!   a declaration that needs the copy cancels a wipe the engine admitted
//!   ([`Engine::declare`]), so it lands as a crash;
//! - its machine has a crash that is decided and has not landed yet, and
//!   the copy holds writes that are not synced ([`Engine::set_dirty`]): the
//!   crash may tear them. The caller must not let a machine write once its
//!   crash is decided: a write then is the code's own act, which the engine
//!   counts but never judged.
//!
//! A machine that is down with a time to come back keeps its copies: a
//! reboot is a pause, not a loss. The damage a crash left shows on the disk
//! when it lands ([`Engine::damaged`]).
//!
//! # The one rule
//!
//! After a fault, every set of every shard still keeps the copies that its
//! rule needs. A fault that does not lower the count of a set costs that
//! set nothing, so faults pile up for free on a copy that is already lost,
//! and the engine waits for a repair before it takes more. A fault that the
//! code causes itself is recorded ([`Engine::record`]), not judged.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::IpAddr;

pub use moonpool_buggify::shard::Keep;

/// A kind of fault the engine decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// The machine crashes and comes back after a delay.
    Reboot,
    /// The machine goes down with no time to come back.
    Stop,
    /// The machine crashes, loses every file, and comes back empty.
    Wipe,
    /// One copy on the machine is damaged on its disk.
    Damage,
}

impl Kind {
    /// Every kind, in a stable order.
    pub const ALL: [Self; 4] = [Self::Reboot, Self::Stop, Self::Wipe, Self::Damage];
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Reboot => "reboot",
            Self::Stop => "stop",
            Self::Wipe => "wipe",
            Self::Damage => "damage",
        })
    }
}

/// One fault on one machine.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Fault {
    /// Crash the machine; it comes back after a delay.
    Reboot(IpAddr),
    /// Take the machine down with no time to come back.
    Stop(IpAddr),
    /// Crash the machine and erase every file on it.
    Wipe(IpAddr),
    /// Damage the copy of the named shard on the machine.
    Damage(IpAddr, String),
    /// Damage one record of the named shard on the machine: the rest of
    /// the copy stays whole.
    Record(IpAddr, String, u64),
}

impl Fault {
    /// The machine the fault lands on.
    #[must_use]
    pub fn machine(&self) -> IpAddr {
        match self {
            Self::Reboot(ip)
            | Self::Stop(ip)
            | Self::Wipe(ip)
            | Self::Damage(ip, _)
            | Self::Record(ip, ..) => *ip,
        }
    }

    /// The kind of the fault.
    #[must_use]
    pub fn kind(&self) -> Kind {
        match self {
            Self::Reboot(_) => Kind::Reboot,
            Self::Stop(_) => Kind::Stop,
            Self::Wipe(_) => Kind::Wipe,
            Self::Damage(..) | Self::Record(..) => Kind::Damage,
        }
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Damage(ip, shard) => write!(f, "damage of `{shard}` on {ip}"),
            Self::Record(ip, shard, id) => write!(f, "damage of record {id} of `{shard}` on {ip}"),
            other => write!(f, "{} of {}", other.kind(), other.machine()),
        }
    }
}

/// Why the engine refuses a fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The machine's group does not allow this kind of fault.
    Kind {
        /// The refused fault.
        fault: Fault,
    },
    /// A reboot or a wipe of a machine that is not up, or a stop of one
    /// already stopped or being wiped.
    NotUp {
        /// The refused fault.
        fault: Fault,
    },
    /// The fault would break the rule of a shard.
    Rule {
        /// The refused fault.
        fault: Fault,
        /// The shard whose rule would break.
        shard: String,
        /// The set that would break: 0 for the members, 1 for the `next`
        /// set of a move, and so on in the order of the declaration.
        set: usize,
        /// The clean copies the set would keep.
        keeps: usize,
        /// The members of the set.
        of: usize,
        /// The clean copies the rule needs.
        needs: usize,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kind { fault } => {
                write!(
                    f,
                    "{fault} refused: its group does not allow a {}",
                    fault.kind()
                )
            }
            Self::NotUp { fault } => write!(f, "{fault} refused: the machine is not up"),
            Self::Rule {
                fault,
                shard,
                set,
                keeps,
                of,
                needs,
            } => {
                let copies = if *keeps == 1 { "copy" } else { "copies" };
                let set = set_label(*set);
                write!(
                    f,
                    "{fault} refused: shard `{shard}` would keep {keeps} clean {copies} of {of}{set} and needs {needs}"
                )
            }
        }
    }
}

/// How a message names the set `index` of a shard, after the count of its
/// copies: nothing for the members, " in its next set" for the second set,
/// " in its set N" after it.
#[must_use]
pub fn set_label(index: usize) -> String {
    match index {
        0 => String::new(),
        1 => " in its next set".to_string(),
        n => format!(" in its set {n}"),
    }
}

/// A declaration that gives no rule for a shard that has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoRule {
    /// The shard.
    pub shard: String,
}

impl fmt::Display for NoRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "shard `{}` declared with no rule: its first declaration must give `keep`",
            self.shard
        )
    }
}

impl std::error::Error for NoRule {}

/// Whether a machine runs, as the engine counts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Live {
    /// Up.
    #[default]
    Up,
    /// Up, with a crash decided that has not landed yet.
    Crashing,
    /// Up, with a wipe decided that has not landed yet.
    Wiping,
    /// Down, with a time to come back.
    Down,
    /// Down with no time to come back.
    Stopped,
}

/// One copy, as the engine counts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is one fact a disk read reports about the copy"
)]
pub struct Copy {
    /// Holds nothing of the shard: erased by a wipe, or added by a call
    /// to a shard whose records the code names. A record that lands on
    /// the disk since, or (for a shard with no record) a call that adds
    /// the machine back, ends it.
    pub empty: bool,
    /// Damaged on the disk, and not repaired since.
    pub damaged: bool,
    /// Damaged with nothing in the copy to rebuild it from: two bad
    /// locations of one record, or a file of its records gone. The code
    /// may refuse such a copy for good, so it does not count as a copy
    /// that can heal. Only a damaged copy is ruined.
    pub ruined: bool,
    /// Holds writes that are not synced.
    pub dirty: bool,
}

/// The records of one copy that the disk shows lost on their own, while
/// the rest of the copy is whole: the code named them with `record!`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Records {
    /// The records damaged on the disk, and not repaired since.
    pub damaged: BTreeSet<u64>,
    /// The records that hold writes not synced: a crash may tear them.
    pub dirty: BTreeSet<u64>,
}

impl Records {
    fn is_empty(&self) -> bool {
        self.damaged.is_empty() && self.dirty.is_empty()
    }
}

#[derive(Debug, Clone, Default)]
struct Machine {
    live: Live,
    /// The engine admitted the wipe decided for the machine
    /// ([`Engine::apply`]): a declaration that needs a copy of the machine
    /// may cancel it. A wipe the code causes itself is never cancelled.
    wipe_admitted: bool,
    /// A declaration cancelled the wipe decided for the machine: it lands
    /// as a crash ([`Engine::wipe_cancelled`]).
    wipe_cancelled: bool,
    /// The crash decided for the machine tears nothing
    /// ([`Engine::crash_keeps_cache`]).
    crash_keeps_cache: bool,
    /// The kinds the machine's group allows; `None` for every kind.
    kinds: Option<BTreeSet<Kind>>,
    /// Who pays for the crash the code causes itself ([`Crash`]).
    crash: Crash,
}

/// Who pays for a crash of a machine that the code causes itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Crash {
    /// No such crash is pending.
    #[default]
    None,
    /// The engine admitted a disk error on the machine with the price of
    /// the crash it can cause ([`Engine::crash_paid`]): the crash that the
    /// code then causes itself is the engine's, not the code's own.
    Paid {
        /// A later call of the code counts on the machine's copy
        /// ([`Engine::declare`]): the price did not cover that call, so
        /// the crash must not tear a copy the rule needs.
        needed: bool,
    },
    /// The crash decided for the machine is the code's own
    /// ([`Engine::record`]): the code keeps running until the kill lands,
    /// and a write it makes until then is torn by its own crash.
    Own,
}

#[derive(Debug, Clone)]
struct Shard {
    keep: Keep,
    /// The sets that must each keep their copies: the members first, then
    /// the sets of a move. Never empty.
    sets: Vec<BTreeSet<IpAddr>>,
    /// The state of each copy the engine was told about.
    copies: BTreeMap<IpAddr, Copy>,
    /// The machines the code listed that the disks were not read for
    /// since: damage the first read finds there was on the disk before
    /// the code listed the copy, so the code is its cause.
    fresh: BTreeSet<IpAddr>,
    /// The records of each copy that are lost on their own.
    records: BTreeMap<IpAddr, Records>,
    /// Whether the code names the shard's records with `record!`: some
    /// disk showed a byte keyed to it.
    keyed: bool,
    /// Whether the code repairs damage in a copy of the shard while it
    /// runs ([`Engine::set_repairs`]). When it does not, any damage loses
    /// the copy for good: a damaged copy is ruined.
    repairs: bool,
}

impl Shard {
    fn sets(&self) -> impl Iterator<Item = (usize, &BTreeSet<IpAddr>)> {
        self.sets.iter().enumerate()
    }

    fn holds(&self, ip: IpAddr) -> bool {
        self.sets().any(|(_, set)| set.contains(&ip))
    }

    /// Whether `ip`'s copy of the record `id` is lost, with the machine
    /// `live` (`None`: a record no copy lost on its own).
    fn lost_of(&self, ip: IpAddr, live: Live, id: Option<u64>) -> bool {
        let copy = self.copies.get(&ip).copied().unwrap_or_default();
        lost(live, copy) || id.is_some_and(|id| record_lost(live, self.records.get(&ip), id))
    }

    /// The records some copy shows lost on their own: each is judged apart
    /// from the whole copies.
    fn at_stake(&self) -> BTreeSet<u64> {
        self.records
            .values()
            .flat_map(|records| records.damaged.iter().chain(&records.dirty).copied())
            .collect()
    }
}

/// The set that would break if a copy were lost.
#[derive(Debug, Clone, Copy)]
struct Broken {
    set: usize,
    keeps: usize,
    of: usize,
    needs: usize,
}

/// How one copy of a machine stands against its shard's rule.
#[derive(Debug, Clone, Copy)]
struct Exposure<'a> {
    name: &'a str,
    copy: Copy,
    lost_now: bool,
    breaks: Option<Broken>,
}

/// What a fault the rule allows would strike, for the weight of a
/// choice ([`Engine::aim`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Aim {
    /// The machine already has a fault: a copy of a shard it holds is
    /// lost. More faults there cost that shard nothing.
    pub faulted: bool,
    /// The machine holds a copy of a shard in a move.
    pub moving: bool,
    /// What the fault costs the shards on the machine.
    pub cost: Cost,
}

/// What a fault costs the shards on its machine ([`Aim::cost`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Cost {
    /// No shard loses a copy it still had.
    #[default]
    Free,
    /// Some shard loses a copy, and keeps room for more losses.
    Copy,
    /// Some shard loses the last copy it could lose: it is left with no
    /// room.
    Edge,
}

/// One set of a shard that a group of reboots can take below its rule
/// for a while ([`Engine::quorums`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quorum {
    /// The shard.
    pub shard: String,
    /// The machines of the set that are up, in order.
    pub up: Vec<IpAddr>,
    /// The copies the set must keep.
    pub needs: usize,
}

/// The fault engine: see the [module](self) docs.
#[derive(Debug, Clone, Default)]
pub struct Engine {
    machines: BTreeMap<IpAddr, Machine>,
    shards: BTreeMap<String, Shard>,
    /// For each shard below its rule, the machines whose copy a fault of
    /// the code itself lost, until the copy or the shard is back. Only
    /// those copies are excused: a breach that remains when they count as
    /// kept is a fault nobody judged.
    self_caused: BTreeMap<String, BTreeSet<IpAddr>>,
    /// Grows with every change of the state, so a reader can skip work
    /// when nothing changed.
    version: u64,
}

impl Engine {
    /// An engine with no machine and no shard.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a machine the engine may choose faults for. It starts up.
    pub fn add_machine(&mut self, ip: IpAddr) {
        self.version += 1;
        self.machines.entry(ip).or_default();
    }

    /// Allow only `kinds` of faults on the machine (its group's `.only`).
    pub fn limit(&mut self, ip: IpAddr, kinds: &[Kind]) {
        self.version += 1;
        self.machines.entry(ip).or_default().kinds = Some(kinds.iter().copied().collect());
    }

    /// Whether the machine's group allows faults of `kind`.
    #[must_use]
    pub fn allows_kind(&self, ip: IpAddr, kind: Kind) -> bool {
        self.machines
            .get(&ip)
            .and_then(|machine| machine.kinds.as_ref())
            .is_none_or(|kinds| kinds.contains(&kind))
    }

    /// The machines, in order.
    pub fn machines(&self) -> impl Iterator<Item = IpAddr> + '_ {
        self.machines.keys().copied()
    }

    /// Declare a shard: the whole truth for `name`, which overwrites the
    /// last declaration. `keep` changes the rule; without it the shard keeps
    /// the rule it has. A machine that this call adds (the last call did
    /// not list it) holds a whole copy, so a copy that a wipe emptied counts
    /// again once the code drops the machine and adds it back. A machine
    /// that both calls list keeps the state of its copy: listing a wiped
    /// machine again does not refill it.
    ///
    /// A wipe the engine admitted and that has not landed yet was judged
    /// on the shards of that moment. When this call puts a set below its
    /// rule because it counts that wipe (it adds the machine, or it asks
    /// for more copies), the wipe would land on a copy the code needs and
    /// break the shard for good: the call cancels the wipe, and the
    /// machine counts as crashing. The caller reads
    /// [`wipe_cancelled`](Self::wipe_cancelled) when the kill lands, and
    /// lands it as a crash that keeps the disk.
    ///
    /// The same holds for a disk error the engine admitted at the price of
    /// the crash the code may answer it with
    /// ([`crash_paid`](Self::crash_paid)): the price covers the sets of
    /// that moment. When this call makes a set need the copy of that
    /// machine, and the crash that follows would tear it, the crash keeps
    /// the page cache ([`crash_keeps_cache`](Self::crash_keeps_cache)).
    ///
    /// # Errors
    ///
    /// [`NoRule`] when `keep` is `None` and the shard has no rule yet.
    pub fn declare(
        &mut self,
        name: &str,
        keep: Option<Keep>,
        members: impl IntoIterator<Item = IpAddr>,
        next: Option<Vec<IpAddr>>,
    ) -> Result<(), NoRule> {
        let sets = std::iter::once(members.into_iter().collect())
            .chain(next.map(|next| next.into_iter().collect()))
            .collect();
        self.declare_sets(name, keep, sets)
    }

    /// Declare the shard `name` with any list of sets, as
    /// [`declare`](Self::declare) does with `members` and `next`: each set
    /// must keep the copies its rule needs. An empty list is one empty set.
    ///
    /// # Errors
    ///
    /// [`NoRule`] when `keep` is `None` and the shard has no rule yet.
    pub fn declare_sets(
        &mut self,
        name: &str,
        keep: Option<Keep>,
        mut sets: Vec<BTreeSet<IpAddr>>,
    ) -> Result<(), NoRule> {
        if sets.is_empty() {
            sets.push(BTreeSet::new());
        }
        self.version += 1;
        let breached_before = self.breached_unexcused(name);
        let paid_before = self.paid_needed_by(name);
        let keep = match (keep, self.shards.get(name)) {
            (Some(keep), _) => keep,
            (None, Some(shard)) => shard.keep,
            (None, None) => {
                return Err(NoRule {
                    shard: name.to_string(),
                });
            }
        };
        let old = self.shards.remove(name);
        let (copies, records, mut fresh, keyed, repairs) =
            old.as_ref().map_or_else(Default::default, |shard| {
                (
                    shard.copies.clone(),
                    shard.records.clone(),
                    shard.fresh.clone(),
                    shard.keyed,
                    shard.repairs,
                )
            });
        let mut shard = Shard {
            keep,
            sets,
            copies,
            fresh: BTreeSet::new(),
            records,
            keyed,
            repairs: old.is_none() || repairs,
        };
        let listed: Vec<IpAddr> = shard
            .sets()
            .flat_map(|(_, set)| set.iter().copied())
            .collect();
        let added: Vec<IpAddr> = listed
            .iter()
            .copied()
            .filter(|ip| old.as_ref().is_none_or(|old| !old.holds(*ip)))
            .collect();
        fresh.extend(added.iter().copied());
        fresh.retain(|ip| listed.contains(ip));
        shard.fresh = fresh;
        // A shard whose records the code names (`record!`): a machine this
        // call adds holds nothing until a record of the shard lands on its
        // disk ([`Engine::keyed`]). Its machine may have been wiped, and
        // its process may never write the shard again: only the disk
        // proves the copy. A shard with no record names its copies by the
        // calls alone: a machine this call adds holds a whole copy again,
        // the code put a new copy there. A machine that the last call
        // listed too keeps the copy it has, so a call that restates a set
        // never refills a wiped copy.
        for ip in added {
            shard.copies.entry(ip).or_default().empty = shard.keyed;
        }
        self.shards.insert(name.to_string(), shard);
        self.cancel_wipes_needed_by(name);
        self.mark_paid_needed_by(name, &paid_before);
        // A declaration that takes a set below its rule (it drops a copy
        // the others needed, or a rule that asks for more) is the code's
        // own doing, as a retire is: no fault the engine admits explains it.
        // A shard below its rule already, with every breach excused, counts
        // as within it: a call that drops the excused copies, or the copy
        // they leaned on, makes a breach of its own. The judgement is per
        // shard: a breach no act explains in one set before the call (a
        // move's `next`) keeps the call from excusing a breach in another.
        if !breached_before && self.breached_unexcused(name) {
            // No copy acted: every copy that loses something now is the
            // declaration's to explain.
            let lost: Vec<IpAddr> = self.shards.get(name).map_or_else(Vec::new, |shard| {
                shard
                    .sets()
                    .flat_map(|(_, set)| set.iter().copied())
                    .filter(|ip| self.loses_something(shard, *ip))
                    .collect()
            });
            self.excuse(name, lost);
        }
        Ok(())
    }

    /// Cancel each admitted wipe, not landed yet, whose machine is in a set
    /// of the shard `name` below its rule: the wipe then lands as a crash.
    /// A copy lost for now (empty until a record lands, damaged until the
    /// repair) can still come back, and the wipe would take that away: a
    /// code that marks its disk (an identity) never runs again on a wiped
    /// one.
    fn cancel_wipes_needed_by(&mut self, name: &str) {
        let Some(shard) = self.shards.get(name) else {
            return;
        };
        let below: Vec<&BTreeSet<IpAddr>> = shard
            .sets()
            .filter(|(_, set)| self.kept(name, set) < shard.keep.needs(set.len()))
            .map(|(_, set)| set)
            .collect();
        let cancelled: Vec<IpAddr> = below
            .iter()
            .flat_map(|set| set.iter().copied())
            .filter(|ip| {
                self.machines
                    .get(ip)
                    .is_some_and(|machine| machine.live == Live::Wiping && machine.wipe_admitted)
            })
            .collect();
        for ip in cancelled {
            // A crash would tear a dirty copy: the kill then keeps the
            // page cache, a pause that costs nothing.
            let crash_keeps = !self.dirty_anywhere(ip);
            if let Some(machine) = self.machines.get_mut(&ip) {
                machine.live = if crash_keeps {
                    Live::Crashing
                } else {
                    Live::Up
                };
                machine.wipe_admitted = false;
                machine.wipe_cancelled = true;
            }
        }
    }

    /// The machines with a paid crash ([`crash_paid`](Self::crash_paid))
    /// whose copy a set of the shard `name` needs: without it the set is
    /// below its rule.
    fn paid_needed_by(&self, name: &str) -> BTreeSet<IpAddr> {
        let Some(shard) = self.shards.get(name) else {
            return BTreeSet::new();
        };
        let paid = |ip: &IpAddr| {
            self.machines
                .get(ip)
                .is_some_and(|machine| matches!(machine.crash, Crash::Paid { .. }))
        };
        shard
            .sets()
            .flat_map(|(_, set)| {
                let needs = shard.keep.needs(set.len());
                set.iter().copied().filter(paid).filter(move |ip| {
                    let mut others = set.clone();
                    others.remove(ip);
                    self.kept(name, &others) < needs
                })
            })
            .collect()
    }

    /// Mark each paid crash whose machine the shard `name` needs now and
    /// did not need `before`: a call of the code made the need, after the
    /// engine judged the price.
    fn mark_paid_needed_by(&mut self, name: &str, before: &BTreeSet<IpAddr>) {
        for ip in self.paid_needed_by(name).difference(before) {
            if let Some(machine) = self.machines.get_mut(ip) {
                machine.crash = Crash::Paid { needed: true };
            }
        }
    }

    /// Whether the crash decided for `ip` tears nothing: the code caused it
    /// after a disk error the engine admitted at its price
    /// ([`crash_paid`](Self::crash_paid)), and a call in between made a set
    /// need the copy it would tear ([`declare`](Self::declare)). The kill
    /// that lands next keeps the page cache, and the machine counts as
    /// [`Up`](Live::Up) until then. Cleared when the kill lands.
    #[must_use]
    pub fn crash_keeps_cache(&self, ip: IpAddr) -> bool {
        self.machines
            .get(&ip)
            .is_some_and(|machine| machine.crash_keeps_cache)
    }

    /// Whether a copy of `ip` holds writes that are not synced.
    fn dirty_anywhere(&self, ip: IpAddr) -> bool {
        self.shards.values().any(|shard| {
            shard.copies.get(&ip).is_some_and(|copy| copy.dirty)
                || shard
                    .records
                    .get(&ip)
                    .is_some_and(|records| !records.dirty.is_empty())
        })
    }

    /// Whether a declaration cancelled the wipe decided for `ip`
    /// ([`declare`](Self::declare)): the kill that lands next keeps the
    /// disk. It is a crash while the machine counts as
    /// [`Crashing`](Live::Crashing), and a kill that keeps the page cache
    /// once it counts as [`Up`](Live::Up) again (a copy there holds writes
    /// a crash would tear). Cleared when the kill lands.
    #[must_use]
    pub fn wipe_cancelled(&self, ip: IpAddr) -> bool {
        self.machines
            .get(&ip)
            .is_some_and(|machine| machine.wipe_cancelled)
    }

    /// Add `ip` to the members of the shard `name` with a whole copy,
    /// and leave every other copy as it is: a group that grows. Nothing
    /// happens for a shard that does not exist.
    pub fn add_member(&mut self, name: &str, ip: IpAddr) {
        self.version += 1;
        if let Some(shard) = self.shards.get_mut(name)
            && shard.sets[0].insert(ip)
        {
            shard.copies.insert(ip, Copy::default());
            shard.fresh.insert(ip);
        }
    }

    /// The shard is gone: nothing protects it any more.
    pub fn gone(&mut self, name: &str) {
        self.version += 1;
        self.shards.remove(name);
        self.self_caused.remove(name);
    }

    /// Excuse the copies of `machines` in the shard `name`: the code lost
    /// them itself.
    fn excuse(&mut self, name: &str, machines: impl IntoIterator<Item = IpAddr>) {
        self.self_caused
            .entry(name.to_string())
            .or_default()
            .extend(machines);
    }

    /// The engine admitted a disk error on `ip` that the code may answer
    /// with a crash of its own, judged as a crash of the machine now: that
    /// crash, when [`record`](Self::record)ed as a reboot, is paid for, and
    /// excuses nothing. Until then no other fault counts on the machine's
    /// copies, as for a machine going down. The mark ends when the code
    /// records a fault of the machine, when its crash lands or when it
    /// restarts: a program that survives the error keeps its machine out
    /// of the room of other faults until then.
    pub fn crash_paid(&mut self, ip: IpAddr) {
        let machine = self.machines.entry(ip).or_default();
        // A second error keeps what a call since the first one needs.
        if !matches!(machine.crash, Crash::Paid { .. }) {
            machine.crash = Crash::Paid { needed: false };
        }
    }

    /// The names of the shards, in order.
    pub fn shards(&self) -> impl Iterator<Item = &str> + '_ {
        self.shards.keys().map(String::as_str)
    }

    /// Whether the machine runs.
    #[must_use]
    pub fn live(&self, ip: IpAddr) -> Live {
        self.machines
            .get(&ip)
            .map_or(Live::Up, |machine| machine.live)
    }

    /// The state of the machine's copy of the shard.
    #[must_use]
    pub fn copy(&self, ip: IpAddr, shard: &str) -> Copy {
        self.shards
            .get(shard)
            .and_then(|shard| shard.copies.get(&ip))
            .copied()
            .unwrap_or_default()
    }

    /// Whether the machine holds a copy of the shard: it is in the
    /// shard's members, or in its next set during a move.
    #[must_use]
    pub fn holds(&self, ip: IpAddr, shard: &str) -> bool {
        self.shards.get(shard).is_some_and(|shard| shard.holds(ip))
    }

    /// Whether the machine's copy of the shard is lost now.
    #[must_use]
    pub fn is_lost(&self, ip: IpAddr, shard: &str) -> bool {
        lost(self.live(ip), self.copy(ip, shard))
    }

    /// The machines of the shard, in any of its sets, whose copy is lost
    /// now. Empty for a shard that is not declared.
    #[must_use]
    pub fn lost_copies(&self, name: &str) -> BTreeSet<IpAddr> {
        let Some(shard) = self.shards.get(name) else {
            return BTreeSet::new();
        };
        shard
            .sets()
            .flat_map(|(_, set)| set.iter().copied())
            .filter(|ip| self.is_lost(*ip, name))
            .collect()
    }

    /// The copies the shard can still lose: over its sets, the least
    /// count of clean copies above what the rule needs. `None` for a shard
    /// that is not declared.
    #[must_use]
    pub fn slack(&self, name: &str) -> Option<usize> {
        let shard = self.shards.get(name)?;
        shard
            .sets()
            .map(|(_, set)| {
                self.kept(name, set)
                    .saturating_sub(shard.keep.needs(set.len()))
            })
            .min()
    }

    /// The copies the shard can still lose over the sets that hold `ip`:
    /// the room a loss of `ip`'s copy uses.
    fn room_of(&self, name: &str, ip: IpAddr) -> Option<usize> {
        let shard = self.shards.get(name)?;
        shard
            .sets()
            .filter(|(_, set)| set.contains(&ip))
            .map(|(_, set)| {
                self.kept(name, set)
                    .saturating_sub(shard.keep.needs(set.len()))
            })
            .min()
    }

    /// The shards with a set below its rule, as refusals of no fault:
    /// `(shard, set, keeps, of, needs)`. Only a recorded fault can put a
    /// shard here.
    #[must_use]
    pub fn below_rule(&self) -> Vec<(String, usize, usize, usize, usize)> {
        let mut out = Vec::new();
        for (name, shard) in &self.shards {
            for (index, set) in shard.sets() {
                let keeps = self.kept(name, set);
                let needs = shard.keep.needs(set.len());
                if keeps < needs {
                    out.push((name.clone(), index, keeps, set.len(), needs));
                }
            }
        }
        out
    }

    /// The copies of `set` that keep every record: over the records some
    /// copy lost on their own, the least count of copies that keep it.
    fn kept(&self, name: &str, set: &BTreeSet<IpAddr>) -> usize {
        let Some(shard) = self.shards.get(name) else {
            return 0;
        };
        std::iter::once(None)
            .chain(shard.at_stake().into_iter().map(Some))
            .map(|id| self.kept_of(shard, set, id))
            .min()
            .unwrap_or(0)
    }

    /// The copies of `set` that keep the record `id` (`None`: a record no
    /// copy lost on its own, so the whole copies).
    fn kept_of(&self, shard: &Shard, set: &BTreeSet<IpAddr>, id: Option<u64>) -> usize {
        set.iter()
            .filter(|ip| !shard.lost_of(**ip, self.live(**ip), id))
            .count()
    }

    /// The copies of `set` other than `ip`'s that keep the record `id`
    /// (`None`: the whole copies) and count for the next fault. A copy on a
    /// machine that is down, or going down (a reboot it comes back from),
    /// is not lost, but it counts only for damage that heals (`heals`):
    /// such damage takes nothing for good, and the copy is back before the
    /// code needs it. For any other fault the rule must hold on the copies
    /// that run, so a fault never lands while the set's slack rests on a
    /// copy that is not back yet.
    fn available_besides(
        &self,
        shard: &Shard,
        set: &BTreeSet<IpAddr>,
        ip: IpAddr,
        (id, heals): (Option<u64>, bool),
    ) -> usize {
        set.iter()
            .filter(|at| **at != ip && self.counts_now(**at, heals))
            .filter(|at| !shard.lost_of(**at, self.live(**at), id))
            .count()
    }

    /// Whether a copy on `ip` counts for the next fault: its machine runs,
    /// or, for damage that heals (`heals`), is down or going down; and no
    /// crash is paid for it ([`crash_paid`](Self::crash_paid)): a paid
    /// crash is decided by the code, which writes until it lands, so the
    /// next fault must not count on the machine's copies.
    fn counts_now(&self, ip: IpAddr, heals: bool) -> bool {
        let live = self.live(ip);
        (runs(live) || (heals && matches!(live, Live::Down | Live::Crashing)))
            && self
                .machines
                .get(&ip)
                .is_none_or(|machine| !matches!(machine.crash, Crash::Paid { .. }))
    }

    /// [`available_besides`](Self::available_besides) for every record at
    /// stake: the least count.
    fn available_of(&self, shard: &Shard, set: &BTreeSet<IpAddr>, ip: IpAddr) -> usize {
        std::iter::once(None)
            .chain(shard.at_stake().into_iter().map(Some))
            .map(|id| self.available_besides(shard, set, ip, (id, false)))
            .min()
            .unwrap_or(0)
    }

    /// For each shard that holds a copy on `ip`: the shard's name, the copy,
    /// whether it is lost now, and the set that would break if it were
    /// lost now (`None` when every set can afford it).
    fn exposure(&self, ip: IpAddr) -> Vec<Exposure<'_>> {
        let live = self.live(ip);
        let mut out = Vec::new();
        for (name, shard) in &self.shards {
            if !shard.holds(ip) {
                continue;
            }
            let copy = shard.copies.get(&ip).copied().unwrap_or_default();
            let lost_now = lost(live, copy);
            let mut breaks = None;
            if !lost_now {
                for (index, set) in shard.sets() {
                    if !set.contains(&ip) {
                        continue;
                    }
                    let keeps = self.available_of(shard, set, ip);
                    let needs = shard.keep.needs(set.len());
                    if keeps < needs {
                        breaks = Some(Broken {
                            set: index,
                            keeps,
                            of: set.len(),
                            needs,
                        });
                        break;
                    }
                }
            }
            out.push(Exposure {
                name,
                copy,
                lost_now,
                breaks,
            });
        }
        out
    }

    /// Whether the rule allows `fault` now.
    ///
    /// # Errors
    ///
    /// The [`Refusal`] that names the first shard whose rule would break,
    /// or the kind or the liveness that rules the fault out.
    pub fn check(&self, fault: &Fault) -> Result<(), Refusal> {
        let fault = &self.as_struck(fault);
        self.check_with(fault, &self.exposure(fault.machine()))
    }

    /// Whether the rule allows a disk error on `ip` that the code may
    /// answer with a crash of its own: a [`Fault::Reboot`] judged with every
    /// copy on `ip` dirty. The code keeps running between the error and its
    /// crash, and the writes it makes then are torn by that crash, so the
    /// price is that of a crash over unsynced writes, whatever the disk
    /// shows now.
    ///
    /// # Errors
    ///
    /// The [`Refusal`] of [`check`](Self::check).
    pub fn check_crash_error(&self, ip: IpAddr) -> Result<(), Refusal> {
        let mut what_if = self.clone();
        for shard in what_if.shards.values_mut() {
            if shard.holds(ip) {
                shard.copies.entry(ip).or_default().dirty = true;
            }
        }
        what_if.check(&Fault::Reboot(ip))
    }

    fn check_with(&self, fault: &Fault, exposure: &[Exposure<'_>]) -> Result<(), Refusal> {
        let ip = fault.machine();
        if !self.allows_kind(ip, fault.kind()) {
            return Err(Refusal::Kind {
                fault: fault.clone(),
            });
        }
        let live = self.live(ip);
        // A stop also holds down a machine that is down with a time to
        // come back; a reboot or a wipe needs a machine that runs.
        let may_strike = match fault {
            Fault::Damage(..) | Fault::Record(..) => true,
            Fault::Stop(_) => matches!(live, Live::Up | Live::Crashing | Live::Down),
            Fault::Reboot(_) | Fault::Wipe(_) => live == Live::Up,
        };
        if !may_strike {
            return Err(Refusal::NotUp {
                fault: fault.clone(),
            });
        }
        for exposed in exposure {
            // A copy lost whole loses nothing more, except a record: the
            // copy can come back with the record still damaged (the code
            // heals what cost the whole copy, a crash that could tear it
            // does not come). `breaks` counts the copies that keep every
            // record: when every set affords one copy less of that, it
            // affords any record.
            let record = matches!(fault, Fault::Record(_, name, _) if name == exposed.name);
            if (exposed.lost_now && !record) || (!exposed.lost_now && exposed.breaks.is_none()) {
                continue;
            }
            if let Some(broken) = self.breaks(fault, exposed, live) {
                return Err(Refusal::Rule {
                    fault: fault.clone(),
                    shard: exposed.name.to_string(),
                    set: broken.set,
                    keeps: broken.keeps,
                    of: broken.of,
                    needs: broken.needs,
                });
            }
        }
        if let Some(broken) = self.breaks_healable(fault) {
            return Err(Refusal::Rule {
                fault: fault.clone(),
                shard: broken.0,
                set: broken.1.set,
                keeps: broken.1.keeps,
                of: broken.1.of,
                needs: broken.1.needs,
            });
        }
        Ok(())
    }

    /// `fault` judged on the copies that can still heal. A copy lost only
    /// to damage (a torn or rotten byte, a crash that tears it) comes back
    /// when the code repairs it from the rest of the copy, but two faults
    /// on one copy can leave nothing to repair it from (a crash tears one
    /// of two twin headers, and rot takes the other), and a wiped copy
    /// never comes back. Nor does a ruined copy ([`Copy::ruined`]): the
    /// disk shows it damaged with nothing to rebuild it from, and the code
    /// may refuse it for good (a journal refuses to open on a hint and its
    /// entry both damaged). So these faults count a copy that can heal as a
    /// copy: a wipe, on every shard of the machine; damage, on its shard,
    /// when the copy there is damaged already; and a reboot, on each shard
    /// whose copy there is damaged and holds writes a crash may tear. Such
    /// a fault is refused when a set of the shard would keep fewer copies
    /// that can heal than its rule needs, also when the set is already
    /// below its rule: faults pile on a lost copy, but none turns damage
    /// the code can repair into a loss it cannot.
    fn breaks_healable(&self, fault: &Fault) -> Option<(String, Broken)> {
        let ip = fault.machine();
        let can_heal = |shard: &Shard, at: IpAddr| {
            !matches!(self.live(at), Live::Stopped | Live::Wiping)
                && !shard
                    .copies
                    .get(&at)
                    .is_some_and(|copy| copy.empty || copy.ruined)
        };
        let copy = |shard: &Shard| shard.copies.get(&ip).copied().unwrap_or_default();
        let strikes = |name: &str, shard: &Shard| match fault {
            Fault::Wipe(_) => true,
            // On a shard that repairs nothing, damage on a copy that can
            // heal loses it for good, as a wipe does.
            Fault::Damage(_, target) | Fault::Record(_, target, _) => {
                target == name && (copy(shard).damaged || !shard.repairs)
            }
            Fault::Reboot(_) => copy(shard).damaged && copy(shard).dirty,
            Fault::Stop(_) => false,
        };
        for (name, shard) in &self.shards {
            if !shard.holds(ip) || !can_heal(shard, ip) || !strikes(name, shard) {
                continue;
            }
            for (index, set) in shard.sets() {
                if !set.contains(&ip) {
                    continue;
                }
                let keeps = set
                    .iter()
                    .filter(|at| **at != ip && can_heal(shard, **at) && runs(self.live(**at)))
                    .count();
                let needs = shard.keep.needs(set.len());
                if keeps < needs {
                    return Some((
                        name.clone(),
                        Broken {
                            set: index,
                            keeps,
                            of: set.len(),
                            needs,
                        },
                    ));
                }
            }
        }
        None
    }

    /// What `fault` would strike, when the rule allows it (see [`Aim`]).
    ///
    /// # Errors
    ///
    /// The [`Refusal`] of [`check`](Self::check).
    pub fn aim(&self, fault: &Fault) -> Result<Aim, Refusal> {
        let fault = &self.as_struck(fault);
        let ip = fault.machine();
        let exposure = self.exposure(ip);
        self.check_with(fault, &exposure)?;
        let live = self.live(ip);
        let mut aim = Aim::default();
        for exposed in &exposure {
            aim.faulted |= exposed.lost_now;
            aim.moving |= self
                .shards
                .get(exposed.name)
                .is_some_and(|shard| shard.sets.len() > 1);
            let (live_after, copy_after) = effect(fault, exposed.name, live, exposed.copy);
            if !exposed.lost_now && lost(live_after, copy_after) {
                let cost = if self.room_of(exposed.name, ip) == Some(1) {
                    Cost::Edge
                } else {
                    Cost::Copy
                };
                aim.cost = aim.cost.max(cost);
            }
        }
        Ok(aim)
    }

    /// Every set of every shard that must keep at least one copy, with the
    /// machines of the set that are up now. Rebooting all but
    /// `needs - 1` of them takes the set below its rule for a while: a
    /// reboot is a pause, not a loss, so the rule allows it while no copy
    /// it strikes holds unsynced writes.
    #[must_use]
    pub fn quorums(&self) -> Vec<Quorum> {
        let mut out = Vec::new();
        for (name, shard) in &self.shards {
            for (_, set) in shard.sets() {
                let needs = shard.keep.needs(set.len());
                let up: Vec<IpAddr> = set
                    .iter()
                    .copied()
                    .filter(|ip| self.live(*ip) == Live::Up)
                    .collect();
                if needs > 0 && up.len() >= needs {
                    out.push(Quorum {
                        shard: name.clone(),
                        up,
                        needs,
                    });
                }
            }
        }
        out
    }

    /// The set of the exposed shard that `fault` breaks: for the whole
    /// copies and for each record some copy lost on its own, the first set
    /// that keeps fewer copies than it needs once the fault takes `ip`'s.
    fn breaks(&self, fault: &Fault, exposed: &Exposure<'_>, live: Live) -> Option<Broken> {
        let ip = fault.machine();
        let shard = self.shards.get(exposed.name)?;
        if let Fault::Record(_, name, id) = fault
            && name == exposed.name
        {
            return self.record_breaks(shard, ip, live, *id);
        }
        let (live_after, copy_after) = effect(fault, exposed.name, live, exposed.copy);
        let heals = heals(fault, exposed.name, shard);
        let ids = shard.at_stake();
        let records = shard.records.get(&ip);
        for id in std::iter::once(None).chain(ids.into_iter().map(Some)) {
            let before = shard.lost_of(ip, live, id);
            let after = lost(live_after, copy_after)
                || id.is_some_and(|id| record_lost(live_after, records, id));
            if before || !after {
                continue;
            }
            for (index, set) in shard.sets() {
                if !set.contains(&ip) {
                    continue;
                }
                let keeps = self.available_besides(shard, set, ip, (id, heals));
                let needs = shard.keep.needs(set.len());
                if keeps < needs {
                    return Some(Broken {
                        set: index,
                        keeps,
                        of: set.len(),
                        needs,
                    });
                }
            }
        }
        None
    }

    /// The set that the damage of record `id` on `ip` breaks: the first
    /// set whose other copies keep fewer of `id` than it needs. Judged as
    /// if the rest of `ip`'s copy were whole, so that the damage still
    /// fits once the copy comes back.
    fn record_breaks(&self, shard: &Shard, ip: IpAddr, live: Live, id: u64) -> Option<Broken> {
        if record_lost(live, shard.records.get(&ip), id) {
            return None;
        }
        for (index, set) in shard.sets() {
            if !set.contains(&ip) {
                continue;
            }
            let keeps = self.available_besides(shard, set, ip, (Some(id), shard.repairs));
            let needs = shard.keep.needs(set.len());
            if keeps < needs {
                return Some(Broken {
                    set: index,
                    keeps,
                    of: set.len(),
                    needs,
                });
            }
        }
        None
    }

    /// Apply `fault` if the rule allows it.
    ///
    /// # Errors
    ///
    /// The [`Refusal`] of [`check`](Self::check); the state does not change.
    pub fn apply(&mut self, fault: &Fault) -> Result<(), Refusal> {
        self.check(fault)?;
        self.applied(fault);
        Ok(())
    }

    /// Apply `fault`, which [`check`](Self::check) allowed just now: the
    /// second half of [`apply`](Self::apply), for a caller that counts the
    /// judgement between. Unlike [`record`](Self::record), the engine owns
    /// the fault: a later declaration may cancel its wipe.
    pub fn applied(&mut self, fault: &Fault) {
        self.strike(fault, false);
        if let Fault::Wipe(ip) = fault
            && let Some(machine) = self.machines.get_mut(ip)
        {
            machine.wipe_admitted = machine.live == Live::Wiping;
        }
    }

    /// Apply `fault` with no judgement: a fault the code causes itself (a
    /// self-crash), which the engine counts but never refuses. It excuses
    /// each copy of the machine that it newly loses (a whole copy or a
    /// record), in a shard it leaves below its rule; a copy lost before
    /// stays as it was judged.
    pub fn record(&mut self, fault: &Fault) {
        self.strike(fault, true);
    }

    /// Apply `fault`: the code's own when `own`, else a fault the engine
    /// admitted, which excuses nothing.
    fn strike(&mut self, fault: &Fault, own: bool) {
        let fault = &self.as_struck(fault);
        self.version += 1;
        let ip = fault.machine();
        let before: BTreeMap<String, Vec<bool>> = self
            .shards
            .iter()
            .filter(|(_, shard)| shard.holds(ip))
            .map(|(name, shard)| (name.clone(), self.losses(shard, ip)))
            .collect();
        let live = self.live(ip);
        let mut live_after = effect(fault, "", live, Copy::default()).0;
        if live == Live::Stopped {
            // A stopped machine stays down until an explicit restart.
            live_after = Live::Stopped;
        }
        for (name, shard) in &mut self.shards {
            if shard.holds(ip) {
                let copy = shard.copies.entry(ip).or_default();
                *copy = effect(fault, name, live, *copy).1;
                copy.ruined |= copy.damaged && !shard.repairs;
                if let Fault::Record(_, target, id) = fault
                    && target == name
                {
                    shard.records.entry(ip).or_default().damaged.insert(*id);
                }
            }
        }
        let machine = self.machines.entry(ip).or_default();
        machine.live = live_after;
        machine.wipe_admitted = false;
        machine.wipe_cancelled = false;
        machine.crash_keeps_cache = false;
        // A crash that a disk error the engine admitted made the code
        // cause is paid for: it excuses nothing. A stop is more than the
        // crash that was paid: the code chose to stay down.
        let crash = std::mem::take(&mut machine.crash);
        let paid = matches!(crash, Crash::Paid { .. }) && matches!(fault, Fault::Reboot(_));
        if own && !paid && live_after == Live::Crashing {
            machine.crash = Crash::Own;
        }
        if paid && crash == (Crash::Paid { needed: true }) {
            self.spare_needed_copy(ip, &before);
        }
        if !own || paid {
            return;
        }
        for (name, ..) in self.below_rule() {
            if self.newly_loses(&name, ip, &before) {
                self.excuse(&name, [ip]);
            }
        }
    }

    /// The paid crash decided for `ip` keeps the page cache when it would
    /// tear a copy that a set needs: a call after the disk error made the
    /// need, so nobody judged that loss.
    fn spare_needed_copy(&mut self, ip: IpAddr, before: &BTreeMap<String, Vec<bool>>) {
        let breaks = before
            .keys()
            .any(|name| self.newly_loses(name, ip, before) && self.breached_unexcused(name));
        if breaks && let Some(machine) = self.machines.get_mut(&ip) {
            machine.live = Live::Up;
            machine.crash_keeps_cache = true;
        }
    }

    /// Whether `ip`'s copy of the shard `name` loses something now that it
    /// did not lose `before` ([`losses`](Self::losses) of each shard).
    fn newly_loses(&self, name: &str, ip: IpAddr, before: &BTreeMap<String, Vec<bool>>) -> bool {
        let (Some(was), Some(shard)) = (before.get(name), self.shards.get(name)) else {
            return false;
        };
        self.losses(shard, ip)
            .iter()
            .zip(was)
            .any(|(now, was)| *now && !*was)
    }

    /// For the whole copy, then each record at stake: whether `ip`'s copy
    /// of `shard` loses it.
    fn losses(&self, shard: &Shard, ip: IpAddr) -> Vec<bool> {
        let live = self.live(ip);
        std::iter::once(None)
            .chain(shard.at_stake().into_iter().map(Some))
            .map(|id| shard.lost_of(ip, live, id))
            .collect()
    }

    /// The sets below their rule that no fault of the code explains:
    /// `(shard, set, keeps, of, needs)`. A fault the engine admits never
    /// puts a set there. A fault the code causes itself
    /// ([`record`](Self::record), a declaration, a copy listed empty or
    /// damaged) excuses only the copies it lost: the set is counted again
    /// as if they were kept, and a set still below its rule then is a fault
    /// that nobody judged.
    pub fn unexplained_breaches(&mut self) -> Vec<(String, usize, usize, usize, usize)> {
        let below = self.below_rule();
        let mut excused = std::mem::take(&mut self.self_caused);
        excused.retain(|name, machines| {
            let Some(shard) = self.shards.get(name) else {
                return false;
            };
            machines.retain(|ip| self.loses_something(shard, *ip));
            !machines.is_empty() && below.iter().any(|(at, ..)| at == name)
        });
        self.self_caused = excused;
        below
            .into_iter()
            .filter(|(name, set, _, _, needs)| self.unexcused(name, *set, *needs))
            .collect()
    }

    /// Whether a set of the shard `name` is below its rule with the copies
    /// excused now counted as kept: a breach that no act of the code
    /// explains, as [`unexplained_breaches`](Self::unexplained_breaches)
    /// judges it.
    fn breached_unexcused(&self, name: &str) -> bool {
        self.below_rule()
            .iter()
            .any(|(at, set, _, _, needs)| at == name && self.unexcused(name, *set, *needs))
    }

    /// Whether the set `index` of the shard `name` keeps fewer than `needs`
    /// copies with the copies excused now counted as kept.
    fn unexcused(&self, name: &str, index: usize, needs: usize) -> bool {
        let (Some(shard), Some(machines)) = (self.shards.get(name), self.self_caused.get(name))
        else {
            return true;
        };
        shard
            .sets()
            .nth(index)
            .is_none_or(|(_, set)| self.kept_excusing(shard, set, machines) < needs)
    }

    /// Whether `ip`'s whole copy of the shard `name` is lost.
    fn loses_copy(&self, ip: IpAddr, name: &str) -> bool {
        self.shards
            .get(name)
            .is_some_and(|shard| shard.holds(ip) && shard.lost_of(ip, self.live(ip), None))
    }

    /// Whether `ip`'s copy of `shard` is lost whole, or loses a record.
    fn loses_something(&self, shard: &Shard, ip: IpAddr) -> bool {
        self.losses(shard, ip).into_iter().any(|lost| lost)
    }

    /// [`kept`](Self::kept) of `set`, with the copies of `excused` counted
    /// as kept.
    fn kept_excusing(
        &self,
        shard: &Shard,
        set: &BTreeSet<IpAddr>,
        excused: &BTreeSet<IpAddr>,
    ) -> usize {
        std::iter::once(None)
            .chain(shard.at_stake().into_iter().map(Some))
            .map(|id| {
                set.iter()
                    .filter(|ip| excused.contains(ip) || !shard.lost_of(**ip, self.live(**ip), id))
                    .count()
            })
            .min()
            .unwrap_or(0)
    }

    /// Every fault the rule allows now, in a stable order: for each machine,
    /// a reboot, a stop and a wipe, then a damage of each copy it holds.
    #[must_use]
    pub fn allowed(&self) -> Vec<Fault> {
        let mut out = Vec::new();
        for ip in self.machines.keys().copied() {
            let mut faults = vec![Fault::Reboot(ip), Fault::Stop(ip), Fault::Wipe(ip)];
            faults.extend(
                self.shards
                    .iter()
                    .filter(|(_, shard)| shard.holds(ip))
                    .map(|(name, _)| Fault::Damage(ip, name.clone())),
            );
            let exposure = self.exposure(ip);
            out.extend(
                faults
                    .into_iter()
                    .filter(|fault| self.check_with(fault, &exposure).is_ok()),
            );
        }
        out
    }

    /// Choose one allowed fault with the caller's `draw`, which answers an
    /// index in `0..n` for an `n` it is given. `None` when no fault is
    /// allowed. The engine does not apply it.
    pub fn choose(&self, draw: &mut dyn FnMut(usize) -> usize) -> Option<Fault> {
        let mut allowed = self.allowed();
        if allowed.is_empty() {
            return None;
        }
        let at = draw(allowed.len()).min(allowed.len() - 1);
        Some(allowed.swap_remove(at))
    }

    /// A crash or a wipe decided earlier landed: the machine is down until
    /// [`restarted`](Self::restarted), and after a wipe every copy it holds
    /// is empty. Report the damage the crash left on the disk with
    /// [`damaged`](Self::damaged) first: the writes that were not synced
    /// stop counting as lost here.
    pub fn crash_landed(&mut self, ip: IpAddr) {
        self.version += 1;
        let machine = self.machines.entry(ip).or_default();
        let wiped = machine.live == Live::Wiping;
        machine.wipe_admitted = false;
        machine.wipe_cancelled = false;
        machine.crash_keeps_cache = false;
        machine.crash = Crash::None;
        if machine.live != Live::Stopped {
            machine.live = Live::Down;
        }
        for shard in self.shards.values_mut() {
            if wiped && shard.holds(ip) {
                shard.copies.entry(ip).or_default().empty = true;
            }
            if let Some(copy) = shard.copies.get_mut(&ip) {
                copy.dirty = false;
            }
            if let Some(records) = shard.records.get_mut(&ip) {
                records.dirty.clear();
                if wiped {
                    records.damaged.clear();
                }
                if records.is_empty() {
                    shard.records.remove(&ip);
                }
            }
        }
    }

    /// The machine runs again, also after a stop (an explicit restart).
    pub fn restarted(&mut self, ip: IpAddr) {
        self.version += 1;
        let machine = self.machines.entry(ip).or_default();
        machine.live = Live::Up;
        machine.wipe_admitted = false;
        machine.wipe_cancelled = false;
        machine.crash_keeps_cache = false;
        machine.crash = Crash::None;
    }

    /// The disk of `ip` shows a byte keyed to a record of the shard: the
    /// code names the shard's records, and the machine's copy holds one,
    /// written since its last wipe (a wipe erases every key). An empty
    /// copy is whole again.
    pub fn keyed(&mut self, ip: IpAddr, shard: &str) {
        let name = shard;
        let Some(shard) = self.shards.get_mut(name) else {
            return;
        };
        if !shard.keyed {
            shard.keyed = true;
            self.version += 1;
        }
        if let Some(copy) = shard.copies.get_mut(&ip)
            && copy.empty
        {
            copy.empty = false;
            self.version += 1;
        }
    }

    /// Whether the code repairs damage in a copy of the shard `name` while
    /// it runs (`true`, the default), or never does (`false`: a store that
    /// checks nothing while it runs and refuses its copy at its next load
    /// once one of its records does not read). The shard remembers it. The
    /// disk reports such a copy damaged when a record is damaged or the
    /// copy is ruined, never for bytes that hold no record (the store reads
    /// around them; the storage side prices it so). A damaged copy of a
    /// shard that repairs nothing is ruined: it does not count as a copy
    /// that can heal, and a damage that strikes a copy that can heal is
    /// judged as a loss for good, as a wipe is. Damage on one record costs
    /// such a copy whole. Nothing happens for a shard that does not exist.
    pub fn set_repairs(&mut self, name: &str, repairs: bool) {
        let Some(shard) = self.shards.get_mut(name) else {
            return;
        };
        if shard.repairs == repairs {
            return;
        }
        shard.repairs = repairs;
        self.version += 1;
        if !repairs {
            for copy in shard.copies.values_mut() {
                copy.ruined = copy.damaged;
            }
        }
    }

    /// Whether the code repairs damage in a copy of the shard `name`
    /// ([`set_repairs`](Self::set_repairs)); `true` for a shard that does
    /// not exist.
    #[must_use]
    pub fn repairs(&self, name: &str) -> bool {
        self.shards.get(name).is_none_or(|shard| shard.repairs)
    }

    /// The fault as it strikes: damage on one record of a shard that
    /// repairs nothing loses the whole copy.
    fn as_struck(&self, fault: &Fault) -> Fault {
        match fault {
            Fault::Record(ip, name, _) if !self.repairs(name) => Fault::Damage(*ip, name.clone()),
            other => other.clone(),
        }
    }

    /// The disk of `ip` shows no byte keyed to a record of the shard and
    /// no file claimed for it. Once some disk showed the shard keyed (the
    /// code names its records), a copy holds the shard only where a record
    /// or a claimed file of it is: this copy is empty, whatever the calls
    /// said, and in whatever order the disks were read. A first call to a
    /// shard counts each machine it lists whole, as no disk has shown yet
    /// that the code names its records; a machine wiped before that call
    /// holds nothing, and this read is the first to tell.
    ///
    /// A set this takes below its rule is the code's own doing (it listed
    /// a copy that holds nothing), and a wipe the engine admitted in that
    /// set, judged while the copy counted whole, is cancelled as for a
    /// declaration ([`declare`](Self::declare)). A shard no disk showed
    /// keyed yet names its copies by the calls alone: nothing changes.
    /// Answers whether a whole copy turned empty.
    pub fn unkeyed(&mut self, ip: IpAddr, shard: &str) -> bool {
        let name = shard;
        let Some(shard) = self.shards.get_mut(name) else {
            return false;
        };
        if !shard.keyed || !shard.holds(ip) {
            return false;
        }
        let live = self
            .machines
            .get(&ip)
            .map_or(Live::Up, |machine| machine.live);
        let copy = shard.copies.entry(ip).or_default();
        if copy.empty {
            return false;
        }
        let paid_before = self.paid_needed_by(name);
        let Some(copy) = self.copy_mut(ip, name) else {
            return false;
        };
        // A copy lost before (damaged, stopped) loses nothing more here:
        // its loss stays as it was judged.
        let lost_before = lost(live, *copy);
        copy.empty = true;
        self.version += 1;
        if !lost_before && self.below_rule().iter().any(|(shard, ..)| shard == name) {
            self.excuse(name, [ip]);
        }
        self.cancel_wipes_needed_by(name);
        self.mark_paid_needed_by(name, &paid_before);
        true
    }

    /// The disk shows damage in the machine's copy of the shard. On the
    /// first read of a copy the code listed, the damage was there before:
    /// the code listed a damaged copy, and the shard's breach is its own.
    pub fn damaged(&mut self, ip: IpAddr, shard: &str) {
        let name = shard;
        if let Some(shard) = self.shards.get_mut(name)
            && shard.fresh.remove(&ip)
        {
            self.excuse(name, [ip]);
        }
        let repairs = self.repairs(name);
        if let Some(copy) = self.copy_mut(ip, name) {
            let ruined = copy.ruined || !repairs;
            if !copy.damaged || copy.ruined != ruined {
                copy.damaged = true;
                copy.ruined = ruined;
                self.version += 1;
            }
        }
    }

    /// The disk shows the damage repaired: the damaged sectors were
    /// rewritten, truncated or deleted.
    pub fn repaired(&mut self, ip: IpAddr, shard: &str) {
        let name = shard;
        if let Some(shard) = self.shards.get_mut(name) {
            shard.fresh.remove(&ip);
        }
        if let Some(copy) = self.copy_mut(ip, name)
            && copy.damaged
        {
            copy.damaged = false;
            copy.ruined = false;
            self.version += 1;
        }
    }

    /// The disk shows the damaged copy of `ip` with nothing to rebuild it
    /// from (`true`): two bad locations of one record, or a file of its
    /// records gone. Such a copy does not count as one that can heal. A
    /// copy that is not damaged is never ruined.
    pub fn set_ruined(&mut self, ip: IpAddr, shard: &str, ruined: bool) {
        let ruined = ruined || !self.repairs(shard);
        if let Some(copy) = self.copy_mut(ip, shard) {
            let ruined = ruined && copy.damaged;
            if copy.ruined != ruined {
                copy.ruined = ruined;
                self.version += 1;
            }
        }
    }

    /// The machine's copy of the shard holds writes that are not synced
    /// (`true`), or every write is synced (`false`). A copy that becomes
    /// dirty on a machine whose crash is decided is lost at once, with no
    /// judgement: the caller keeps such a machine from writing. A crash
    /// the code decided itself is the exception: the code runs until the
    /// kill lands, and the copy it makes dirty until then is its own loss.
    ///
    /// A machine whose wipe a declaration cancelled into a crash, and whose
    /// copy turns out dirty, counts as up again: its kill keeps the page
    /// cache, so the crash tears nothing ([`wipe_cancelled`](Self::wipe_cancelled)).
    pub fn set_dirty(&mut self, ip: IpAddr, shard: &str, dirty: bool) {
        let lost_before = self.loses_copy(ip, shard);
        if let Some(copy) = self.copy_mut(ip, shard)
            && copy.dirty != dirty
        {
            copy.dirty = dirty;
            self.version += 1;
        }
        // A write the code makes after it decided its own crash is torn by
        // that crash: the loss is the code's own, as the crash is.
        if !lost_before
            && self.loses_copy(ip, shard)
            && self
                .machines
                .get(&ip)
                .is_some_and(|machine| machine.crash == Crash::Own)
            && self.below_rule().iter().any(|(name, ..)| name == shard)
        {
            self.excuse(shard, [ip]);
        }
        if dirty
            && let Some(machine) = self.machines.get_mut(&ip)
            && machine.wipe_cancelled
            && machine.live == Live::Crashing
        {
            machine.live = Live::Up;
            self.version += 1;
        }
    }

    /// Take `ip` out of the members of the shard `name` (a group that
    /// shrinks: a retired machine). Nothing happens for a shard that does
    /// not exist.
    pub fn remove_member(&mut self, name: &str, ip: IpAddr) {
        self.version += 1;
        if let Some(shard) = self.shards.get_mut(name) {
            for set in &mut shard.sets {
                set.remove(&ip);
            }
            shard.copies.remove(&ip);
            shard.records.remove(&ip);
            shard.fresh.remove(&ip);
        }
    }

    /// A number that grows with every change of the state.
    #[must_use]
    pub fn version(&self) -> u64 {
        self.version
    }

    /// The records of the machine's copy of the shard that the disk shows
    /// lost on their own, while the rest of the copy is whole. A record
    /// that becomes dirty on a machine whose crash is decided is lost at
    /// once, as for [`set_dirty`](Self::set_dirty).
    pub fn set_records(&mut self, ip: IpAddr, shard: &str, records: Records) {
        let name = shard;
        if let Some(shard) = self.shards.get_mut(name) {
            // As for a whole copy: records damaged on the first read of a
            // copy the code listed were damaged before it listed them.
            if !records.damaged.is_empty() && shard.fresh.remove(&ip) {
                self.self_caused
                    .entry(name.to_string())
                    .or_default()
                    .insert(ip);
            }
            if records.is_empty() {
                shard.records.remove(&ip);
            } else {
                shard.records.insert(ip, records);
            }
        }
    }

    /// The machine's copy of a declared shard; `None` for a shard that is
    /// not declared, whose copies nothing protects.
    fn copy_mut(&mut self, ip: IpAddr, shard: &str) -> Option<&mut Copy> {
        self.shards
            .get_mut(shard)
            .map(|shard| shard.copies.entry(ip).or_default())
    }
}

/// Whether one record of a copy whose other records are whole is lost.
fn record_lost(live: Live, records: Option<&Records>, id: u64) -> bool {
    records.is_some_and(|records| {
        records.damaged.contains(&id) || (live == Live::Crashing && records.dirty.contains(&id))
    })
}

/// Whether `fault` is damage that heals on the copy of shard `name`: damage
/// of that shard, which the code repairs while it runs. On a copy damaged
/// already it is no fault that takes the copy (the copy is lost), and
/// `breaks_healable` judges it.
fn heals(fault: &Fault, name: &str, shard: &Shard) -> bool {
    shard.repairs
        && matches!(fault, Fault::Damage(_, target) | Fault::Record(_, target, _) if target == name)
}

/// Whether a machine in this state runs: neither down nor going down. A
/// copy on a machine that does not run is not lost (a reboot is a pause),
/// but only damage that heals counts on it (see
/// `Engine::available_besides`).
fn runs(live: Live) -> bool {
    matches!(live, Live::Up | Live::Wiping)
}

/// Whether a copy in this state is lost.
fn lost(live: Live, copy: Copy) -> bool {
    matches!(live, Live::Stopped | Live::Wiping)
        || copy.empty
        || copy.damaged
        || (live == Live::Crashing && copy.dirty)
}

/// The machine's liveness and the copy of `shard` after `fault`.
fn effect(fault: &Fault, shard: &str, live: Live, copy: Copy) -> (Live, Copy) {
    match fault {
        Fault::Reboot(_) => (Live::Crashing, copy),
        Fault::Stop(_) => (Live::Stopped, copy),
        Fault::Wipe(_) => (Live::Wiping, copy),
        Fault::Damage(_, target) if target == shard => (
            live,
            Copy {
                damaged: true,
                ..copy
            },
        ),
        Fault::Damage(..) | Fault::Record(..) => (live, copy),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([10, 0, 1, last])
    }

    #[test]
    fn aim_names_the_edge_a_faulted_machine_and_a_move() {
        let mut engine = engine(5);
        engine
            .declare(
                "t",
                Some(Keep::Majority),
                [ip(1), ip(2), ip(3), ip(4), ip(5)],
                None,
            )
            .expect("rule");
        let first = engine.aim(&Fault::Wipe(ip(1))).expect("room for two");
        assert_eq!(first.cost, Cost::Copy, "room 2 to 1 is not yet the edge");
        engine.apply(&Fault::Wipe(ip(1))).expect("room");
        let edge = engine.aim(&Fault::Wipe(ip(4))).expect("room for one more");
        assert_eq!(edge.cost, Cost::Edge, "t goes to room 0");
        assert!(!edge.faulted);
        let piled = engine.aim(&Fault::Damage(ip(1), "t".into())).expect("free");
        assert!(piled.faulted, "the copy on 1 is already lost");
        assert_eq!(piled.cost, Cost::Free, "a lost copy costs nothing more");
        engine
            .declare(
                "s",
                Some(Keep::Majority),
                [ip(2), ip(3)],
                Some(vec![ip(2), ip(5)]),
            )
            .expect("move");
        assert!(engine.aim(&Fault::Reboot(ip(5))).expect("reboot").moving);
    }

    #[test]
    fn quorums_list_the_sets_with_their_machines_up() {
        let mut engine = engine(3);
        engine
            .declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule");
        engine.apply(&Fault::Reboot(ip(1))).expect("a pause");
        let quorums = engine.quorums();
        assert_eq!(
            quorums,
            vec![Quorum {
                shard: "s".into(),
                up: vec![ip(2), ip(3)],
                needs: 2,
            }]
        );
        engine.apply(&Fault::Reboot(ip(2))).expect("a pause too");
        assert!(engine.quorums().is_empty(), "too few up to take down");
    }

    #[test]
    fn a_breach_is_unexplained_unless_the_code_caused_it() {
        let mut engine = engine(3);
        engine
            .declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule");
        for m in 1..=3 {
            engine.repaired(ip(m), "s");
        }
        engine.damaged(ip(1), "s");
        engine.damaged(ip(2), "s");
        assert_eq!(
            engine.unexplained_breaches(),
            vec![("s".to_string(), 0, 1, 3, 2)],
            "damage nobody judged put s below its rule"
        );
        engine.repaired(ip(1), "s");
        engine.repaired(ip(2), "s");
        engine.record(&Fault::Stop(ip(1)));
        engine.record(&Fault::Stop(ip(2)));
        assert_eq!(
            engine.unexplained_breaches(),
            Vec::new(),
            "the code stopped its own machines"
        );
        engine.restarted(ip(1));
        engine.restarted(ip(2));
        assert_eq!(engine.unexplained_breaches(), Vec::new());
        engine.damaged(ip(1), "s");
        engine.damaged(ip(3), "s");
        assert_eq!(
            engine.unexplained_breaches().len(),
            1,
            "back within its rule, the shard is judged again"
        );
        engine
            .declare("t", Some(Keep::Majority), [ip(4), ip(5), ip(6)], None)
            .expect("rule");
        engine.record(&Fault::Stop(ip(4)));
        assert_eq!(
            engine.unexplained_breaches().len(),
            1,
            "a self-crash on another shard excuses nothing on s"
        );
    }

    #[test]
    fn a_self_caused_loss_excuses_only_its_own_copy() {
        let mut engine = engine(3);
        engine
            .declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule");
        for m in 1..=3 {
            engine.repaired(ip(m), "s");
        }
        engine.record(&Fault::Stop(ip(1)));
        engine.record(&Fault::Stop(ip(2)));
        assert_eq!(engine.unexplained_breaches(), Vec::new(), "the code's own");
        engine.damaged(ip(3), "s");
        assert_eq!(
            engine.unexplained_breaches(),
            vec![("s".to_string(), 0, 0, 3, 2)],
            "damage nobody judged on another member is not excused"
        );
    }

    #[test]
    fn a_crash_paid_by_a_disk_error_excuses_nothing() {
        let mut engine = engine(3);
        engine
            .declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule");
        for m in 1..=3 {
            engine.repaired(ip(m), "s");
        }
        engine.set_dirty(ip(1), "s", true);
        engine
            .check(&Fault::Reboot(ip(1)))
            .expect("all clean: a crash");
        engine.crash_paid(ip(1));
        assert!(
            engine.check(&Fault::Wipe(ip(2))).is_err(),
            "the paid crash is decided by the code: no fault counts on its copy"
        );
        engine.record(&Fault::Reboot(ip(1)));
        assert_eq!(engine.unexplained_breaches(), Vec::new());
        // Damage nobody judged on a second copy: the paid crash excuses
        // nothing, so the breach shows.
        engine.damaged(ip(2), "s");
        assert_eq!(
            engine.unexplained_breaches(),
            vec![("s".to_string(), 0, 1, 3, 2)],
            "the paid crash is the engine's: it hides no breach"
        );
    }

    /// Machine 1 takes a disk error at the price of its crash while the
    /// shard keeps a majority of its three copies, then the code moves the
    /// shard to a rule that `keep` gives.
    fn paid_crash_then_a_call(keep: Keep) -> Engine {
        let mut engine = engine(3);
        engine
            .declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule");
        for m in 1..=3 {
            engine.repaired(ip(m), "s");
        }
        engine
            .check_crash_error(ip(1))
            .expect("two of three copies stay");
        engine.crash_paid(ip(1));
        engine
            .declare("s", Some(keep), [ip(1), ip(2), ip(3)], None)
            .expect("rule");
        engine.set_dirty(ip(1), "s", true);
        engine
    }

    #[test]
    fn a_paid_crash_tears_no_copy_that_a_later_call_needs() {
        let mut engine = paid_crash_then_a_call(Keep::All);
        for fault in [Fault::Wipe(ip(2)), Fault::Damage(ip(3), "s".into())] {
            assert!(
                engine.check(&fault).is_err(),
                "a second fault on the set is still refused: {fault}"
            );
        }
        assert!(
            engine.check_crash_error(ip(2)).is_err(),
            "and so is a second disk error"
        );
        engine.record(&Fault::Reboot(ip(1)));
        assert!(engine.crash_keeps_cache(ip(1)), "the kill is a pause");
        assert_eq!(engine.unexplained_breaches(), Vec::new());
        // The crash is spared, not excused: damage nobody judged on the
        // same set still shows.
        engine.damaged(ip(2), "s");
        assert_eq!(
            engine.unexplained_breaches(),
            vec![("s".to_string(), 0, 2, 3, 3)]
        );
        engine.crash_landed(ip(1));
        assert!(!engine.crash_keeps_cache(ip(1)), "the kill landed");
    }

    #[test]
    fn a_paid_crash_that_no_later_call_needs_tears_its_copy() {
        let mut engine = paid_crash_then_a_call(Keep::Majority);
        engine.record(&Fault::Reboot(ip(1)));
        assert!(!engine.crash_keeps_cache(ip(1)));
        assert!(engine.is_lost(ip(1), "s"), "the crash tears the copy");
    }

    #[test]
    fn damage_nobody_judged_spares_no_paid_crash() {
        let mut engine = paid_crash_then_a_call(Keep::Majority);
        engine.damaged(ip(2), "s");
        // The code repeats its call: the damage made the need, not the call.
        engine
            .declare("s", None, [ip(1), ip(2), ip(3)], None)
            .expect("rule");
        engine.record(&Fault::Reboot(ip(1)));
        assert!(!engine.crash_keeps_cache(ip(1)));
        assert_eq!(
            engine.unexplained_breaches(),
            vec![("s".to_string(), 0, 1, 3, 2)],
            "the breach shows"
        );
    }

    #[test]
    fn a_paid_crash_does_not_cover_a_stop() {
        let mut engine = engine(3);
        engine
            .declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule");
        for m in 1..=3 {
            engine.repaired(ip(m), "s");
        }
        engine.crash_paid(ip(1));
        engine.record(&Fault::Stop(ip(2)));
        engine.record(&Fault::Stop(ip(1)));
        assert_eq!(
            engine.unexplained_breaches(),
            Vec::new(),
            "two stops the code chose: each excuses its own copy"
        );
    }

    #[test]
    fn a_fault_on_a_copy_lost_before_excuses_nothing() {
        for own in [true, false] {
            let mut engine = engine(3);
            engine
                .declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
                .expect("rule");
            for m in 1..=3 {
                engine.repaired(ip(m), "s");
            }
            engine
                .apply(&Fault::Damage(ip(1), "s".into()))
                .expect("two of three kept");
            engine.damaged(ip(2), "s");
            assert_eq!(engine.unexplained_breaches().len(), 1);
            if own {
                engine.record(&Fault::Stop(ip(1)));
            } else {
                engine
                    .apply(&Fault::Reboot(ip(1)))
                    .expect("a fault piles on a lost copy");
            }
            assert_eq!(
                engine.unexplained_breaches().len(),
                1,
                "own {own}: the copy was lost before, the breach stays"
            );
        }
    }

    fn engine(machines: u8) -> Engine {
        let mut engine = Engine::new();
        for last in 1..=machines {
            engine.add_machine(ip(last));
        }
        engine
    }

    #[test]
    fn every_record_may_rot_once_each_on_a_different_machine() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        let rot = |m: u8, id: u64| Fault::Record(ip(m), "s".to_string(), id);
        for (m, id) in [(1, 1), (2, 2), (3, 3)] {
            e.apply(&rot(m, id))
                .expect("a helix keeps a majority of each record");
        }
        assert!(
            e.check(&rot(2, 1)).is_err(),
            "record 1 already rots on machine 1"
        );
        assert!(
            e.check(&rot(1, 1)).is_ok(),
            "rot on a lost record costs nothing"
        );
        e.damaged(ip(3), "s");
        assert!(
            e.check(&rot(3, 1)).is_err(),
            "machine 3's copy is lost whole, but it can come back with record 1 rotten"
        );
        e.repaired(ip(3), "s");
        assert!(
            e.check(&Fault::Stop(ip(1))).is_err(),
            "stopping machine 1 loses its copy of record 2"
        );
        assert!(e.check(&rot(1, 4)).is_ok(), "a record nobody lost");
        assert_eq!(e.slack("s"), Some(0), "records 1 to 3 keep two copies each");
    }

    #[test]
    fn a_declaration_that_drops_a_needed_copy_is_the_codes_own_breach() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.apply(&Fault::Record(ip(1), "s".to_string(), 9))
            .expect("record 9 is whole on machines 2 and 3");
        // The code takes machine 2 out: record 9 keeps one clean copy of
        // the two it lists, below the majority, and no fault did it.
        e.declare("s", None, [ip(1), ip(3)], None)
            .expect("rule kept");
        assert!(!e.below_rule().is_empty(), "the set is below its rule");
        assert!(
            e.unexplained_breaches().is_empty(),
            "the code's own declaration explains it"
        );
        e.declare("s", None, [ip(1), ip(2), ip(3)], None)
            .expect("rule kept");
        assert!(e.below_rule().is_empty(), "back within the rule");
        e.apply(&Fault::Record(ip(2), "s".to_string(), 1))
            .expect("record 1 is whole on machines 1 and 3");
        e.declare("s", None, [ip(1), ip(2)], None)
            .expect("rule kept");
        assert!(
            e.unexplained_breaches().is_empty(),
            "a new drop is the code's own too"
        );
    }

    #[test]
    fn a_dirty_record_counts_under_a_decided_crash() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.set_records(
            ip(1),
            "s",
            Records {
                damaged: BTreeSet::new(),
                dirty: [7].into(),
            },
        );
        e.apply(&Fault::Record(ip(2), "s".to_string(), 7))
            .expect("record 7 is whole on machines 1 and 3");
        assert!(
            e.check(&Fault::Reboot(ip(1))).is_err(),
            "the crash may tear record 7 on machine 1"
        );
        assert!(
            e.check(&Fault::Reboot(ip(3))).is_ok(),
            "machine 3 holds nothing a crash could tear"
        );
    }

    #[test]
    fn a_group_that_grows_keeps_its_erased_copies() {
        let mut e = engine(4);
        e.declare("g", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.apply(&Fault::Wipe(ip(1))).expect("one loss fits");
        e.crash_landed(ip(1));
        e.restarted(ip(1));
        e.add_member("g", ip(4));
        assert!(e.is_lost(ip(1), "g"), "the wiped copy stays empty");
        assert_eq!(e.slack("g"), Some(0), "3 of 4 whole, a majority needs 3");
        assert_eq!(
            e.lost_copies("g"),
            [ip(1)].into(),
            "the wiped copy is the one lost"
        );
        assert!(e.lost_copies("nothing").is_empty());
    }

    #[test]
    fn a_stop_holds_down_a_machine_that_is_down() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.apply(&Fault::Reboot(ip(1)))
            .expect("a clean reboot loses nothing");
        e.crash_landed(ip(1));
        assert!(matches!(
            e.check(&Fault::Reboot(ip(1))),
            Err(Refusal::NotUp { .. })
        ));
        e.apply(&Fault::Stop(ip(1)))
            .expect("one stop keeps a majority");
        e.apply(&Fault::Stop(ip(2)))
            .expect_err("a second stop breaks the majority");
        assert!(matches!(
            e.check(&Fault::Stop(ip(1))),
            Err(Refusal::NotUp { .. })
        ));
    }

    #[test]
    fn a_majority_of_three_loses_one_copy() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        assert_eq!(e.slack("s"), Some(1));
        e.apply(&Fault::Wipe(ip(1))).expect("one loss fits");
        let refusal = e
            .check(&Fault::Wipe(ip(2)))
            .expect_err("a second loss breaks");
        assert_eq!(
            refusal.to_string(),
            "wipe of 10.0.1.2 refused: shard `s` would keep 1 clean copy of 3 and needs 2"
        );
        e.set_dirty(ip(2), "s", true);
        assert!(
            e.check(&Fault::Reboot(ip(2))).is_err(),
            "a crash would tear a second copy"
        );
        e.set_dirty(ip(2), "s", false);
        e.crash_landed(ip(1));
        assert!(e.copy(ip(1), "s").empty, "the wipe landed");
        assert!(
            e.check(&Fault::Reboot(ip(2))).is_ok(),
            "a reboot is a pause"
        );
        e.apply(&Fault::Reboot(ip(2))).expect("fits");
        e.crash_landed(ip(2));
        assert_eq!(e.slack("s"), Some(0), "a down machine keeps its copy");
    }

    #[test]
    fn only_an_added_machine_holds_a_whole_copy_again() {
        let mut e = engine(4);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.apply(&Fault::Wipe(ip(1))).expect("one loss fits");
        e.crash_landed(ip(1));
        e.restarted(ip(1));
        assert!(e.copy(ip(1), "s").empty, "the wipe landed");
        // A move that lists the wiped machine again, in the old set: it
        // stays empty, so the engine keeps the other two.
        e.declare(
            "s",
            None,
            [ip(1), ip(2), ip(3)],
            Some(vec![ip(2), ip(3), ip(4)]),
        )
        .expect("rule kept");
        assert!(
            e.copy(ip(1), "s").empty,
            "a restated machine refills nothing"
        );
        assert!(
            e.check(&Fault::Wipe(ip(2))).is_err(),
            "the old set keeps 2 of 3 only with machine 2"
        );
        // The code drops the machine, then adds it back: a new copy.
        e.declare("s", None, [ip(2), ip(3)], None)
            .expect("rule kept");
        e.declare("s", None, [ip(1), ip(2), ip(3)], None)
            .expect("rule kept");
        assert!(
            !e.copy(ip(1), "s").empty,
            "an added machine holds a whole copy"
        );
        assert_eq!(e.slack("s"), Some(1));
    }

    #[test]
    fn no_wipe_erases_a_damaged_copy_the_rule_still_needs() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        // The code's own crashes tear two copies: the set is below its
        // rule, and both copies can still heal.
        e.damaged(ip(1), "s");
        e.damaged(ip(2), "s");
        assert_eq!(e.slack("s"), Some(0));
        assert!(
            e.check(&Fault::Reboot(ip(1))).is_ok(),
            "a reboot piles on a lost copy"
        );
        e.apply(&Fault::Wipe(ip(1)))
            .expect("2 and 3 can heal, and the rule needs 2");
        e.crash_landed(ip(1));
        assert!(
            e.check(&Fault::Wipe(ip(2))).is_err(),
            "a wipe would leave one copy that can heal, and the rule needs 2"
        );
        assert!(
            e.check(&Fault::Wipe(ip(3))).is_err(),
            "nor a wipe of the whole copy"
        );
        // Machine 2 heals: the set is back within its rule, and a wipe of
        // it would take it below again.
        e.repaired(ip(2), "s");
        assert!(e.check(&Fault::Wipe(ip(2))).is_err());
        assert!(
            e.check(&Fault::Reboot(ip(2))).is_ok(),
            "a reboot is a pause"
        );
    }

    #[test]
    fn a_ruined_copy_does_not_count_as_one_that_heals() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.damaged(ip(1), "s");
        e.damaged(ip(2), "s");
        assert!(
            e.check(&Fault::Wipe(ip(2))).is_ok(),
            "1 and 3 can heal, and the rule needs 2"
        );
        e.set_ruined(ip(1), "s", true);
        assert!(e.copy(ip(1), "s").ruined);
        assert!(
            e.check(&Fault::Wipe(ip(2))).is_err(),
            "1 has nothing to rebuild from: only 3 can heal"
        );
        // The disk shows the copy rewritten: whole, and no longer ruined.
        e.repaired(ip(1), "s");
        assert!(!e.copy(ip(1), "s").ruined);
        e.set_ruined(ip(3), "s", true);
        assert!(!e.copy(ip(3), "s").ruined, "only a damaged copy is ruined");
        assert!(e.check(&Fault::Wipe(ip(2))).is_ok());
    }

    #[test]
    fn no_fault_on_a_damaged_copy_leaves_nothing_to_heal_it_from() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        // Crashes tore one header of machines 1 and 2: their copies are
        // lost, and the code repairs each from its twin header.
        e.damaged(ip(1), "s");
        e.damaged(ip(2), "s");
        assert!(
            e.check(&Fault::Damage(ip(1), "s".into())).is_ok(),
            "2 and 3 can heal: more damage piles on the lost copy"
        );
        e.apply(&Fault::Wipe(ip(2)))
            .expect("1 and 3 can heal, and the rule needs 2");
        e.crash_landed(ip(2));
        assert!(
            e.check(&Fault::Damage(ip(1), "s".into())).is_err(),
            "rot on the twin would leave only 3 to heal from"
        );
        assert!(
            e.check(&Fault::Record(ip(1), "s".into(), 7)).is_err(),
            "nor rot on one record of it"
        );
        assert!(
            e.check(&Fault::Reboot(ip(1))).is_ok(),
            "a reboot of a copy with nothing to tear is a pause"
        );
        e.set_dirty(ip(1), "s", true);
        assert!(
            e.check(&Fault::Reboot(ip(1))).is_err(),
            "a crash could tear the twin"
        );
        assert!(e.check(&Fault::Stop(ip(1))).is_ok(), "a stop tears nothing");
        // Machine 1 heals: its copy is whole, and damage is judged as on
        // any whole copy, which 3 alone cannot spare.
        e.repaired(ip(1), "s");
        e.set_dirty(ip(1), "s", false);
        assert!(e.check(&Fault::Damage(ip(1), "s".into())).is_err());
        assert!(e.check(&Fault::Reboot(ip(1))).is_ok());
    }

    /// The code lists six machines and only one holds the shard: the
    /// copies the disks show empty are the code's own doing, excused as
    /// far as the rule needs. A later call that drops the excused copies
    /// and the one clean copy, and keeps three empty ones, makes a breach
    /// of its own: no fault the engine admits explains it.
    #[test]
    fn a_call_that_breaks_an_excused_shard_is_the_codes_own() {
        let mut e = engine(6);
        let all = [ip(1), ip(2), ip(3), ip(4), ip(5), ip(6)];
        e.declare("s", Some(Keep::AtLeast(3)), all, None)
            .expect("rule given");
        e.keyed(ip(5), "s");
        for at in [1, 2, 3, 4, 6] {
            e.unkeyed(ip(at), "s");
        }
        assert!(!e.below_rule().is_empty(), "one clean copy of six");
        assert!(
            e.unexplained_breaches().is_empty(),
            "the code listed copies that hold nothing"
        );
        e.declare("s", None, [ip(1), ip(2), ip(3)], None)
            .expect("rule kept");
        assert!(
            e.unexplained_breaches().is_empty(),
            "the call dropped the copies the shard leaned on"
        );
    }

    /// The same call, made before any step check prunes the excuses, is
    /// still the code's own. A breach no act of the code explains before
    /// the call stays one after it: the call excuses nothing.
    #[test]
    fn a_call_excuses_nothing_on_a_shard_already_broken() {
        let six = |unjudged: bool| {
            let mut e = engine(6);
            let all = [ip(1), ip(2), ip(3), ip(4), ip(5), ip(6)];
            e.declare("s", Some(Keep::AtLeast(3)), all, None)
                .expect("rule given");
            e.keyed(ip(5), "s");
            for at in [1, 2, 3, 4, 6] {
                e.unkeyed(ip(at), "s");
            }
            if unjudged {
                // The clean copy is lost to damage nobody judged.
                e.repaired(ip(5), "s");
                e.damaged(ip(5), "s");
            }
            e.declare("s", None, [ip(1), ip(2), ip(3)], None)
                .expect("rule kept");
            e.unexplained_breaches()
        };
        assert!(six(false).is_empty(), "the call's own breach");
        assert!(
            !six(true).is_empty(),
            "the damage of the clean copy stays unexplained"
        );
    }

    /// The code decides its own crash while its copy is clean, and keeps
    /// writing until the kill lands: the crash tears what it wrote, a loss
    /// of the code's own. After a crash the engine admitted, the caller
    /// keeps the machine from writing, so the same loss is a fault nobody
    /// judged.
    #[test]
    fn a_write_after_the_codes_own_crash_is_its_own_loss() {
        let after = |own: bool| {
            let mut e = engine(3);
            e.declare("s", Some(Keep::All), [ip(1), ip(2), ip(3)], None)
                .expect("rule given");
            if own {
                e.record(&Fault::Reboot(ip(3)));
            } else {
                e.apply(&Fault::Reboot(ip(3))).expect("a clean reboot");
            }
            assert!(e.below_rule().is_empty(), "a clean crash takes nothing");
            e.set_dirty(ip(3), "s", true);
            assert!(!e.below_rule().is_empty(), "the crash tears the write");
            e.unexplained_breaches()
        };
        assert!(after(true).is_empty(), "the code's own crash");
        assert!(!after(false).is_empty(), "a write the caller let through");
    }

    /// A disk error the code answers with a crash is priced as a crash
    /// over unsynced writes: the code writes until the kill lands. A clean
    /// reboot of the same machine is a pause.
    #[test]
    fn a_disk_error_is_priced_as_a_crash_over_unsynced_writes() {
        let mut e = engine(3);
        e.declare("all", Some(Keep::All), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        assert!(e.check(&Fault::Reboot(ip(3))).is_ok(), "a clean reboot");
        assert!(
            matches!(e.check_crash_error(ip(3)), Err(Refusal::Rule { .. })),
            "the crash may tear the copy, and the rule needs every copy"
        );
        let mut m = engine(3);
        m.declare("most", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        assert!(m.check_crash_error(ip(3)).is_ok(), "two copies stay");
    }

    #[test]
    fn a_keyed_copy_is_whole_only_once_a_record_lands() {
        let mut e = engine(4);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        // The code names its records: some disk shows a key of `s`.
        e.keyed(ip(2), "s");
        // A spare is wiped while it holds no copy, and a move adds it.
        e.apply(&Fault::Wipe(ip(4)))
            .expect("machine 4 holds no copy");
        e.crash_landed(ip(4));
        e.declare(
            "s",
            None,
            [ip(1), ip(2), ip(3)],
            Some(vec![ip(2), ip(3), ip(4)]),
        )
        .expect("rule kept");
        assert!(
            e.copy(ip(4), "s").empty,
            "an added machine holds nothing until a record lands"
        );
        assert!(
            e.check(&Fault::Wipe(ip(2))).is_err(),
            "the next set keeps 2 of 3 only with machine 2"
        );
        // A record of `s` lands on machine 4: its copy is whole.
        e.restarted(ip(4));
        e.keyed(ip(4), "s");
        assert!(!e.copy(ip(4), "s").empty, "the disk proves the copy");
        assert!(
            e.check(&Fault::Wipe(ip(2))).is_ok(),
            "machines 3 and 4 keep the next set"
        );
        // A wiped member that writes a record again holds a copy again,
        // with no call that drops it and adds it back.
        e.apply(&Fault::Wipe(ip(3))).expect("one loss fits");
        e.crash_landed(ip(3));
        assert!(e.copy(ip(3), "s").empty, "the wipe landed");
        e.restarted(ip(3));
        e.keyed(ip(3), "s");
        assert!(!e.copy(ip(3), "s").empty, "a record landed again");
    }

    /// A copy on a machine that reboots is not lost, but only damage that
    /// heals counts on it: while the slack of a shard rests on it, a fault
    /// that takes a copy for good is refused. A clean reboot takes none, so
    /// it is still allowed: a reboot is a pause. Damage that the code
    /// repairs is allowed too: the copy is back before the code needs it.
    /// On a shard that repairs nothing, damage is a loss for good, and
    /// waits like a wipe.
    #[test]
    fn a_rebooting_copy_counts_only_for_damage_that_heals() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::AtLeast(2)), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        assert!(e.check(&Fault::Wipe(ip(3))).is_ok(), "1 and 2 keep two");
        e.apply(&Fault::Reboot(ip(2)))
            .expect("a clean reboot is a pause");
        assert!(e.below_rule().is_empty(), "machine 2's copy is not lost");
        for fault in [Fault::Wipe(ip(3)), Fault::Stop(ip(3))] {
            assert!(
                matches!(e.check(&fault), Err(Refusal::Rule { .. })),
                "{fault:?}: only machine 1 runs, and the rule needs two"
            );
        }
        for fault in [
            Fault::Damage(ip(3), "s".into()),
            Fault::Record(ip(3), "s".into(), 7),
        ] {
            assert!(
                e.check(&fault).is_ok(),
                "{fault:?}: damage that heals counts machine 2's clean copy"
            );
        }
        assert!(e.check(&Fault::Reboot(ip(3))).is_ok(), "a clean reboot");
        e.crash_landed(ip(2));
        assert!(
            e.check(&Fault::Wipe(ip(3))).is_err(),
            "machine 2 is down: a wipe still does not count on it"
        );
        assert!(
            e.check(&Fault::Damage(ip(3), "s".into())).is_ok(),
            "machine 2 is down: damage that heals counts on it"
        );
        e.set_repairs("s", false);
        for fault in [
            Fault::Damage(ip(3), "s".into()),
            Fault::Record(ip(3), "s".into(), 7),
        ] {
            assert!(
                matches!(e.check(&fault), Err(Refusal::Rule { .. })),
                "{fault:?}: damage that repairs nothing waits like a wipe"
            );
        }
        e.set_repairs("s", true);
        e.restarted(ip(2));
        assert!(e.check(&Fault::Wipe(ip(3))).is_ok(), "machine 2 is back");
    }

    /// A copy on a machine whose crash the code decided (paid) does not
    /// count even for damage that heals: the code writes until its crash
    /// lands, and the crash may tear what it writes.
    #[test]
    fn a_paid_crash_counts_for_no_damage() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::AtLeast(2)), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.crash_paid(ip(2));
        assert!(
            matches!(
                e.check(&Fault::Damage(ip(3), "s".into())),
                Err(Refusal::Rule { .. })
            ),
            "machine 2's crash is the code's own: nothing counts on it"
        );
    }

    /// A store that checks nothing while it runs (paros's matchmaker
    /// store) loses its copy for good on any damage. Damage that piles on
    /// a copy lost for now (a crash decided, writes not synced) then costs
    /// a copy that would have come back, and is judged as a wipe is.
    /// (paros journal-sim, top seed 12681487115855637178: the engine
    /// counted a damaged matchmaker store as a copy that heals, and the
    /// matchmaker pool ended with 4 clean copies of 6.)
    #[test]
    fn damage_on_a_shard_that_repairs_nothing_is_a_loss_for_good() {
        let shard = |repairs: bool| {
            let mut e = engine(4);
            e.declare(
                "s",
                Some(Keep::AtLeast(3)),
                [ip(1), ip(2), ip(3), ip(4)],
                None,
            )
            .expect("rule given");
            e.set_repairs("s", repairs);
            // Machine 1's copy is damaged; machine 2 crashes itself with
            // writes not synced, so its copy is lost for now.
            e.damaged(ip(1), "s");
            e.set_dirty(ip(2), "s", true);
            e.record(&Fault::Reboot(ip(2)));
            e
        };
        let repaired = shard(true);
        assert!(!repaired.copy(ip(1), "s").ruined, "the code repairs it");
        assert!(
            repaired.check(&Fault::Damage(ip(2), "s".into())).is_ok(),
            "machines 1, 3 and 4 heal: damage piles on a lost copy"
        );
        let mut ruined = shard(false);
        assert!(ruined.copy(ip(1), "s").ruined, "the code repairs nothing");
        assert!(
            ruined.check(&Fault::Damage(ip(2), "s".into())).is_err(),
            "only machines 3 and 4 heal: the damage would lose machine 2 for good"
        );
        assert!(
            ruined.check(&Fault::Record(ip(2), "s".into(), 7)).is_err(),
            "damage on one record loses the whole copy"
        );
        // Once machine 2 is back with its writes synced, damage on a clean
        // copy is judged by the count of clean copies, as for any shard.
        ruined.crash_landed(ip(2));
        ruined.restarted(ip(2));
        ruined.set_dirty(ip(2), "s", false);
        assert!(ruined.check(&Fault::Damage(ip(3), "s".into())).is_err());
        // A record damage the code lets through costs the copy whole.
        ruined.record(&Fault::Record(ip(3), "s".into(), 7));
        let copy = ruined.copy(ip(3), "s");
        assert!(copy.damaged && copy.ruined);
        // A repair the disk shows ends it.
        ruined.repaired(ip(3), "s");
        assert!(!ruined.copy(ip(3), "s").damaged);
        // A later call without `repairs` keeps the shard's choice.
        ruined
            .declare("s", None, [ip(1), ip(2), ip(3), ip(4)], None)
            .expect("rule kept");
        assert!(!ruined.repairs("s"));
    }

    #[test]
    fn a_listed_copy_with_no_key_of_a_keyed_shard_is_empty() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        assert!(
            !e.unkeyed(ip(1), "s"),
            "no disk showed a key: the calls name the copies"
        );
        assert!(!e.copy(ip(1), "s").empty);
        e.keyed(ip(2), "s");
        assert!(e.unkeyed(ip(1), "s"), "the shard is keyed now");
        assert!(e.copy(ip(1), "s").empty, "no record of `s` on machine 1");
        assert!(!e.unkeyed(ip(1), "s"), "already empty");
        assert!(
            e.check(&Fault::Wipe(ip(2))).is_err(),
            "machines 2 and 3 keep the set"
        );
        // Taking the set below its rule this way is the code's own doing.
        e.unkeyed(ip(3), "s");
        assert!(!e.below_rule().is_empty(), "one copy of three");
        assert!(
            e.unexplained_breaches().is_empty(),
            "the code listed copies that hold nothing"
        );
        e.keyed(ip(1), "s");
        e.keyed(ip(3), "s");
        assert!(e.below_rule().is_empty(), "records landed again");
    }

    #[test]
    fn a_wiped_machine_that_moves_between_sets_stays_empty() {
        let mut e = engine(4);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.declare(
            "s",
            None,
            [ip(1), ip(2), ip(3)],
            Some(vec![ip(2), ip(3), ip(4)]),
        )
        .expect("rule kept");
        e.apply(&Fault::Wipe(ip(4))).expect("one loss in next fits");
        e.crash_landed(ip(4));
        e.restarted(ip(4));
        // The move ends: machine 4 goes from `next` to `members`, listed by
        // both calls, so it stays empty.
        e.declare("s", None, [ip(2), ip(3), ip(4)], None)
            .expect("rule kept");
        assert!(
            e.copy(ip(4), "s").empty,
            "a machine both calls list keeps its copy"
        );
        assert!(
            e.check(&Fault::Wipe(ip(2))).is_err(),
            "the set keeps 2 of 3 only with machine 2"
        );
    }

    #[test]
    fn faults_pile_up_on_a_lost_copy() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.apply(&Fault::Damage(ip(1), "s".into())).expect("fits");
        e.apply(&Fault::Wipe(ip(1)))
            .expect("free: the copy is lost");
    }

    #[test]
    fn a_declaration_without_keep_keeps_the_rule() {
        let mut e = engine(4);
        assert!(e.declare("s", None, [ip(1)], None).is_err());
        e.declare("s", Some(Keep::All), [ip(1), ip(2)], None)
            .expect("rule given");
        e.declare("s", None, [ip(2), ip(3)], None)
            .expect("rule remembered");
        assert!(e.check(&Fault::Wipe(ip(3))).is_err());
        assert!(e.check(&Fault::Wipe(ip(1))).is_ok(), "1 left the shard");
    }

    #[test]
    fn a_move_needs_both_sets() {
        let mut e = engine(4);
        e.declare(
            "s",
            Some(Keep::Majority),
            [ip(1), ip(2), ip(3)],
            Some(vec![ip(2), ip(3), ip(4)]),
        )
        .expect("rule given");
        e.apply(&Fault::Wipe(ip(1))).expect("old set keeps 2");
        let refusal = e.check(&Fault::Wipe(ip(2))).expect_err("old set breaks");
        assert!(matches!(refusal, Refusal::Rule { set: 0, .. }));
        e.apply(&Fault::Wipe(ip(4))).expect("new set keeps 2");
    }

    #[test]
    fn a_crash_on_its_way_counts_dirty_copies() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.set_dirty(ip(1), "s", true);
        e.apply(&Fault::Reboot(ip(1))).expect("fits");
        assert_eq!(e.slack("s"), Some(0));
        assert!(e.check(&Fault::Damage(ip(2), "s".into())).is_err());
        assert!(
            e.check(&Fault::Reboot(ip(2))).is_ok(),
            "a clean copy reboots"
        );
        e.crash_landed(ip(1));
        assert_eq!(e.slack("s"), Some(1), "the disk showed no damage");
    }

    #[test]
    fn a_declaration_before_a_wipe_lands_does_not_bring_the_copy_back() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.apply(&Fault::Wipe(ip(1))).expect("fits");
        e.declare("s", None, [ip(1), ip(2), ip(3)], None)
            .expect("rule kept");
        e.crash_landed(ip(1));
        e.restarted(ip(1));
        assert!(
            e.is_lost(ip(1), "s"),
            "the wipe erased the copy when it landed"
        );
        assert_eq!(e.slack("s"), Some(0));
    }

    #[test]
    fn a_declaration_that_needs_a_copy_cancels_its_wipe() {
        let mut e = engine(2);
        e.declare("s", Some(Keep::Majority), [ip(1)], None)
            .expect("rule given");
        e.apply(&Fault::Wipe(ip(2)))
            .expect("machine 2 holds no copy");
        // The code books machine 2 before the wipe lands: the move needs
        // both copies.
        e.declare("s", None, [ip(1)], Some(vec![ip(1), ip(2)]))
            .expect("rule kept");
        assert!(e.wipe_cancelled(ip(2)), "the wipe would break the move");
        assert_eq!(e.live(ip(2)), Live::Crashing);
        assert!(!e.is_lost(ip(2), "s"), "a clean copy survives a crash");
        assert_eq!(e.below_rule(), Vec::new(), "the move keeps both copies");
        e.crash_landed(ip(2));
        assert!(!e.wipe_cancelled(ip(2)), "the crash landed");
        assert!(!e.copy(ip(2), "s").empty, "the crash kept the disk");
        e.restarted(ip(2));
        assert_eq!(e.slack("s"), Some(0));
    }

    #[test]
    fn a_cancelled_wipe_on_a_dirty_copy_keeps_the_page_cache() {
        let mut e = engine(2);
        e.declare("s", Some(Keep::Majority), [ip(1)], None)
            .expect("rule given");
        e.apply(&Fault::Wipe(ip(2)))
            .expect("machine 2 holds no copy");
        e.declare("s", None, [ip(1)], Some(vec![ip(1), ip(2)]))
            .expect("rule kept");
        assert_eq!(e.live(ip(2)), Live::Crashing);
        // The disk shows writes of machine 2 that are not synced: a crash
        // would tear them, so the kill keeps the page cache.
        e.set_dirty(ip(2), "s", true);
        assert!(e.wipe_cancelled(ip(2)));
        assert_eq!(e.live(ip(2)), Live::Up, "the kill is a pause");
        assert_eq!(e.below_rule(), Vec::new(), "the move keeps both copies");
    }

    #[test]
    fn the_codes_own_wipe_after_a_cancel_is_not_cancelled() {
        let mut e = engine(2);
        e.declare("s", Some(Keep::Majority), [ip(1)], None)
            .expect("rule given");
        e.apply(&Fault::Wipe(ip(2)))
            .expect("machine 2 holds no copy");
        e.declare("s", None, [ip(1)], Some(vec![ip(1), ip(2)]))
            .expect("rule kept");
        assert!(e.wipe_cancelled(ip(2)));
        e.record(&Fault::Wipe(ip(2)));
        assert!(!e.wipe_cancelled(ip(2)), "the code wipes its own machine");
        assert_eq!(e.live(ip(2)), Live::Wiping);
    }

    #[test]
    fn a_declaration_cancels_a_wipe_of_a_copy_that_comes_back_with_its_records() {
        let mut e = engine(2);
        e.declare("s", Some(Keep::Majority), [ip(1)], None)
            .expect("rule given");
        // The code names its records: an added machine holds nothing until
        // one lands on its disk.
        e.keyed(ip(1), "s");
        e.apply(&Fault::Wipe(ip(2)))
            .expect("machine 2 holds no copy");
        e.declare("s", None, [ip(1)], Some(vec![ip(1), ip(2)]))
            .expect("rule kept");
        assert!(e.copy(ip(2), "s").empty, "no record landed yet");
        assert!(
            e.wipe_cancelled(ip(2)),
            "a wipe would take the disk the records will land on"
        );
        e.crash_landed(ip(2));
        e.restarted(ip(2));
        e.keyed(ip(2), "s");
        assert_eq!(e.slack("s"), Some(0), "the move holds both copies");
    }

    #[test]
    fn a_declaration_with_room_keeps_a_decided_wipe() {
        let mut e = engine(4);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.apply(&Fault::Wipe(ip(4)))
            .expect("machine 4 holds no copy");
        e.declare(
            "s",
            None,
            [ip(1), ip(2), ip(3)],
            Some(vec![ip(2), ip(3), ip(4)]),
        )
        .expect("rule kept");
        assert!(!e.wipe_cancelled(ip(4)), "the next set keeps 2 of 3");
        assert_eq!(e.live(ip(4)), Live::Wiping);
    }

    #[test]
    fn a_declaration_never_cancels_the_codes_own_wipe() {
        let mut e = engine(2);
        e.declare("s", Some(Keep::Majority), [ip(1)], None)
            .expect("rule given");
        e.record(&Fault::Wipe(ip(2)));
        e.declare("s", None, [ip(1)], Some(vec![ip(1), ip(2)]))
            .expect("rule kept");
        assert!(!e.wipe_cancelled(ip(2)), "the code wiped its own machine");
        assert_eq!(e.live(ip(2)), Live::Wiping);
    }

    #[test]
    fn a_recorded_reboot_does_not_undo_a_stop() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.record(&Fault::Stop(ip(1)));
        e.record(&Fault::Reboot(ip(1)));
        assert_eq!(e.live(ip(1)), Live::Stopped);
    }

    #[test]
    fn a_recorded_fault_is_not_judged() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::All), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.record(&Fault::Stop(ip(1)));
        assert_eq!(e.below_rule().len(), 1);
        e.restarted(ip(1));
        assert_eq!(e.below_rule(), Vec::new());
    }

    #[test]
    fn damage_on_a_copy_before_the_code_lists_it_is_the_codes() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::All), [ip(1), ip(2)], None)
            .expect("rule given");
        e.repaired(ip(1), "s");
        e.repaired(ip(2), "s");
        e.declare("s", None, [ip(1), ip(2), ip(3)], None)
            .expect("rule kept");
        e.damaged(ip(3), "s");
        assert_eq!(e.below_rule().len(), 1, "the new copy holds old damage");
        assert_eq!(
            e.unexplained_breaches(),
            Vec::new(),
            "the code listed a damaged copy"
        );
        e.repaired(ip(3), "s");
        assert_eq!(e.unexplained_breaches(), Vec::new(), "back within its rule");
        e.damaged(ip(1), "s");
        assert_eq!(
            e.unexplained_breaches().len(),
            1,
            "damage on a copy read since it was listed is nobody's own"
        );
    }

    #[test]
    fn a_limited_machine_takes_only_its_kinds() {
        let mut e = engine(1);
        e.limit(ip(1), &[Kind::Reboot]);
        assert_eq!(e.allowed(), vec![Fault::Reboot(ip(1))]);
    }
}

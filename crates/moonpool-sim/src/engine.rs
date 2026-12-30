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
//!
//! # Who lost a copy
//!
//! The engine keeps, for each lost copy and each lost record, who lost it,
//! set when it is lost and kept until it is back:
//!
//! - **the engine**: a fault it admitted, also when the loss lands later (a
//!   decided wipe, a crash over a dirty copy, a crash that a disk error
//!   paid for, damage the caller judged and a later read shows,
//!   `Engine::expect_damage`);
//! - **the code**: its own crash and what that crash tears
//!   (`Engine::expect_torn`), a write after it decided that crash, a copy it
//!   listed empty or damaged, when the rule has no room for the
//!   loss. A loss of the code that fits uses the room, as a fault the
//!   engine admits does, so it can hide no later one;
//! - **nobody**: any other damage a disk shows.
//!
//! A declaration that takes a set below its rule rests on losses that the
//! engine admitted before it: they become the code's own
//! ([`Engine::declare`]). A loss of nobody stays one. A set is in a breach
//! that nobody explains when the copies it keeps, plus the copies its code
//! lost, are fewer than its rule needs ([`Engine::unexplained_breaches`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::IpAddr;
use std::ops::Range;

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
    /// The records that a [`damaged`](Self::damaged) one holds too.
    pub damaged_spans: BTreeSet<Span>,
    /// The records that a [`dirty`](Self::dirty) one holds too.
    pub dirty_spans: BTreeSet<Span>,
}

/// The records that one record holds beside itself
/// ([`moonpool_buggify::record::Stands`]): a copy that lost the record `by`
/// lost each of them. A copy can lose too many of them to list, so the
/// engine judges a span on the records where the losses change
/// (`Shard::turns`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Span {
    by: u64,
    from: u64,
    to: u64,
}

impl Span {
    /// The record `by` holds each of `ids` too.
    #[must_use]
    pub fn new(by: u64, ids: std::ops::Range<u64>) -> Self {
        Self {
            by,
            from: ids.start,
            to: ids.end,
        }
    }

    /// Its first record and the one after its last.
    pub(crate) fn turns(&self) -> [u64; 2] {
        [self.from, self.to]
    }

    /// Whether `id` is one of the records.
    pub(crate) fn holds(&self, id: u64) -> bool {
        (self.from..self.to).contains(&id)
    }
}

/// A part of a copy that is lost, for who lost it ([`Shard::settle`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Loss {
    /// The whole copy. A part with no entry of its own is lost with it.
    Whole,
    /// The records from the first up to the second, which a lost record
    /// holds. These ranges of one copy never meet.
    Held(u64, u64),
    /// One record that is lost itself.
    Record(u64),
}

/// What a copy lost just now, for the question who took it
/// ([`Shard::settle`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Taken {
    /// The whole copy.
    Whole,
    /// A record that is lost itself.
    Record(u64),
    /// What the damaged record holds.
    HeldBy(u64),
    /// What only a write that a crash tears holds.
    Torn,
}

impl Taken {
    /// Whether it is lost by one of the `damaged` records.
    fn by_damage(self, damaged: &BTreeSet<u64>) -> bool {
        match self {
            Self::Whole | Self::Torn => false,
            Self::Record(id) | Self::HeldBy(id) => damaged.contains(&id),
        }
    }
}

impl Loss {
    /// Whether it is a range of held records with `id` in it.
    fn holds(self, id: u64) -> bool {
        matches!(self, Self::Held(from, to) if (from..to).contains(&id))
    }

    /// Its first record and the one after its last (`None`: the whole copy).
    fn turns(self) -> [Option<u64>; 2] {
        match self {
            Self::Whole => [None; 2],
            Self::Held(from, to) => [Some(from), Some(to)],
            Self::Record(id) => [Some(id), id.checked_add(1)],
        }
    }
}

/// The parts of `ids` that no range of `parts` holds.
fn besides(ids: Range<u64>, parts: &BTreeMap<Loss, Cause>) -> Vec<Loss> {
    let mut left = Vec::new();
    let mut from = ids.start;
    for loss in parts.keys() {
        if let Loss::Held(start, end) = *loss
            && end > from
            && start < ids.end
        {
            if start > from {
                left.push(Loss::Held(from, start));
            }
            from = end;
        }
    }
    if from < ids.end {
        left.push(Loss::Held(from, ids.end));
    }
    left
}

/// What one read of a disk shows for the machine's copy of a shard
/// ([`Engine::copy_read`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyRead {
    /// The whole copy is damaged.
    pub damaged: bool,
    /// The damage left nothing to rebuild the copy from.
    pub ruined: bool,
    /// The copy holds writes that are not synced.
    pub dirty: bool,
    /// The records lost on their own, while the rest of the copy is whole.
    pub records: Records,
    /// Among what is damaged, the whole copy (`None`) or the records that
    /// are lost only because the code itself says that it holds a record of
    /// which a part never landed (`record::Location::kept`). No fault
    /// damaged them now: they are an act of the code.
    pub holed: BTreeSet<Option<u64>>,
}

impl Records {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Every span, of a damaged record or of a write not synced.
    fn spans(&self) -> impl Iterator<Item = &Span> {
        self.damaged_spans.iter().chain(&self.dirty_spans)
    }

    /// The spans of the records that are lost, on a machine that is `live`.
    fn lost_spans(&self, live: Live) -> impl Iterator<Item = &Span> {
        let torn = (live == Live::Crashing).then_some(&self.dirty_spans);
        self.damaged_spans.iter().chain(torn.into_iter().flatten())
    }
}

#[derive(Debug, Clone, Default)]
struct Machine {
    live: Live,
    /// The wipe decided for the machine, until its kill lands.
    wipe: Wipe,
    /// The code itself caused the last fault that took the machine down.
    own: bool,
    /// The kinds the machine's group allows; `None` for every kind.
    kinds: Option<BTreeSet<Kind>>,
    /// Who pays for the crash the code causes itself ([`Crash`]).
    crash: Crash,
}

/// The wipe decided for a machine, until its kill lands. It is kept apart
/// from [`Live`]: the kill erases the disk also when the machine was stopped
/// or crashed since.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Wipe {
    /// No wipe is decided.
    #[default]
    None,
    /// The engine admitted it ([`Engine::apply`]): a declaration that needs
    /// a copy of the machine may cancel it.
    Admitted,
    /// It lands whatever is declared: the code caused it itself, or the
    /// machine was stopped before it.
    Firm,
    /// A declaration cancelled it: the kill keeps the disk
    /// ([`Engine::wipe_cancelled`]).
    Cancelled,
}

/// Who lost a copy, or a record of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// A fault the engine admitted, or an act of the code that the rule had
    /// room for: either uses the room.
    Judged,
    /// An act of the code that the rule had no room for: its loss counts as
    /// a kept copy when a breach needs an explanation.
    Code,
    /// Damage that no fault admitted.
    Nobody,
}

/// Who pays for a crash of a machine that the code causes itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Crash {
    /// No such crash is pending.
    #[default]
    None,
    /// The engine admitted a disk error on the machine with the price of
    /// the crash it can cause ([`Engine::crash_paid`]): the crash that the
    /// code then causes itself is the engine's in these shards, whose rule
    /// holds without the machine. In any other shard it is the code's own.
    Paid(BTreeSet<String>),
    /// The code decided the crash ([`Engine::record`]) and keeps running
    /// until the kill lands: a write it makes until then is torn by its own
    /// crash, except in these shards, which a disk error paid for.
    Decided(BTreeSet<String>),
}

impl Crash {
    /// Whether a disk error paid for the crash in the shard `name`, and the
    /// crash did not land.
    fn paid_for(&self, name: &str) -> bool {
        match self {
            Self::None => false,
            Self::Paid(shards) | Self::Decided(shards) => shards.contains(name),
        }
    }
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
    /// The machines the code listed whose copy never held a record since.
    unborn: BTreeSet<IpAddr>,
    /// The records of each copy that are lost on their own.
    records: BTreeMap<IpAddr, Records>,
    /// Whether the code names the shard's records with `record!`: the
    /// disk of a member showed a byte keyed to it.
    keyed: bool,
    /// Whether the code repairs damage in a copy of the shard while it
    /// runs ([`Engine::set_repairs`]). When it does not, any damage loses
    /// the copy for good: a damaged copy is ruined.
    repairs: bool,
    /// Who lost each part of a copy that is lost now.
    causes: BTreeMap<(IpAddr, Loss), Cause>,
    /// The copies whose disk may show damage that was judged already, with
    /// who caused it ([`Engine::expect_damage`]).
    expected: BTreeMap<IpAddr, Cause>,
}

impl Shard {
    /// A shard with the rule `keep` that lists no machine yet.
    fn new(keep: Keep) -> Self {
        Self {
            keep,
            sets: vec![BTreeSet::new()],
            copies: BTreeMap::new(),
            fresh: BTreeSet::new(),
            unborn: BTreeSet::new(),
            records: BTreeMap::new(),
            keyed: false,
            repairs: true,
            causes: BTreeMap::new(),
            expected: BTreeMap::new(),
        }
    }

    /// Who caused damage that a read of `ip`'s disk shows now. On the first
    /// read of a copy the code listed, it was there before the call.
    fn damage_cause(&mut self, ip: IpAddr) -> Cause {
        if self.fresh.remove(&ip) {
            // The whole read shows what was there before the call.
            if let Some(expected) = self.expected.get_mut(&ip) {
                *expected = Cause::Code;
            }
            return Cause::Code;
        }
        self.expected.get(&ip).copied().unwrap_or(Cause::Nobody)
    }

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

    /// Who lost `ip`'s copy of the record `id` (`None`: the whole copy): the
    /// first loss that took it.
    fn cause_of(&self, ip: IpAddr, id: Option<u64>) -> Option<Cause> {
        let record = id.and_then(|id| {
            let mut parts = self
                .causes
                .range((ip, Loss::Whole)..)
                .take_while(|((at, _), _)| *at == ip);
            let held = parts.find(|((_, loss), _)| loss.holds(id));
            held.map(|(_, cause)| cause)
                .or_else(|| self.causes.get(&(ip, Loss::Record(id))))
        });
        record
            .or_else(|| self.causes.get(&(ip, Loss::Whole)))
            .copied()
    }

    /// The state of `ip`'s copy changed, with its machine `live` now: note
    /// `cause` for each loss that is new, and forget each that is back. A
    /// loss that goes on keeps its cause, also when a second fault piles on
    /// it and the first one heals. Answers the new losses of the code.
    fn settle(&mut self, ip: IpAddr, live: Live, cause: impl Fn(Taken) -> Cause) -> Vec<Loss> {
        let old: Vec<(Loss, Cause)> = (self.causes.iter())
            .filter(|((at, _), _)| *at == ip)
            .map(|((_, loss), cause)| (*loss, *cause))
            .collect();
        self.causes.retain(|(at, _), _| *at != ip);
        if !self.holds(ip) {
            return Vec::new();
        }
        let whole = lost(live, self.copies.get(&ip).copied().unwrap_or_default());
        let whole_before = (old.iter())
            .find(|(loss, _)| *loss == Loss::Whole)
            .map(|(_, cause)| *cause);
        let now = self.records.get(&ip);
        let records: BTreeSet<u64> = now
            .into_iter()
            .flat_map(|now| now.damaged.iter().chain(&now.dirty).copied())
            .filter(|id| record_lost(live, now, *id))
            .collect();
        let spans: Vec<Span> = now
            .into_iter()
            .flat_map(|now| now.lost_spans(live).cloned())
            .collect();

        // What was lost before and still is keeps its cause.
        let mut parts: BTreeMap<Loss, Cause> = BTreeMap::new();
        for (loss, by) in &old {
            match loss {
                _ if whole => {
                    parts.insert(*loss, *by);
                }
                Loss::Whole => {}
                Loss::Record(id) => {
                    if records.contains(id) {
                        parts.insert(*loss, *by);
                    }
                }
                Loss::Held(from, to) => {
                    for span in &spans {
                        let still = (*from).max(span.from)..(*to).min(span.to);
                        for part in besides(still, &parts) {
                            parts.insert(part, *by);
                        }
                    }
                }
            }
        }
        // A record lost alone that a lost record holds now too, and one that a
        // lost record held and that is damaged itself now: the first loss took
        // it.
        let first = |id: u64| {
            let held = old.iter().find(|(loss, _)| loss.holds(id));
            held.or_else(|| old.iter().find(|(loss, _)| *loss == Loss::Record(id)))
                .map(|(_, by)| *by)
                .or(whole_before)
        };
        for (loss, by) in &old {
            if let Loss::Record(id) = loss
                && spans.iter().any(|span| span.holds(*id))
            {
                for part in besides(*id..*id + 1, &parts) {
                    parts.insert(part, *by);
                }
            }
        }
        // The rest is lost now.
        let mut news = Vec::new();
        for id in records {
            parts.entry(Loss::Record(id)).or_insert_with(|| {
                first(id).unwrap_or_else(|| {
                    let by = cause(Taken::Record(id));
                    news.push((Loss::Record(id), by));
                    by
                })
            });
        }
        // The damaged records first: a torn write of the same record takes
        // only what it holds more.
        for span in &spans {
            let taken = if now.is_some_and(|now| now.damaged_spans.contains(span)) {
                Taken::HeldBy(span.by)
            } else {
                Taken::Torn
            };
            for part in besides(span.from..span.to, &parts) {
                let by = whole_before.unwrap_or_else(|| {
                    let by = cause(taken);
                    news.push((part, by));
                    by
                });
                parts.insert(part, by);
            }
        }
        if whole && whole_before.is_none() {
            let by = cause(Taken::Whole);
            parts.insert(Loss::Whole, by);
            news.push((Loss::Whole, by));
        }
        (self.causes).extend(parts.into_iter().map(|(loss, by)| ((ip, loss), by)));
        news.retain(|(_, by)| *by == Cause::Code);
        news.into_iter().map(|(loss, _)| loss).collect()
    }

    /// What a cause can be kept for: the whole copy (`None`), each record at
    /// stake, and each record where a cause begins or ends: a copy that is
    /// lost whole keeps the causes of its records, and shows no record.
    fn noted(&self) -> BTreeSet<Option<u64>> {
        std::iter::once(None)
            .chain(self.at_stake().into_iter().map(Some))
            .chain(self.causes.keys().flat_map(|(_, loss)| loss.turns()))
            .collect()
    }

    /// The records some copy shows lost on their own: each is judged apart
    /// from the whole copies. Of a span, each record where the losses can
    /// change ([`turns`](Self::turns)): the first one alone is not enough,
    /// because a copy that has lost that one can still hold the others.
    fn at_stake(&self) -> BTreeSet<u64> {
        let spans: Vec<&Span> = self.records.values().flat_map(Records::spans).collect();
        let mut ids: BTreeSet<u64> = (self.records.values())
            .flat_map(|records| records.damaged.iter().chain(&records.dirty).copied())
            .collect();
        if !spans.is_empty() {
            let mut turns = self.turns();
            turns.retain(|id| spans.iter().any(|span| span.holds(*id)));
            ids.append(&mut turns);
        }
        ids
    }

    /// The records where the copies that lost one can be others than those
    /// that lost the record before it: between two of these, every record is
    /// lost by the same copies.
    fn turns(&self) -> BTreeSet<u64> {
        let mut turns = BTreeSet::new();
        for records in self.records.values() {
            for id in records.damaged.iter().chain(&records.dirty) {
                turns.extend([Some(*id), id.checked_add(1)].into_iter().flatten());
            }
            turns.extend(records.spans().flat_map(|span| [span.from, span.to]));
        }
        turns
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
    /// A call that still takes a set below its rule (it drops a copy the
    /// others needed, or asks for more copies) is the code's own doing: it
    /// rests on losses the engine admitted before it, and those become the
    /// code's in that set. A loss that nobody judged stays one, and a call
    /// on a shard that is in a breach nobody explains explains nothing.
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
        let prices = self.prices(name);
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
        let mut shard = old.clone().unwrap_or_else(|| Shard::new(keep));
        shard.keep = keep;
        shard.sets = sets;
        let listed: Vec<IpAddr> = shard
            .sets()
            .flat_map(|(_, set)| set.iter().copied())
            .collect();
        let added: Vec<IpAddr> = listed
            .iter()
            .copied()
            .filter(|ip| old.as_ref().is_none_or(|old| !old.holds(*ip)))
            .collect();
        shard.fresh.extend(added.iter().copied());
        shard.fresh.retain(|ip| listed.contains(ip));
        shard.unborn.extend(added.iter().copied());
        shard.unborn.retain(|ip| listed.contains(ip));
        shard.causes.retain(|(ip, _), _| listed.contains(ip));
        shard.expected.retain(|ip, _| listed.contains(ip));
        // A shard whose records the code names (`record!`): a machine this
        // call adds holds nothing until a record of the shard lands on its
        // disk ([`Engine::keyed`]). Its machine may have been wiped, and
        // its process may never write the shard again: only the disk
        // proves the copy. A shard with no record names its copies by the
        // calls alone: a machine this call adds holds a whole copy again,
        // the code put a new copy there. A machine that the last call
        // listed too keeps the copy it has, so a call that restates a set
        // never refills a wiped copy.
        for ip in &added {
            shard.copies.entry(*ip).or_default().empty = shard.keyed;
        }
        self.shards.insert(name.to_string(), shard);
        for ip in added {
            self.settle_listed(name, ip);
        }
        self.reprice(name, &prices);
        self.cancel_wipes_needed_by(name);
        self.explain_by_call(name, breached_before);
        Ok(())
    }

    /// A call of the code changed the sets or the rule of the shard `name`:
    /// each set it takes below its rule, past what the code lost before, is
    /// the code's own doing. The losses the engine admitted there become the
    /// code's; a loss of nobody stays. A shard with a breach that nobody
    /// explains before the call (`breached_before`) keeps every cause: the
    /// judgement is per shard, so that a breach in one set (a move's `next`)
    /// is not explained by a call that breaks another.
    fn explain_by_call(&mut self, name: &str, breached_before: bool) {
        if breached_before {
            self.forgive(name);
            return;
        }
        let Some(shard) = self.shards.get(name) else {
            return;
        };
        let broken: BTreeSet<IpAddr> = shard
            .sets()
            .filter(|(_, set)| self.explained(shard, set) < shard.keep.needs(set.len()))
            .flat_map(|(_, set)| set.iter().copied())
            .collect();
        if let Some(shard) = self.shards.get_mut(name) {
            for ((ip, _), cause) in &mut shard.causes {
                if *cause == Cause::Judged && broken.contains(ip) {
                    *cause = Cause::Code;
                }
            }
        }
        self.forgive(name);
    }

    /// A loss of the code explains a breach only while the breach lasts:
    /// once every set of the shard `name` that lists the copy is within its
    /// rule again, the loss is judged like any other and hides no later one.
    /// A copy whose crash is paid for does not count here: its room is
    /// taken, and a rule that rests on it breaks as that crash lands. A range
    /// of held records is judged record by record: one in breach hides no
    /// loss of another.
    fn forgive(&mut self, name: &str) {
        let Some(shard) = self.shards.get(name) else {
            return;
        };
        if !shard.causes.values().any(|cause| *cause == Cause::Code) {
            return;
        }
        let ids = shard.noted();
        let short = |ip: IpAddr, id: Option<u64>| {
            shard
                .sets()
                .filter(|(_, set)| set.contains(&ip))
                .any(|(_, set)| {
                    let firm = self.unpaid(name, set);
                    self.kept_of(shard, &firm, id) < shard.keep.needs(set.len())
                })
        };
        let turns = shard.turns();
        let cause = |short| if short { Cause::Code } else { Cause::Judged };
        let mut judged: BTreeMap<(IpAddr, Loss), Cause> = BTreeMap::new();
        for ((ip, loss), by) in &shard.causes {
            let (ip, by) = (*ip, *by);
            match *loss {
                _ if by != Cause::Code => {
                    judged.insert((ip, *loss), by);
                }
                Loss::Whole => {
                    let short = ids.iter().any(|id| short(ip, *id));
                    judged.insert((ip, *loss), cause(short));
                }
                Loss::Record(id) => {
                    judged.insert((ip, *loss), cause(short(ip, Some(id))));
                }
                Loss::Held(from, to) => {
                    // The neighbours with one answer stay one range.
                    let (mut start, mut now) = (from, short(ip, Some(from)));
                    for id in turns.range(from..to).copied() {
                        let next = short(ip, Some(id));
                        if next != now {
                            judged.insert((ip, Loss::Held(start, id)), cause(now));
                            (start, now) = (id, next);
                        }
                    }
                    judged.insert((ip, Loss::Held(start, to)), cause(now));
                }
            }
        }
        if let Some(shard) = self.shards.get_mut(name) {
            shard.causes = judged;
        }
    }

    /// The machines of `set` with no crash that a disk error paid for in the
    /// shard `name`.
    fn unpaid(&self, name: &str, set: &BTreeSet<IpAddr>) -> BTreeSet<IpAddr> {
        set.iter()
            .copied()
            .filter(|at| {
                !self
                    .machines
                    .get(at)
                    .is_some_and(|machine| machine.crash.paid_for(name))
            })
            .collect()
    }

    /// The code listed `ip` in the shard `name`, which did not hold it: a
    /// copy that is empty or damaged is the code's own loss, and one lost
    /// with its machine is lost by who took the machine down.
    fn settle_listed(&mut self, name: &str, ip: IpAddr) {
        let machine = self.machine_cause(ip, name);
        let Some(shard) = self.shards.get(name) else {
            return;
        };
        let copy = shard.copies.get(&ip).copied().unwrap_or_default();
        let damaged = shard
            .records
            .get(&ip)
            .map_or_else(BTreeSet::new, |records| records.damaged.clone());
        self.settle_copy(ip, name, |taken| {
            let listed = copy.empty || copy.damaged;
            if listed || taken.by_damage(&damaged) {
                Cause::Code
            } else {
                machine
            }
        });
    }

    /// Who lost what a machine loses while it goes down or stays down: the
    /// code when it caused the fault itself, except in the shards whose
    /// price a disk error paid.
    fn machine_cause(&self, ip: IpAddr, name: &str) -> Cause {
        match self.machines.get(&ip) {
            Some(Machine {
                crash: Crash::Decided(paid),
                ..
            }) if paid.contains(name) => Cause::Judged,
            Some(machine) if machine.own => Cause::Code,
            _ => Cause::Judged,
        }
    }

    /// The machine `ip` changed how it runs: note who lost each copy that it
    /// loses, and forget each that is back.
    fn settle_machine(&mut self, ip: IpAddr) {
        let causes: Vec<(String, Cause)> = self
            .shards
            .iter()
            .filter(|(_, shard)| shard.holds(ip))
            .map(|(name, _)| (name.clone(), self.machine_cause(ip, name)))
            .collect();
        for (name, cause) in causes {
            self.settle_copy(ip, &name, |_| cause);
        }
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
                self.machines.get(ip).is_some_and(|machine| {
                    machine.live == Live::Wiping && machine.wipe == Wipe::Admitted
                })
            })
            .collect();
        for ip in cancelled {
            crate::assert_reachable!("fault engine: a declaration cancels a wipe");
            // A crash would tear a dirty copy: the kill then keeps the
            // page cache, a pause that costs nothing.
            let crash_keeps = !self.dirty_anywhere(ip);
            if let Some(machine) = self.machines.get_mut(&ip) {
                machine.live = if crash_keeps {
                    Live::Crashing
                } else {
                    Live::Up
                };
                machine.wipe = Wipe::Cancelled;
            }
            self.settle_machine(ip);
        }
    }

    /// Whether a copy of `ip` holds writes that are not synced.
    fn dirty_anywhere(&self, ip: IpAddr) -> bool {
        self.shards.values().any(|shard| {
            shard.copies.get(&ip).is_some_and(|copy| copy.dirty)
                || shard.records.get(&ip).is_some_and(|records| {
                    !(records.dirty.is_empty() && records.dirty_spans.is_empty())
                })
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
            .is_some_and(|machine| machine.wipe == Wipe::Cancelled)
    }

    /// Add `ip` to the members of the shard `name` with a whole copy,
    /// and leave every other copy as it is: a group that grows. Nothing
    /// happens for a shard that does not exist.
    pub fn add_member(&mut self, name: &str, ip: IpAddr) {
        self.version += 1;
        let breached_before = self.breached_unexcused(name);
        let Some(shard) = self.shards.get_mut(name) else {
            return;
        };
        if shard.sets[0].insert(ip) {
            shard.copies.insert(ip, Copy::default());
            shard.fresh.insert(ip);
            self.settle_listed(name, ip);
            self.explain_by_call(name, breached_before);
        }
    }

    /// The shard is gone: nothing protects it any more.
    pub fn gone(&mut self, name: &str) {
        self.version += 1;
        self.shards.remove(name);
    }

    /// The read of `ip`'s disk that comes now shows only damage that the
    /// caller judged ([`check`](Self::check)): new damage is the engine's,
    /// also while the code takes the machine down itself. It holds until
    /// [`expect_nothing`](Self::expect_nothing). Damage that shows on a disk
    /// where none is expected was judged by nobody.
    pub fn expect_damage(&mut self, ip: IpAddr) {
        for shard in self.shards.values_mut().filter(|shard| shard.holds(ip)) {
            shard.expected.insert(ip, Cause::Judged);
        }
    }

    /// The kill of `ip` landed, and the read of its disk that comes now shows
    /// what it tore: new damage is caused as whatever took the machine down.
    /// Judged damage that no read showed before counts as torn too. It holds as
    /// [`expect_damage`](Self::expect_damage) does.
    pub fn expect_torn(&mut self, ip: IpAddr) {
        let causes: Vec<(String, Cause)> = self
            .shards
            .iter()
            .filter(|(_, shard)| shard.holds(ip))
            .map(|(name, _)| (name.clone(), self.machine_cause(ip, name)))
            .collect();
        for (name, cause) in causes {
            if let Some(shard) = self.shards.get_mut(&name) {
                shard.expected.insert(ip, cause);
            }
        }
    }

    /// The read is over: damage that shows from now on was judged by nobody.
    pub fn expect_nothing(&mut self) {
        for shard in self.shards.values_mut() {
            shard.expected.clear();
        }
    }

    /// The engine admitted a disk error on `ip` that the code may answer
    /// with a crash of its own, judged as a crash of the machine now: that
    /// crash, when [`record`](Self::record)ed as a reboot, is paid for, and
    /// excuses nothing. Until then no other fault counts on the machine's
    /// copies, as for a machine going down. The mark ends when the code
    /// records a fault of the machine, when its crash lands or when it
    /// restarts: a program that survives the error keeps its machine out
    /// of the room of other faults until then.
    ///
    /// The price covers the shards whose rule holds without the machine.
    /// A declaration after it that asks for more copies, so that a rule
    /// needs the machine again, takes the shard out of the price: the crash
    /// then breaks a rule the engine never judged, by the code's own act.
    pub fn crash_paid(&mut self, ip: IpAddr) {
        let mut paid: BTreeSet<String> = self
            .shards
            .iter()
            .filter(|(name, shard)| shard.holds(ip) && self.keeps_without(name, shard, ip))
            .map(|(name, _)| name.clone())
            .collect();
        let machine = self.machines.entry(ip).or_default();
        if let Crash::Paid(before) = &mut machine.crash {
            paid.append(before);
        }
        machine.crash = Crash::Paid(paid);
    }

    /// Whether every set of the shard `name` keeps what its rule needs when
    /// `ip` loses its copy ([`has_room`](Self::has_room)).
    fn keeps_without(&self, name: &str, shard: &Shard, ip: IpAddr) -> bool {
        shard
            .sets()
            .all(|(_, set)| self.has_room(name, shard, set, ip))
    }

    /// Whether `set` of the shard `name` has room for the loss of `ip`'s
    /// copy, past the copies that the code lost itself. A crash that a disk
    /// error paid for on another machine holds its room until it lands: the
    /// code may tear that copy at any moment.
    fn has_room(&self, name: &str, shard: &Shard, set: &BTreeSet<IpAddr>, ip: IpAddr) -> bool {
        let mut others = self.unpaid(name, set);
        others.remove(&ip);
        self.explained(shard, &others) >= shard.keep.needs(set.len())
    }

    /// The machines whose crash a disk error paid for, and whether the rule
    /// of the shard `name` holds without each one (`None`: the machine has
    /// no copy of it).
    fn prices(&self, name: &str) -> BTreeMap<IpAddr, Option<bool>> {
        let shard = self.shards.get(name);
        self.machines
            .iter()
            .filter(|(_, machine)| machine.crash != Crash::None)
            .map(|(ip, _)| {
                let holding = shard.filter(|shard| shard.holds(*ip));
                (
                    *ip,
                    holding.map(|shard| self.keeps_without(name, shard, *ip)),
                )
            })
            .collect()
    }

    /// A declaration changed the shard `name`, whose prices were `before`:
    /// a paid crash covers the shard when it did, or when the machine is new
    /// to it and the crash not decided yet, unless the declaration itself
    /// made the price too low. A machine that leaves the shard pays nothing
    /// there any more.
    fn reprice(&mut self, name: &str, before: &BTreeMap<IpAddr, Option<bool>>) {
        for (ip, after) in self.prices(name) {
            let Some(machine) = self.machines.get_mut(&ip) else {
                continue;
            };
            match (
                &mut machine.crash,
                before.get(&ip).copied().flatten(),
                after,
            ) {
                (Crash::Paid(paid) | Crash::Decided(paid), Some(true), Some(false))
                | (Crash::Paid(paid) | Crash::Decided(paid), _, None) => {
                    if paid.remove(name) && after == Some(false) {
                        crate::assert_reachable!(
                            "fault engine: a paid crash leaves out a shard that asks more"
                        );
                    }
                }
                (Crash::Paid(paid), None, Some(true)) => {
                    paid.insert(name.to_string());
                }
                _ => {}
            }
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
    /// `(shard, set, keeps, of, needs)`. A recorded fault puts a shard here,
    /// or a declaration that asks for more copies than the faults left.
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

    /// Whether a set is below its rule, and each one that is would be within
    /// it if the copies that the code listed and that never held a record
    /// since held one: the code still writes the first records there. A copy
    /// that a fault or the code took is not one of them.
    pub(crate) fn only_unborn_below_rule(&self) -> bool {
        let mut waits = false;
        for (name, shard) in &self.shards {
            for (_, set) in shard.sets() {
                let needs = shard.keep.needs(set.len());
                let keeps = self.kept(name, set);
                if keeps >= needs {
                    continue;
                }
                let unborn = set.iter().filter(|ip| {
                    let copy = shard.copies.get(ip).copied().unwrap_or_default();
                    let born = Copy {
                        empty: false,
                        ..copy
                    };
                    copy.empty && shard.unborn.contains(ip) && !lost(self.live(**ip), born)
                });
                if keeps + unborn.count() < needs {
                    return false;
                }
                waits = true;
            }
        }
        waits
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
    /// crash of the code is paid for ([`crash_paid`](Self::crash_paid)) or
    /// decided there: the code writes until it lands, so the next fault must
    /// not count on the machine's copies.
    fn counts_now(&self, ip: IpAddr, heals: bool) -> bool {
        let live = self.live(ip);
        (runs(live) || (heals && matches!(live, Live::Down | Live::Crashing)))
            && self
                .machines
                .get(&ip)
                .is_none_or(|machine| machine.crash == Crash::None)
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

    /// Whether the rule allows the loss of each of `ids`, one at a time, on
    /// the copy of `shard` on `ip`: [`check`](Self::check) of each
    /// [`Fault::Record`], with one look at how the copies stand.
    pub(crate) fn allows_records(
        &self,
        ip: IpAddr,
        shard: &str,
        ids: impl IntoIterator<Item = u64>,
    ) -> bool {
        let mut ids = ids.into_iter().peekable();
        if ids.peek().is_none() {
            return true;
        }
        let exposure = self.exposure(ip);
        ids.all(|id| {
            let fault = self.as_struck(&Fault::Record(ip, shard.to_string(), id));
            self.check_with(&fault, &exposure).is_ok()
        })
    }

    /// Whether the rule allows a disk error on `ip` that the code may
    /// answer with a crash of its own: a [`Fault::Reboot`] judged with every
    /// copy on `ip` whole and dirty. The code keeps running between the error
    /// and its crash: the writes it makes then are torn by that crash, and a
    /// copy that is lost now can be repaired by then. So the price is that of
    /// a crash over unsynced writes in good copies, whatever the disk shows
    /// now. Only a damaged copy of a shard that repairs nothing stays lost: an
    /// empty one is whole again with its first record, there too.
    ///
    /// # Errors
    ///
    /// The [`Refusal`] of [`check`](Self::check).
    pub fn check_crash_error(&self, ip: IpAddr) -> Result<(), Refusal> {
        let mut what_if = self.clone();
        for shard in what_if.shards.values_mut() {
            if !shard.holds(ip) {
                continue;
            }
            let copy = shard.copies.entry(ip).or_default();
            if shard.repairs || copy.empty {
                *copy = Copy::default();
                shard.records.remove(&ip);
            }
            copy.dirty = true;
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
    /// copy: a wipe or a stop, on every shard of the machine; damage, on its shard,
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
            // Nobody knows when a stop ends, and a stopped copy cannot heal,
            // so a stop takes each copy there that can heal, as a wipe does.
            Fault::Wipe(_) | Fault::Stop(_) => true,
            // On a shard that repairs nothing, damage on a copy that can
            // heal loses it for good, as a wipe does.
            Fault::Damage(_, target) | Fault::Record(_, target, _) => {
                target == name && (copy(shard).damaged || !shard.repairs)
            }
            Fault::Reboot(_) => copy(shard).damaged && copy(shard).dirty,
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

    /// The records of the shard `name` to judge when a copy loses `span`:
    /// its first one, and each one in it where the losses of the copies can
    /// change. They answer for every record of it.
    #[must_use]
    pub fn stakes_in(&self, name: &str, span: &Span) -> BTreeSet<u64> {
        let mut ids = BTreeSet::from([span.from]);
        if let Some(shard) = self.shards.get(name) {
            ids.extend(shard.turns().into_iter().filter(|id| span.holds(*id)));
        }
        ids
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
    }

    /// Apply `fault` with no judgement: a fault the code causes itself (a
    /// self-crash), which the engine counts but never refuses. Each copy
    /// of the machine that it newly loses (a whole copy or a record) is the
    /// code's own loss; a copy lost before stays as it was judged.
    pub fn record(&mut self, fault: &Fault) {
        self.strike(fault, true);
    }

    /// Apply `fault`: the code's own when `own`, else a fault the engine
    /// admitted.
    fn strike(&mut self, fault: &Fault, own: bool) {
        let fault = &self.as_struck(fault);
        self.version += 1;
        let ip = fault.machine();
        let live = self.live(ip);
        let live_after = match (live, fault) {
            // A stopped machine stays down until an explicit restart.
            (Live::Stopped, _) => Live::Stopped,
            // A crash does not undo a wipe that is decided.
            (Live::Wiping, Fault::Reboot(_)) => Live::Wiping,
            _ => effect(fault, "", live, Copy::default()).0,
        };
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
        if let Fault::Damage(_, name) | Fault::Record(_, name, _) = fault {
            let cause = if own { Cause::Code } else { Cause::Judged };
            self.settle_copy(ip, name, |_| cause);
            return;
        }
        let machine = self.machines.entry(ip).or_default();
        if live_after != live {
            machine.live = live_after;
            machine.own = own;
        }
        if let Fault::Wipe(_) = fault {
            machine.wipe = if !own && live_after == Live::Wiping {
                Wipe::Admitted
            } else {
                Wipe::Firm
            };
        }
        // A crash that a disk error the engine admitted made the code
        // cause is paid for: it is the engine's in the shards the price
        // covered. A stop is more than the crash that was paid: the code
        // chose to stay down.
        let paid = match std::mem::take(&mut machine.crash) {
            Crash::Paid(shards) if matches!(fault, Fault::Reboot(_)) => shards,
            // A second crash of the code before the first one lands.
            Crash::Decided(shards) if live_after == Live::Crashing => shards,
            _ => BTreeSet::new(),
        };
        if own && live_after == Live::Crashing {
            machine.crash = Crash::Decided(paid);
        }
        self.settle_machine(ip);
    }

    /// The sets below their rule that no fault of the code explains:
    /// `(shard, set, keeps, of, needs)`. A fault the engine admits never
    /// puts a set there. The copies that the code lost itself (its own
    /// crash, a declaration, a copy listed empty or damaged) count as kept:
    /// a set still below its rule then is a fault that nobody judged.
    #[must_use]
    pub fn unexplained_breaches(&self) -> Vec<(String, usize, usize, usize, usize)> {
        self.below_rule()
            .into_iter()
            .filter(|(name, index, _, _, needs)| {
                self.shards.get(name).is_some_and(|shard| {
                    shard
                        .sets
                        .get(*index)
                        .is_some_and(|set| self.explained(shard, set) < *needs)
                })
            })
            .collect()
    }

    /// Whether a set of the shard `name` is in a breach that no act of the
    /// code explains ([`unexplained_breaches`](Self::unexplained_breaches)).
    fn breached_unexcused(&self, name: &str) -> bool {
        self.shards.get(name).is_some_and(|shard| {
            shard
                .sets()
                .any(|(_, set)| self.explained(shard, set) < shard.keep.needs(set.len()))
        })
    }

    /// [`kept`](Self::kept) of `set`, with the copies the code lost itself
    /// counted as kept.
    fn explained(&self, shard: &Shard, set: &BTreeSet<IpAddr>) -> usize {
        shard
            .noted()
            .into_iter()
            .map(|id| self.explained_of(shard, set, id))
            .min()
            .unwrap_or(0)
    }

    /// [`kept_of`](Self::kept_of) of `set` for the record `id`, with the
    /// copies the code lost itself counted as kept.
    fn explained_of(&self, shard: &Shard, set: &BTreeSet<IpAddr>, id: Option<u64>) -> usize {
        set.iter()
            .filter(|ip| {
                !shard.lost_of(**ip, self.live(**ip), id)
                    || shard.cause_of(**ip, id) == Some(Cause::Code)
            })
            .count()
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
        let wiped = matches!(machine.wipe, Wipe::Admitted | Wipe::Firm);
        machine.wipe = Wipe::None;
        machine.crash = Crash::None;
        if machine.live != Live::Stopped {
            machine.live = Live::Down;
        }
        for shard in self.shards.values_mut() {
            if wiped {
                shard.unborn.remove(&ip);
            }
            if wiped && shard.holds(ip) {
                shard.copies.entry(ip).or_default().empty = true;
            }
            if let Some(copy) = shard.copies.get_mut(&ip) {
                copy.dirty = false;
                if wiped {
                    copy.damaged = false;
                    copy.ruined = false;
                }
            }
            if let Some(records) = shard.records.get_mut(&ip) {
                records.dirty.clear();
                records.dirty_spans.clear();
                if wiped {
                    *records = Records::default();
                }
                if records.is_empty() {
                    shard.records.remove(&ip);
                }
            }
        }
        self.settle_machine(ip);
    }

    /// The machine runs again, also after a stop (an explicit restart).
    pub fn restarted(&mut self, ip: IpAddr) {
        self.version += 1;
        let machine = self.machines.entry(ip).or_default();
        machine.live = Live::Up;
        machine.own = false;
        machine.wipe = Wipe::None;
        machine.crash = Crash::None;
        self.settle_machine(ip);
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
        shard.unborn.remove(&ip);
        if let Some(copy) = shard.copies.get_mut(&ip)
            && copy.empty
        {
            copy.empty = false;
            self.version += 1;
            self.settle_copy(ip, name, |_| Cause::Nobody);
        }
    }

    /// Whether the code repairs damage in a copy of the shard `name` while
    /// it runs (`true`, the default), or never does (`false`: a store that
    /// checks nothing while it runs and refuses its copy at its next load
    /// once one of its records does not read). The shard remembers it. The
    /// disk reports such a copy damaged when a record is damaged or the
    /// copy is ruined, never for bytes that hold no record (the store reads
    /// around them, but for a store where a crash cut a write; the storage
    /// side prices it so). A damaged copy of a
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

    /// Whether a declaration of the shard `name` with these terms changes
    /// nothing: it has this rule (or gives none) and these sets already.
    #[must_use]
    pub fn restates(&self, name: &str, keep: Option<Keep>, sets: &[BTreeSet<IpAddr>]) -> bool {
        self.shards.get(name).is_some_and(|shard| {
            keep.is_none_or(|keep| keep == shard.keep) && shard.sets.as_slice() == sets
        })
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
    /// no file claimed for it. Once the disk of some member showed the shard
    /// keyed (the code names its records), a copy holds the shard only where
    /// a record or a claimed file of it is: this copy is empty, whatever the
    /// calls said, and in whatever order the disks were read. A first call to a
    /// shard counts each machine it lists whole, as no disk has shown yet
    /// that the code names its records; a machine wiped before that call
    /// holds nothing, and this read is the first to tell.
    ///
    /// A set this takes below its rule is the code's own doing (it listed
    /// a copy that holds nothing), and a wipe the engine admitted in that
    /// set, judged while the copy counted whole, is cancelled as for a
    /// declaration ([`declare`](Self::declare)). A shard no disk of a member
    /// showed keyed yet names its copies by the calls alone: nothing changes.
    /// Answers whether a whole copy turned empty.
    pub fn unkeyed(&mut self, ip: IpAddr, shard: &str) -> bool {
        let name = shard;
        let Some(shard) = self.shards.get_mut(name) else {
            return false;
        };
        if !shard.keyed || !shard.holds(ip) {
            return false;
        }
        let copy = shard.copies.entry(ip).or_default();
        if copy.empty {
            return false;
        }
        // A copy lost before (damaged, stopped) loses nothing more here:
        // its loss stays as it was judged.
        copy.empty = true;
        self.version += 1;
        self.settle_copy(ip, name, |_| Cause::Code);
        self.cancel_wipes_needed_by(name);
        true
    }

    /// A read of the disk of `ip` shows its copy of the shard `name` as
    /// `read`. The whole read is one change: damage can turn a lost record
    /// into a lost copy, or a lost copy into a lost record, and what is lost
    /// before and after stays lost by the same cause. Fact by fact
    /// ([`set_records`](Self::set_records), then
    /// [`damaged`](Self::damaged)), the record would look repaired between
    /// the two, and a breach that the code explains would look over.
    pub fn copy_read(&mut self, ip: IpAddr, name: &str, read: CopyRead) {
        let repairs = self.repairs(name);
        // The machine first: it settles its copies as they were before the
        // read, so the damage that this read shows keeps its own cause.
        if read.dirty && self.shards.contains_key(name) {
            self.write_after_cancelled_wipe(ip);
        }
        let Some(shard) = self.shards.get_mut(name) else {
            return;
        };
        let CopyRead {
            damaged,
            ruined,
            dirty,
            records,
            holed,
        } = read;
        // Damage on the first read of a copy the code listed was there
        // before the call.
        let damage = if damaged || !records.damaged.is_empty() {
            shard.damage_cause(ip)
        } else {
            shard.fresh.remove(&ip);
            Cause::Nobody
        };
        let copy = shard.copies.entry(ip).or_default();
        let shown = Copy {
            damaged,
            ruined: damaged && (ruined || !repairs),
            dirty,
            ..*copy
        };
        let hurt = records.damaged.clone();
        let changed =
            *copy != shown || shard.records.get(&ip).cloned().unwrap_or_default() != records;
        *copy = shown;
        if records.is_empty() {
            shard.records.remove(&ip);
        } else {
            shard.records.insert(ip, records);
        }
        if changed {
            self.version += 1;
        }
        let write = self.write_cause(ip, name);
        self.settle_copy(ip, name, |taken| {
            let hole = match taken {
                Taken::Whole => holed.contains(&None),
                Taken::Record(id) | Taken::HeldBy(id) => holed.contains(&Some(id)),
                Taken::Torn => false,
            };
            if hole {
                Cause::Code
            } else if taken.by_damage(&hurt) || (taken == Taken::Whole && damaged) {
                damage
            } else {
                write
            }
        });
    }

    /// The disk shows damage in the machine's copy of the shard. On the
    /// first read of a copy the code listed, the damage was there before:
    /// the code listed a damaged copy, and the shard's breach is its own.
    pub fn damaged(&mut self, ip: IpAddr, shard: &str) {
        let name = shard;
        let repairs = self.repairs(name);
        let Some(shard) = self.shards.get_mut(name) else {
            return;
        };
        let cause = shard.damage_cause(ip);
        let copy = shard.copies.entry(ip).or_default();
        let ruined = copy.ruined || !repairs;
        if !copy.damaged || copy.ruined != ruined {
            copy.damaged = true;
            copy.ruined = ruined;
            self.version += 1;
            self.settle_copy(ip, name, |_| cause);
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
            self.settle_copy(ip, name, |_| Cause::Nobody);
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
        let Some(copy) = self.copy_mut(ip, shard) else {
            return;
        };
        if copy.dirty != dirty {
            copy.dirty = dirty;
            self.version += 1;
        }
        self.write_seen(ip, shard, dirty);
    }

    /// The disk of `ip` shows writes of the shard `name` that are not synced
    /// (`dirty`): note who loses them when a crash of the machine is
    /// decided. A write the code makes after it decided its own crash is
    /// torn by that crash, so the loss is the code's own, as the crash is,
    /// unless a disk error paid for it. After a crash the engine decided,
    /// the caller let through a write that nobody judged.
    fn write_seen(&mut self, ip: IpAddr, name: &str, dirty: bool) {
        if dirty {
            self.write_after_cancelled_wipe(ip);
        }
        let cause = self.write_cause(ip, name);
        self.settle_copy(ip, name, |_| cause);
    }

    /// A copy of `ip` holds a write that is not synced: when a declaration
    /// cancelled the wipe of the machine, it counts as up again.
    fn write_after_cancelled_wipe(&mut self, ip: IpAddr) {
        if let Some(machine) = self.machines.get_mut(&ip)
            && machine.wipe == Wipe::Cancelled
            && machine.live == Live::Crashing
            && machine.crash == Crash::None
        {
            machine.live = Live::Up;
            self.version += 1;
            self.settle_machine(ip);
        }
    }

    /// Who loses a write of the shard `name` that shows after a crash of
    /// `ip` was decided.
    fn write_cause(&self, ip: IpAddr, name: &str) -> Cause {
        match self.machines.get(&ip).map(|machine| &machine.crash) {
            Some(Crash::Decided(_)) => self.machine_cause(ip, name),
            _ => Cause::Nobody,
        }
    }

    /// The state of `ip`'s copy of the shard `name` changed: keep who lost
    /// it ([`Shard::settle`]). A new loss of the code that every set has
    /// room for is judged as a fault of the engine is: it uses the room.
    fn settle_copy(&mut self, ip: IpAddr, name: &str, cause: impl Fn(Taken) -> Cause) {
        let live = self.live(ip);
        let Some(shard) = self.shards.get_mut(name) else {
            return;
        };
        let news = shard.settle(ip, live, cause);
        if news.is_empty() {
            self.forgive(name);
            return;
        }
        for loss in &news {
            shard.causes.insert((ip, *loss), Cause::Judged);
        }
        let fits = self.shards.get(name).is_some_and(|shard| {
            shard
                .sets()
                .filter(|(_, set)| set.contains(&ip))
                .all(|(_, set)| self.has_room(name, shard, set, ip))
        });
        if !fits && let Some(shard) = self.shards.get_mut(name) {
            for loss in news {
                shard.causes.insert((ip, loss), Cause::Code);
            }
        }
        self.forgive(name);
    }

    /// Take `ip` out of the members of the shard `name` (a group that
    /// shrinks: a retired machine). Nothing happens for a shard that does
    /// not exist.
    pub fn remove_member(&mut self, name: &str, ip: IpAddr) {
        self.version += 1;
        let breached_before = self.breached_unexcused(name);
        if let Some(shard) = self.shards.get_mut(name) {
            for set in &mut shard.sets {
                set.remove(&ip);
            }
            shard.copies.remove(&ip);
            shard.records.remove(&ip);
            shard.fresh.remove(&ip);
            shard.expected.remove(&ip);
            shard.causes.retain(|(at, _), _| *at != ip);
        }
        self.explain_by_call(name, breached_before);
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
        let write = self.write_cause(ip, name);
        let Some(shard) = self.shards.get_mut(name) else {
            return;
        };
        // As for a whole copy: records damaged on the first read of a copy
        // the code listed were damaged before it listed them.
        let damage = if records.damaged.is_empty() {
            Cause::Nobody
        } else {
            shard.damage_cause(ip)
        };
        if shard.records.get(&ip).cloned().unwrap_or_default() == records {
            return;
        }
        self.version += 1;
        let damaged = records.damaged.clone();
        if records.is_empty() {
            shard.records.remove(&ip);
        } else {
            shard.records.insert(ip, records);
        }
        self.settle_copy(ip, name, |taken| {
            if taken.by_damage(&damaged) {
                damage
            } else {
                write
            }
        });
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
        records.damaged.contains(&id)
            || (live == Live::Crashing && records.dirty.contains(&id))
            || records.lost_spans(live).any(|span| span.holds(id))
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

    /// A disk error on machine 1 pays for its crash. The code then stops
    /// machine 2 itself, which leaves two copies of three, and the crash of
    /// 1 tears a write. The room was the crash's, so the stop is the loss
    /// that the rule had no room for.
    #[test]
    fn a_paid_crash_keeps_its_room_until_it_lands() {
        for stop_first in [true, false] {
            let mut e = engine(3);
            e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
                .expect("rule given");
            e.check_crash_error(ip(1)).expect("room for one");
            e.crash_paid(ip(1));
            if stop_first {
                e.record(&Fault::Stop(ip(2)));
                e.record(&Fault::Reboot(ip(1)));
            } else {
                e.record(&Fault::Reboot(ip(1)));
                assert!(
                    e.check(&Fault::Damage(ip(3), "s".into())).is_err(),
                    "the decided crash may still tear a write of 1"
                );
                e.record(&Fault::Stop(ip(2)));
            }
            e.set_dirty(ip(1), "s", true);
            assert_eq!(e.below_rule().len(), 1, "machine 3 alone");
            assert_eq!(e.unexplained_breaches(), Vec::new());
        }
    }

    /// The code answers a disk error with a crash, and declares a rule that
    /// needs every copy before the kill lands. The price never covered that
    /// rule, so the write the crash tears is the code's own loss.
    #[test]
    fn a_declaration_after_a_paid_crash_is_decided_takes_the_shard_out() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.check_crash_error(ip(1)).expect("room for one");
        e.crash_paid(ip(1));
        e.record(&Fault::Reboot(ip(1)));
        e.declare("s", Some(Keep::All), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.set_dirty(ip(1), "s", true);
        assert_eq!(e.below_rule().len(), 1);
        assert_eq!(e.unexplained_breaches(), Vec::new());
    }

    /// A disk error pays for a crash with two copies to spare, one of them
    /// lost already. Then a declaration asks for one copy more, so the rule
    /// needs the machine, and the crash comes.
    #[test]
    fn a_declaration_that_needs_more_takes_the_shard_out_of_a_paid_crash() {
        for dirty_first in [true, false] {
            for (needs, explained) in [(3, false), (4, true)] {
                let mut engine = engine(5);
                let all: Vec<IpAddr> = (1..=5).map(ip).collect();
                let declare = |engine: &mut Engine, needs| {
                    engine
                        .declare("s", Some(Keep::AtLeast(needs)), all.clone(), None)
                        .expect("rule");
                };
                declare(&mut engine, 3);
                for m in 1..=5 {
                    engine.repaired(ip(m), "s");
                }
                engine
                    .apply(&Fault::Stop(ip(5)))
                    .expect("four of five stay");
                engine.check_crash_error(ip(1)).expect("three stay");
                engine.crash_paid(ip(1));
                declare(&mut engine, needs);
                assert_eq!(engine.below_rule(), Vec::new(), "the crash did not come");
                if needs == 3 {
                    // Damage nobody judged, and a call that restates the
                    // shard: it asks for nothing more, so it explains
                    // nothing.
                    engine.damaged(ip(2), "s");
                    declare(&mut engine, needs);
                }
                if dirty_first {
                    engine.set_dirty(ip(1), "s", true);
                    engine.record(&Fault::Reboot(ip(1)));
                } else {
                    engine.record(&Fault::Reboot(ip(1)));
                    engine.set_dirty(ip(1), "s", true);
                }
                assert_eq!(engine.below_rule().len(), 1);
                assert_eq!(
                    engine.unexplained_breaches().is_empty(),
                    explained,
                    "needs {needs}, dirty first {dirty_first}"
                );
            }
        }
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

    /// Records damaged with what each holds too.
    fn holding(spans: &[(u64, std::ops::Range<u64>)]) -> Records {
        Records {
            damaged: spans.iter().map(|(by, _)| *by).collect(),
            damaged_spans: spans
                .iter()
                .map(|(by, ids)| Span::new(*by, ids.clone()))
                .collect(),
            ..Records::default()
        }
    }

    /// A shard `s` that keeps two of its three copies.
    fn two_of_three() -> Engine {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e
    }

    fn ids_of(ids: &[u64]) -> Records {
        Records {
            damaged: ids.iter().copied().collect(),
            ..Records::default()
        }
    }

    /// The loss of the records `ids` with the record `by` that holds them:
    /// each one listed, or as a span. The engine must judge both the same.
    fn lost_with(by: u64, ids: std::ops::Range<u64>, listed: bool) -> Records {
        if listed {
            Records {
                damaged: ids.chain([by]).collect(),
                ..Records::default()
            }
        } else {
            holding(&[(by, ids)])
        }
    }

    /// Two copies lost the same records with two different holders, and the
    /// third one has lost the first of these records: it still has the last
    /// copy of the others.
    #[test]
    fn a_copy_that_lost_the_first_held_record_keeps_the_others() {
        for listed in [true, false] {
            let mut e = engine(4);
            let all = [ip(1), ip(2), ip(3), ip(4)];
            e.declare("s", Some(Keep::AtLeast(1)), all, None)
                .expect("rule given");
            e.set_records(ip(2), "s", lost_with(9, 2..5, listed));
            e.set_records(ip(3), "s", lost_with(10, 2..5, listed));
            e.apply(&Fault::Reboot(ip(4))).expect("a pause");
            e.crash_landed(ip(4));
            e.apply(&Fault::Record(ip(1), "s".to_string(), 2))
                .expect("copy 4 comes back");
            assert!(e.check(&Fault::Wipe(ip(1))).is_err(), "listed: {listed}");
        }
    }

    /// The records to judge for a new span are all those where the losses of
    /// the shard can change inside it.
    #[test]
    fn a_span_is_judged_past_the_records_its_copy_lost_before() {
        let mut e = two_of_three();
        e.set_records(ip(2), "s", holding(&[(9, 2..5)]));
        let read = CopyRead {
            records: ids_of(&[2]),
            holed: [Some(2)].into(),
            ..CopyRead::default()
        };
        e.copy_read(ip(1), "s", read);
        assert!(e.check(&Fault::Record(ip(1), "s".to_string(), 3)).is_err());
        let refused = |id| e.check(&Fault::Record(ip(1), "s".to_string(), id)).is_err();
        assert!(
            e.stakes_in("s", &Span::new(10, 2..5))
                .into_iter()
                .any(refused)
        );
        assert!(e.stakes_in("s", &Span::new(10, 2..9)).contains(&5));
    }

    /// The code lost records 2 to 4, and record 3 is in breach by that. A
    /// loss of record 4 that nobody judged is not explained by it.
    #[test]
    fn a_held_record_in_breach_hides_no_loss_of_another_one() {
        for listed in [true, false] {
            let mut e = two_of_three();
            e.copy_read(ip(2), "s", CopyRead::default());
            e.apply(&Fault::Record(ip(2), "s".to_string(), 3))
                .expect("room");
            let records = lost_with(9, 2..5, listed);
            let holed = records.damaged.iter().map(|id| Some(*id)).collect();
            let read = CopyRead {
                records,
                holed,
                ..CopyRead::default()
            };
            e.copy_read(ip(1), "s", read);
            assert_eq!(e.unexplained_breaches(), Vec::new(), "listed: {listed}");
            let read = CopyRead {
                records: ids_of(&[3, 4]),
                ..CopyRead::default()
            };
            e.copy_read(ip(2), "s", read);
            assert!(!e.unexplained_breaches().is_empty(), "listed: {listed}");
        }
    }

    /// A copy shows a damaged record and a write of the same record that
    /// holds more. A crash of the code loses what only the write holds.
    #[test]
    fn a_torn_span_has_the_cause_of_its_crash() {
        for listed in [true, false] {
            let mut e = two_of_three();
            e.copy_read(ip(1), "s", CopyRead::default());
            e.expect_damage(ip(1));
            let damaged = CopyRead {
                records: holding(&[(9, 1..3)]),
                ..CopyRead::default()
            };
            e.copy_read(ip(1), "s", damaged);
            e.expect_nothing();
            e.apply(&Fault::Record(ip(2), "s".to_string(), 4))
                .expect("room");
            e.record(&Fault::Reboot(ip(1)));
            let mut records = holding(&[(9, 1..3)]);
            records.dirty = [9].into();
            if listed {
                records.dirty.extend([3, 4]);
            } else {
                records.dirty_spans = [Span::new(9, 1..5)].into();
            }
            let torn = CopyRead {
                records,
                ..CopyRead::default()
            };
            e.copy_read(ip(1), "s", torn);
            assert!(!e.below_rule().is_empty(), "record 4 has one copy");
            assert_eq!(e.unexplained_breaches(), Vec::new(), "listed: {listed}");
        }
    }

    /// The code lost the first of the records that two copies lost before, and
    /// a loss of the whole copy that nobody judged takes the others. The end
    /// of the first loss shows on no disk then.
    #[test]
    fn a_whole_loss_after_a_held_one_is_judged_past_its_end() {
        for listed in [true, false] {
            let mut e = engine(3);
            e.declare("s", Some(Keep::AtLeast(1)), [ip(1), ip(2), ip(3)], None)
                .expect("rule given");
            for (at, by) in [(2, 20), (3, 22)] {
                e.expect_damage(ip(at));
                let read = CopyRead {
                    records: lost_with(by, 2..9, listed),
                    ..CopyRead::default()
                };
                e.copy_read(ip(at), "s", read);
                e.expect_nothing();
            }
            e.copy_read(ip(1), "s", CopyRead::default());
            let records = lost_with(21, 2..5, listed);
            let holed = records.damaged.iter().map(|id| Some(*id)).collect();
            let read = CopyRead {
                records,
                holed,
                ..CopyRead::default()
            };
            e.copy_read(ip(1), "s", read);
            assert_eq!(e.unexplained_breaches(), Vec::new(), "listed: {listed}");
            let read = CopyRead {
                damaged: true,
                ..CopyRead::default()
            };
            e.copy_read(ip(1), "s", read);
            assert!(!e.unexplained_breaches().is_empty(), "listed: {listed}");
        }
    }

    /// What the disk of one machine shows in [`spans_and_lists_agree`]: the
    /// damaged records that hold others, the damaged ones that hold only
    /// themselves, and the writes not synced.
    #[derive(Debug, Clone, Default)]
    struct Shown {
        damaged: BTreeSet<Span>,
        alone: BTreeSet<u64>,
        dirty: BTreeSet<Span>,
        whole: bool,
    }

    impl Shown {
        fn records(&self, listed: bool) -> Records {
            if self.whole {
                // As the disk does: a copy lost whole shows no record.
                return Records::default();
            }
            let ids = |spans: &BTreeSet<Span>| -> BTreeSet<u64> {
                let held = spans.iter().filter(|_| listed);
                let held = held.flat_map(|span| span.from..span.to);
                spans.iter().map(|span| span.by).chain(held).collect()
            };
            let mut records = Records {
                damaged: ids(&self.damaged),
                dirty: ids(&self.dirty),
                ..Records::default()
            };
            records.damaged.extend(&self.alone);
            if !listed {
                records.damaged_spans = self.damaged.clone();
                records.dirty_spans = self.dirty.clone();
            }
            records
        }
    }

    /// The numbers of a random test, from a seed.
    fn numbers(mut state: u64) -> impl FnMut(u64) -> u64 {
        move |below| {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            (z ^ (z >> 31)) % below
        }
    }

    /// Two engines, each with whether it reads the records as a list, and the
    /// disks that both of them see.
    struct Twins {
        engines: [(bool, Engine); 2],
        disks: Vec<Shown>,
        machines: u8,
    }

    impl Twins {
        fn each(&mut self, mut act: impl FnMut(&mut Engine)) {
            self.engines.iter_mut().for_each(|(_, e)| act(e));
        }

        fn both_allow(&self, fault: &Fault) -> bool {
            self.engines.iter().all(|(_, e)| e.check(fault).is_ok())
        }

        /// A declaration, with or without a move, or one member that joins or
        /// leaves.
        fn change_members(&mut self, at: IpAddr, next: &mut impl FnMut(u64) -> u64) {
            let machines = self.machines;
            let mut some = || -> Vec<IpAddr> {
                let all = (1..=machines).map(ip);
                all.filter(|_| next(4) > 0).collect()
            };
            let (members, moves) = (some(), some());
            match next(4) {
                0 => self.each(|e| e.remove_member("s", at)),
                1 => self.each(|e| e.add_member("s", at)),
                kind => self.each(|e| {
                    let moves = (kind == 2).then(|| moves.clone());
                    e.declare("s", None, members.clone(), moves)
                        .expect("it has a rule");
                }),
            }
        }

        /// A fault takes the machine `last` down, one that the engines judge or
        /// one of the code, and the machine comes back.
        fn crash(&mut self, last: u8, next: &mut impl FnMut(u64) -> u64, seen: (u64, u64)) {
            let at = ip(last);
            let fault = match next(3) {
                0 => Fault::Reboot(at),
                1 => Fault::Stop(at),
                _ => Fault::Wipe(at),
            };
            if next(2) == 0 {
                self.each(|e| e.record(&fault));
            } else if self.both_allow(&fault) {
                self.each(|e| e.applied(&fault));
            } else {
                return;
            }
            self.compare(seen);
            self.each(|e| {
                e.crash_landed(at);
                e.restarted(at);
                e.keyed(at, "s");
            });
            let disk = &mut self.disks[usize::from(last) - 1];
            disk.dirty.clear();
            if matches!(fault, Fault::Wipe(_)) {
                *disk = Shown::default();
            }
        }

        /// Both engines read the disk of `last`. The code itself lost what
        /// `holed` names, and somebody `judged` new damage.
        fn read(&mut self, last: u8, holed: Option<&Span>, judged: bool) {
            let (at, disk) = (ip(last), &self.disks[usize::from(last) - 1]);
            for (listed, e) in &mut self.engines {
                if judged {
                    e.expect_damage(at);
                }
                let holed = holed.iter().filter(|_| !disk.whole).flat_map(|span| {
                    let held = (span.from..span.to).filter(|_| *listed);
                    held.chain([span.by]).map(Some)
                });
                let read = CopyRead {
                    damaged: disk.whole,
                    records: disk.records(*listed),
                    holed: holed.collect(),
                    ..CopyRead::default()
                };
                e.copy_read(at, "s", read);
                e.expect_nothing();
            }
        }

        /// Both engines give the same answers. Whether the shard is below its
        /// rule, and whether nobody explains it.
        fn compare(&self, seen: (u64, u64)) -> (bool, bool) {
            let [spans, lists] = self.engines.each_ref().map(|(_, e)| {
                let faults = (1..=self.machines).flat_map(|last| {
                    let kinds = [Fault::Reboot, Fault::Stop, Fault::Wipe];
                    let machine = kinds.map(|kind| kind(ip(last)));
                    let whole = Fault::Damage(ip(last), "s".to_string());
                    let one = move |id| Fault::Record(ip(last), "s".to_string(), id);
                    let records = (0..=IDS).map(one);
                    machine.into_iter().chain([whole]).chain(records)
                });
                let allowed: Vec<Fault> = faults.filter(|fault| e.check(fault).is_ok()).collect();
                let below = !e.below_rule().is_empty();
                (allowed, below, !e.unexplained_breaches().is_empty())
            });
            assert_eq!(spans, lists, "(seed, step): {seen:?}");
            (spans.1, spans.2)
        }
    }

    /// The records of [`spans_and_lists_agree`] that others can hold.
    const IDS: u64 = 8;

    /// Two engines see the same random run. The one reads what a record holds
    /// as a span, the other one as a list of records. They must allow the same
    /// faults, and find the same breaches with the same explanation.
    #[test]
    fn spans_and_lists_agree() {
        let (mut below, mut explained) = (0, 0);
        for seed in 0..40 {
            let mut next = numbers(seed);
            let keep = [Keep::AtLeast(1), Keep::Majority][usize::from(next(2) == 0)];
            let machines = 3 + u8::try_from(next(2)).expect("small");
            let mut twins = Twins {
                engines: [false, true].map(|listed| (listed, engine(machines))),
                disks: vec![Shown::default(); usize::from(machines)],
                machines,
            };
            twins.each(|e| {
                e.declare("s", Some(keep), (1..=machines).map(ip), None)
                    .expect("rule given");
            });
            for step in 0..40 {
                let last = 1 + u8::try_from(next(u64::from(machines))).expect("small");
                let disk = &mut twins.disks[usize::from(last) - 1];
                let from = next(IDS - 1);
                let span = Span::new(20 + next(3), from..from + 1 + next(IDS - from));
                let (mut holed, mut judged) = (None, false);
                match next(13) {
                    what @ 0..=2 => {
                        judged = what == 0;
                        holed = (what == 1).then(|| span.clone());
                        disk.damaged.insert(span);
                    }
                    3 => {
                        disk.dirty.insert(span);
                    }
                    4 => {
                        disk.damaged.pop_first();
                    }
                    5 => {
                        disk.alone.pop_first();
                        disk.dirty.pop_last();
                    }
                    6 => {
                        // Judged, by nobody, or healed.
                        judged = next(2) == 0;
                        disk.whole = !disk.whole;
                    }
                    7 | 8 => {
                        let id = next(IDS);
                        let fault = Fault::Record(ip(last), "s".to_string(), id);
                        if twins.both_allow(&fault) {
                            twins.each(|e| e.applied(&fault));
                            twins.disks[usize::from(last) - 1].alone.insert(id);
                        }
                    }
                    9 | 10 => twins.change_members(ip(last), &mut next),
                    _ => twins.crash(last, &mut next, (seed, step)),
                }
                twins.read(last, holed.as_ref(), judged);
                let breach = twins.compare((seed, step));
                below += u32::from(breach.0);
                explained += u32::from(breach.0 && !breach.1);
            }
        }
        // The runs are worth it: many breaches, and some that the code made.
        assert!(below > 100 && explained > 20, "{below}, {explained}");
    }

    #[test]
    fn a_damaged_record_loses_each_record_it_holds_and_no_other() {
        let mut e = two_of_three();
        let rot = |id| Fault::Record(ip(2), "s".to_string(), id);
        e.set_records(ip(1), "s", holding(&[(9, 2..5)]));
        for id in [2, 4, 9] {
            assert!(e.check(&rot(id)).is_err(), "copy 1 lost record {id}");
        }
        for id in [1, 5, 8] {
            assert!(e.check(&rot(id)).is_ok(), "copy 1 holds record {id}");
        }
        // The record is written again: what it holds is back.
        e.set_records(ip(1), "s", Records::default());
        assert!(e.check(&rot(4)).is_ok());
    }

    /// The code damages a snapshot whose held record had no copy to spare.
    /// The snapshot itself has room, and the breach is still the code's.
    #[test]
    fn a_loss_of_the_code_explains_a_breach_of_a_record_it_held() {
        let mut e = two_of_three();
        e.apply(&Fault::Record(ip(2), "s".to_string(), 3))
            .expect("copies 1 and 3 hold record 3");
        let hole = CopyRead {
            records: holding(&[(9, 2..5)]),
            holed: [Some(9)].into(),
            ..CopyRead::default()
        };
        e.copy_read(ip(1), "s", hole);
        assert!(!e.below_rule().is_empty(), "record 3 has one copy");
        assert_eq!(e.unexplained_breaches(), Vec::new());
        // The engine's own loss is gone, so the code's is judged as any other.
        // A first read shows copy 2 whole, so that the declaration is not to
        // blame for what a later read shows.
        e.set_records(ip(2), "s", Records::default());
        e.repaired(ip(2), "s");
        e.set_records(ip(2), "s", holding(&[(3, 0..0)]));
        assert!(
            !e.unexplained_breaches().is_empty(),
            "it hides no later one"
        );
    }

    /// The code lost a snapshot, and with it a record with no copy to spare.
    /// What a disk shows later on the same copy, the old bytes of that record
    /// or another snapshot that held it, took nothing more.
    #[test]
    fn a_later_loss_keeps_the_cause_of_the_first() {
        for later in [(3, 0..0), (8, 2..4)] {
            let mut e = two_of_three();
            e.apply(&Fault::Record(ip(2), "s".to_string(), 3))
                .expect("copies 1 and 3 hold record 3");
            let mut read = |spans: &[(u64, std::ops::Range<u64>)]| {
                let read = CopyRead {
                    records: holding(spans),
                    holed: [Some(9)].into(),
                    ..CopyRead::default()
                };
                e.copy_read(ip(1), "s", read);
                assert!(!e.below_rule().is_empty(), "record 3 has one copy");
                assert_eq!(e.unexplained_breaches(), Vec::new(), "{spans:?}");
            };
            read(&[(9, 2..5)]);
            read(&[later.clone(), (9, 2..5)]);
            // The first loss is repaired and record 3 is still lost.
            read(std::slice::from_ref(&later));
            // The same when one read shows both.
            read(&[(9, 2..5)]);
            read(&[later]);
        }
    }

    /// The code lost a record with no copy to spare. A snapshot that holds it
    /// is damaged later, and the record's own bytes are written again: it is
    /// still lost, by the code.
    #[test]
    fn a_snapshot_damaged_later_keeps_the_cause_of_a_record() {
        let mut e = two_of_three();
        e.apply(&Fault::Record(ip(2), "s".to_string(), 3))
            .expect("copies 1 and 3 hold record 3");
        for spans in [&[(3, 0..0)][..], &[(3, 0..0), (9, 2..5)], &[(9, 2..5)]] {
            let read = CopyRead {
                records: holding(spans),
                holed: [Some(3)].into(),
                ..CopyRead::default()
            };
            e.copy_read(ip(1), "s", read);
            assert!(!e.below_rule().is_empty(), "record 3 has one copy");
            assert_eq!(e.unexplained_breaches(), Vec::new(), "{spans:?}");
        }
    }

    /// Two copies that lost different records at their first ones can have
    /// lost one record both.
    #[test]
    fn two_spans_that_meet_break_the_rule() {
        for (ids, meets) in [(3..8, true), (0..3, true), (5..8, false), (0..2, false)] {
            let mut e = two_of_three();
            e.set_records(ip(1), "s", holding(&[(9, 2..5)]));
            e.set_records(ip(2), "s", holding(&[(10, ids.clone())]));
            assert_eq!(!e.below_rule().is_empty(), meets, "{ids:?} and 2..5");
        }
    }

    #[test]
    fn a_crash_that_tears_a_record_loses_what_it_holds() {
        let mut e = two_of_three();
        let torn = holding(&[(9, 2..5)]);
        let writes = Records {
            dirty: torn.damaged,
            dirty_spans: torn.damaged_spans,
            ..Records::default()
        };
        e.set_records(ip(1), "s", writes);
        e.apply(&Fault::Record(ip(2), "s".to_string(), 3))
            .expect("copies 1 and 3 hold record 3");
        assert!(e.check(&Fault::Reboot(ip(1))).is_err(), "it may tear it");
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
                ..Records::default()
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
    fn no_stop_takes_a_damaged_copy_the_rule_still_needs() {
        let mut e = engine(3);
        e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        // Two copies are damaged: the set is below its rule, and both can
        // still heal.
        e.damaged(ip(1), "s");
        e.damaged(ip(2), "s");
        assert_eq!(e.slack("s"), Some(0));
        assert!(
            e.check(&Fault::Stop(ip(1))).is_ok(),
            "2 and 3 can heal, and the rule needs 2"
        );
        e.apply(&Fault::Stop(ip(1))).expect("checked");
        assert!(
            e.check(&Fault::Stop(ip(2))).is_err(),
            "a stop of the damaged copy of 2 leaves one copy that can heal, and the rule needs 2"
        );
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
        assert!(
            e.check(&Fault::Stop(ip(1))).is_err(),
            "a stop tears nothing, but holds down the copy that can heal"
        );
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

    /// The code can repair a lost copy between a disk error and the crash that
    /// answers it, so the crash is priced on a good copy. (`sim-shards`, seed
    /// 1326455729632478514: node 5 had torn its own copy, the engine admitted a
    /// disk error there for nothing, the node repaired the copy, and its crash
    /// tore it again where the rule needed every copy.) A shard that repairs
    /// nothing fills an empty copy, but never makes a damaged one good.
    #[test]
    fn a_disk_error_beside_a_lost_copy_is_priced_as_if_it_were_repaired() {
        let judged = |repairs: bool, lose: &dyn Fn(&mut Engine)| {
            let mut e = engine(2);
            e.declare("all", Some(Keep::All), [ip(1), ip(2)], None)
                .expect("rule given");
            e.set_repairs("all", repairs);
            lose(&mut e);
            assert!(e.is_lost(ip(2), "all"), "the copy is lost now");
            e.check_crash_error(ip(2))
        };
        let ruin_copy = |e: &mut Engine, shard: &str| {
            e.damaged(ip(2), shard);
            e.set_ruined(ip(2), shard, true);
        };
        let ruin = |e: &mut Engine| ruin_copy(e, "all");
        let wipe = |e: &mut Engine| {
            e.keyed(ip(1), "all");
            e.record(&Fault::Wipe(ip(2)));
            e.crash_landed(ip(2));
            e.restarted(ip(2));
        };
        for (repairs, lose) in [
            (true, &ruin as &dyn Fn(&mut Engine)),
            (true, &wipe),
            (false, &wipe),
        ] {
            assert!(
                matches!(judged(repairs, lose), Err(Refusal::Rule { .. })),
                "the copy is good again, and the crash tears it"
            );
        }
        assert!(judged(false, &ruin).is_ok(), "the copy is lost for good");
        // Two other good copies are enough for a majority of three.
        let mut e = engine(3);
        e.declare("m", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        ruin_copy(&mut e, "m");
        assert!(e.check_crash_error(ip(2)).is_ok(), "the rule has room");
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
        // One look for many records answers as a check of each one.
        for engine in [&repaired, &ruined] {
            for at in 1..=4 {
                for ids in [&[][..], &[7], &[7, 9]] {
                    let mut each = ids.iter().map(|id| Fault::Record(ip(at), "s".into(), *id));
                    assert_eq!(
                        engine.allows_records(ip(at), "s", ids.iter().copied()),
                        each.all(|fault| engine.check(&fault).is_ok()),
                        "records {ids:?} on machine {at}"
                    );
                }
            }
        }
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

    /// A copy that the code drops and lists again keeps its damage: the call
    /// lists a damaged copy, so the loss is the code's from then on.
    #[test]
    fn a_damaged_copy_the_code_lists_again_is_its_own_loss() {
        type Read = fn(&mut Engine);
        let whole: Read = |e| e.damaged(ip(1), "s");
        let record: Read = |e| {
            let damaged = Records {
                damaged: [1].into(),
                dirty: BTreeSet::new(),
                ..Records::default()
            };
            e.set_records(ip(1), "s", damaged);
        };
        for read in [whole, record] {
            let mut e = engine(2);
            e.declare("s", Some(Keep::Majority), [ip(1), ip(2)], None)
                .expect("rule given");
            e.repaired(ip(1), "s");
            read(&mut e);
            assert_eq!(e.unexplained_breaches().len(), 1, "nobody judged it");
            e.declare("s", None, [ip(2)], None).expect("rule kept");
            e.declare("s", None, [ip(1), ip(2)], None)
                .expect("rule kept");
            for _ in 0..2 {
                assert_eq!(e.below_rule().len(), 1);
                assert!(e.unexplained_breaches().is_empty(), "listed damaged");
                let before = e.version();
                read(&mut e);
                assert_eq!(e.version(), before, "the same read changes nothing");
            }
        }
    }

    /// The code lost four copies of six itself, and nobody judged the damage
    /// of a fifth. Neither the losses of the code nor a call that drops them
    /// explains it (#684).
    #[test]
    fn a_loss_nobody_judged_does_not_hide_behind_the_codes_own() {
        let mut e = engine(6);
        let all = [ip(1), ip(2), ip(3), ip(4), ip(5), ip(6)];
        e.declare("s", Some(Keep::AtLeast(3)), all, None)
            .expect("rule given");
        for at in [1, 2, 4, 6] {
            e.damaged(ip(at), "s");
        }
        assert_eq!(e.below_rule().len(), 1);
        assert!(
            e.unexplained_breaches().is_empty(),
            "the code listed four damaged copies"
        );
        e.repaired(ip(3), "s");
        e.damaged(ip(3), "s");
        assert_eq!(e.unexplained_breaches().len(), 1, "the damage of 3");
        e.declare("s", None, [ip(1), ip(2), ip(3)], None)
            .expect("rule kept");
        assert_eq!(
            e.unexplained_breaches().len(),
            1,
            "the call explains no loss that nobody judged"
        );
    }

    /// A group that shrinks can need a copy that a fault took before: the
    /// machine that leaves is the code's own doing, as for a declaration.
    #[test]
    fn a_loss_of_the_code_explains_no_later_breach() {
        let members = [ip(1), ip(2), ip(3)];
        let declare = |engine: &mut Engine, keep| {
            engine
                .declare("s", Some(keep), members, None)
                .expect("a rule is given");
        };
        // The rule goes up over a judged loss, then down again.
        let mut engine = engine(3);
        declare(&mut engine, Keep::Majority);
        engine
            .apply(&Fault::Damage(ip(1), "s".into()))
            .expect("one of three");
        declare(&mut engine, Keep::All);
        assert_eq!(engine.unexplained_breaches(), Vec::new(), "the call did it");
        declare(&mut engine, Keep::Majority);
        engine.repaired(ip(2), "s");
        engine.damaged(ip(2), "s");
        assert_eq!(engine.unexplained_breaches().len(), 1, "nobody did it");
    }

    /// The code lists a machine whose wipe is decided, so the wipe is
    /// cancelled. The first read of the copy shows damage and a write that
    /// is not synced, together. The damage was there before the call, so
    /// the breach is the code's own.
    #[test]
    fn a_first_read_after_a_cancelled_wipe_blames_the_call_for_the_damage() {
        let mut engine = engine(2);
        engine
            .declare("s", Some(Keep::Majority), [ip(1)], None)
            .expect("a rule is given");
        engine.apply(&Fault::Wipe(ip(2))).expect("it holds nothing");
        engine
            .declare("s", None, [ip(1)], Some([ip(1), ip(2)].into()))
            .expect("a rule is given");
        assert!(engine.wipe_cancelled(ip(2)), "the call needs the copy");
        let read = CopyRead {
            damaged: true,
            dirty: true,
            ..CopyRead::default()
        };
        engine.copy_read(ip(2), "s", read);
        assert_eq!(engine.below_rule().len(), 1, "one of two is damaged");
        assert_eq!(engine.unexplained_breaches(), Vec::new(), "the call did it");
    }

    /// The code asks for more copies while a record is damaged on two of
    /// three: the breach is its own. Then a second damage takes one of the
    /// two copies whole, which costs the record nothing. The read that shows
    /// it does not show the record repaired. (Seed 3623421509241416983 of
    /// `sim-shards`.)
    #[test]
    fn a_record_lost_with_its_copy_keeps_who_lost_it() {
        let record = |id| CopyRead {
            records: Records {
                damaged: BTreeSet::from([id]),
                dirty: BTreeSet::new(),
                ..Records::default()
            },
            ..CopyRead::default()
        };
        let whole = CopyRead {
            damaged: true,
            ruined: true,
            ..CopyRead::default()
        };
        let mut engine = engine(3);
        let declare = |engine: &mut Engine, copies| {
            engine
                .declare(
                    "s",
                    Some(Keep::AtLeast(copies)),
                    [ip(1), ip(2), ip(3)],
                    None,
                )
                .expect("a rule is given");
        };
        let read = |engine: &mut Engine, m, shown: CopyRead| {
            engine.expect_damage(ip(m));
            engine.copy_read(ip(m), "s", shown);
            engine.expect_nothing();
        };
        declare(&mut engine, 1);
        for m in [1, 2, 3] {
            read(&mut engine, m, CopyRead::default());
        }
        read(&mut engine, 2, record(7));
        read(&mut engine, 3, record(7));
        declare(&mut engine, 2);
        assert_eq!(engine.unexplained_breaches(), Vec::new(), "the call did it");
        read(&mut engine, 2, whole);
        assert_eq!(engine.unexplained_breaches(), Vec::new(), "still the call");
        read(&mut engine, 2, record(7));
        assert_eq!(engine.unexplained_breaches(), Vec::new(), "still the call");
        assert_eq!(engine.below_rule().len(), 1, "and still a breach");
    }

    #[test]
    fn a_stop_of_the_code_explains_no_breach_after_the_restart() {
        let mut engine = engine(3);
        engine
            .declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("a rule is given");
        engine.record(&Fault::Stop(ip(1)));
        engine.record(&Fault::Stop(ip(2)));
        assert_eq!(engine.unexplained_breaches(), Vec::new(), "the code did it");
        engine.restarted(ip(1));
        engine.repaired(ip(1), "s");
        engine.damaged(ip(1), "s");
        assert_eq!(engine.unexplained_breaches().len(), 1, "nobody did it");
    }

    #[test]
    fn a_member_that_leaves_takes_the_set_below_its_rule_by_the_code() {
        let mut e = engine(3);
        e.declare("g", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
            .expect("rule given");
        e.apply(&Fault::Wipe(ip(1))).expect("one loss fits");
        e.remove_member("g", ip(2));
        assert_eq!(e.below_rule().len(), 1, "one copy of two");
        assert_eq!(e.unexplained_breaches(), Vec::new());
    }

    /// The wipe was decided first, and the kill that lands erases the disk,
    /// whatever the code does in the last tick.
    #[test]
    fn a_crash_of_the_code_does_not_undo_a_decided_wipe() {
        for own in [Fault::Reboot(ip(1)), Fault::Stop(ip(1))] {
            let mut e = engine(3);
            e.declare("s", Some(Keep::Majority), [ip(1), ip(2), ip(3)], None)
                .expect("rule given");
            e.apply(&Fault::Wipe(ip(1))).expect("one loss fits");
            e.record(&own);
            assert!(e.is_lost(ip(1), "s"));
            e.crash_landed(ip(1));
            e.restarted(ip(1));
            assert!(e.copy(ip(1), "s").empty, "{own}: the disk is erased");
        }
    }

    /// The sim asks at the landing whether the wipe is still to land: a
    /// crash of the code between must not bring it back.
    #[test]
    fn a_crash_of_the_code_does_not_bring_a_cancelled_wipe_back() {
        let mut e = engine(2);
        e.declare("s", Some(Keep::Majority), [ip(1)], None)
            .expect("rule given");
        e.apply(&Fault::Wipe(ip(2)))
            .expect("machine 2 holds no copy");
        e.declare("s", None, [ip(1)], Some(vec![ip(1), ip(2)]))
            .expect("rule kept");
        e.record(&Fault::Reboot(ip(2)));
        assert!(e.wipe_cancelled(ip(2)), "the move still needs the copy");
        assert_eq!(e.live(ip(2)), Live::Crashing);
    }

    #[test]
    fn a_limited_machine_takes_only_its_kinds() {
        let mut e = engine(1);
        e.limit(ip(1), &[Kind::Reboot]);
        assert_eq!(e.allowed(), vec![Fault::Reboot(ip(1))]);
    }
}

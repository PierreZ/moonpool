//! Every order of a pending fault and an act of the code, on the fault
//! engine alone.
//!
//! The faults that paros found in the engine had one shape: a fault that was
//! admitted but not finished (a wipe that is decided, a crash that a disk
//! error paid for), then an act of the code before it finished (a
//! declaration, a write). This test runs every short sequence of such
//! events, then long random ones, and compares the engine after each event
//! with a model that shares no code with it.
//!
//! The world is three machines and a spare. Shard `s` keeps a majority of
//! machines 0, 1 and 2, and its records have keys. Shard `t` keeps every
//! copy of machines 2 and 3, so machine 2 holds two shards.
//!
//! # The model of blame
//!
//! The model keeps, for each copy and each record that is lost, who lost it,
//! from the moment it is lost until it is back:
//!
//! 1. A fault that the engine admitted has its losses judged when it is
//!    admitted, also those that land later (a decided wipe, a crash over a
//!    dirty copy, a crash that a disk error paid for).
//! 2. An act of the code loses its copies itself: its own crash, a write
//!    after it decided that crash, a copy it lists empty or damaged.
//! 3. Damage that nothing admitted is lost by nobody.
//! 4. A declaration that leaves a set below its rule cancels the admitted
//!    wipes of that set which did not land. When a set is then in a breach
//!    that nobody explains, the judged losses in it become the code's: the
//!    call rests on losses that were known. A loss of nobody stays.
//! 5. A set is in a breach that nobody explains when the copies it keeps,
//!    plus the copies its code lost, are fewer than its rule needs.
//!
//! Five rules more, which the engine has on purpose:
//!
//! 6. A loss of the code that every set has room for uses the room, as a
//!    judged fault does: it hides no later loss
//!    (`a_loss_nobody_judged_does_not_hide_behind_the_codes_own`).
//! 7. A declaration on a shard that is already in a breach nobody explains
//!    explains nothing (`a_call_excuses_nothing_on_a_shard_already_broken`).
//! 8. A declaration that takes away the room of a paid crash takes the shard
//!    out of the price: the crash is then the code's own there
//!    (`a_declaration_that_needs_more_takes_the_shard_out_of_a_paid_crash`).
//! 9. A paid crash holds its room from the disk error until it lands or the
//!    machine restarts: no other loss has it
//!    (`a_paid_crash_keeps_its_room_until_it_lands`).
//! 10. A loss of the code explains a breach only while it lasts. Once every
//!     set of the copy is within its rule, with no copy counted whose crash is
//!     paid for, the loss is a judged one and hides no later loss
//!     (`a_loss_of_the_code_explains_no_later_breach`).
//!
//! # What is required after every event
//!
//! - (a) The breaches that the engine calls unexplained are exactly those of
//!   rule 5.
//! - (b) A fault that the engine allows takes no set below its rule, when it
//!   is admitted and when it lands.
//! - (c) No fault the engine would allow now takes a set below its rule.
//! - (d) The sets the engine counts below their rule are those of the model,
//!   and so are the state of each machine and the wipes that are cancelled.
//! - (e) While no damage was lost by nobody, no breach is unexplained: an
//!   innocent program never sees the engine call its run red.
//!
//! `FAULT_ORDERS_DEEP=1`, in the release profile, runs every order of four
//! events and 400,000 random ones: about seven minutes.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use moonpool_sim::engine::{CopyRead, Engine, Fault, Keep, Live, Records};

/// The machines: the first three hold `s`, the last two hold `t`.
const M: usize = 4;
/// The shards, by name.
const NAMES: [&str; 2] = ["s", "t"];
const S: usize = 0;
const T: usize = 1;
/// The one record of `s` that a disk may lose alone.
const RECORD: u64 = 1;

/// What a cause is kept for: the whole copy, or the record.
const WHOLE: usize = 0;
const ONE: usize = 1;

fn ip(m: usize) -> IpAddr {
    IpAddr::from([10, 0, 1, u8::try_from(m + 1).expect("few machines")])
}

/// A small seeded random stream (`SplitMix64`), private to the test.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        let n = u64::try_from(n).expect("small n");
        usize::try_from(self.next() % n).expect("below n fits")
    }
}

/// A declaration of `s`: the rule it asks for, if any, and its sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Call {
    /// Restate the sets with no rule.
    Restate,
    /// Raise the rule to every copy.
    All,
    /// The rule of the start.
    Majority,
    /// Lower the rule to one copy.
    One,
    /// The members, and a next set with the spare in the place of machine 0.
    Move,
    /// The set of the move alone.
    MoveDone,
    /// The spare joins the members.
    AddSpare,
    /// Machine 1 leaves.
    Drop,
    /// The members of the start.
    Back,
}

const CALLS: [Call; 9] = [
    Call::Restate,
    Call::All,
    Call::Majority,
    Call::One,
    Call::Move,
    Call::MoveDone,
    Call::AddSpare,
    Call::Drop,
    Call::Back,
];

/// One event. Each is one act of the engine, of the code, or of nobody.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Event {
    // The engine's side.
    Reboot(usize),
    Stop(usize),
    Wipe(usize),
    Damage(usize, usize),
    DamageRecord(usize),
    /// A disk error that the code may answer with a crash of its own.
    DiskError(usize),
    /// The kill lands. A crash tears every dirty copy, or none.
    Lands {
        m: usize,
        torn: bool,
    },
    Restarted(usize),
    // The code's side.
    Declare(Call),
    Write(usize, usize),
    WriteRecord(usize),
    Sync(usize),
    /// The disk is read, and shows the copies as the code left them.
    Repair(usize, usize),
    RepairRecord(usize),
    /// A record of `s` lands on the disk of the machine.
    Keyed(usize),
    OwnReboot(usize),
    OwnStop(usize),
    // Nobody's side: damage that no fault admitted.
    Rot(usize, usize),
    RotRecord(usize),
}

impl Event {
    /// The fault to ask the engine for, when the event is one.
    fn fault(self) -> Option<Fault> {
        Some(match self {
            Self::Reboot(m) => Fault::Reboot(ip(m)),
            Self::Stop(m) => Fault::Stop(ip(m)),
            Self::Wipe(m) => Fault::Wipe(ip(m)),
            Self::Damage(m, shard) => Fault::Damage(ip(m), NAMES[shard].to_string()),
            Self::DamageRecord(m) => Fault::Record(ip(m), NAMES[S].to_string(), RECORD),
            _ => return None,
        })
    }
}

// ---------------------------------------------------------------------------
// The model. It shares no code with the engine.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Run {
    Up,
    CrashDecided,
    WipeDecided,
    Down,
    Stopped,
}

/// Who lost a copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Who {
    Judged,
    Code,
    Nobody,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "a model as plain as the rules: each flag is one fact of a rule"
)]
struct MachineModel {
    run: Run,
    /// A kill is decided and did not land.
    pending: bool,
    /// The kill that lands erases the disk.
    erases: bool,
    /// The engine admitted that wipe, so a declaration may cancel it.
    cancellable: bool,
    /// A declaration cancelled the wipe: the kill keeps the disk.
    cancelled: bool,
    /// The engine decided the kill: the simulator lets no write through.
    parked: bool,
    /// The code decided the last fault that took the machine down.
    own: bool,
    /// The shards whose room pays for a crash of the code, after a disk
    /// error; kept once the crash is decided.
    paid: Option<[bool; 2]>,
    /// The code decided its own crash, and it did not land.
    crashing_itself: bool,
}

/// One copy as its disk is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "a model as plain as the rules: each flag is one fact of a rule"
)]
struct CopyModel {
    empty: bool,
    damaged: bool,
    dirty: bool,
    record_damaged: bool,
    record_dirty: bool,
    /// The code listed it, and no read showed its disk since.
    unread: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ShardModel {
    rule: Rule,
    sets: Vec<BTreeSet<usize>>,
    keyed: bool,
    copies: [CopyModel; M],
    /// Who lost each machine's whole copy, and its record.
    who: [[Option<Who>; 2]; M],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rule {
    Majority,
    All,
    One,
}

impl Rule {
    fn needs(self, n: usize) -> usize {
        match self {
            Self::Majority => n / 2 + 1,
            Self::All => n,
            Self::One => n.min(1),
        }
    }

    fn keep(self) -> Keep {
        match self {
            Self::Majority => Keep::Majority,
            Self::All => Keep::All,
            Self::One => Keep::AtLeast(1),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Model {
    machines: Vec<MachineModel>,
    shards: [ShardModel; 2],
    /// Damage that nothing admitted struck some copy.
    rotted: bool,
}

/// A set below its rule, as `(shard, set)`.
type Sets = BTreeSet<(usize, usize)>;

impl Model {
    fn new() -> Self {
        let up = MachineModel {
            run: Run::Up,
            pending: false,
            erases: false,
            cancellable: false,
            cancelled: false,
            parked: false,
            own: false,
            paid: None,
            crashing_itself: false,
        };
        let shard = |rule, members: &[usize], keyed| ShardModel {
            rule,
            sets: vec![members.iter().copied().collect()],
            keyed,
            copies: [CopyModel::default(); M],
            who: [[None; 2]; M],
        };
        Self {
            rotted: false,
            machines: vec![up; M],
            shards: [
                shard(Rule::Majority, &[0, 1, 2], true),
                shard(Rule::All, &[2, 3], false),
            ],
        }
    }

    fn holds(&self, m: usize, s: usize) -> bool {
        self.shards[s].sets.iter().any(|set| set.contains(&m))
    }

    /// Whether machine `m` lost what `part` names of its copy of `s`.
    fn lost(&self, m: usize, s: usize, part: usize) -> bool {
        let copy = self.shards[s].copies[m];
        let run = self.machines[m].run;
        let whole = matches!(run, Run::Stopped | Run::WipeDecided)
            || copy.empty
            || copy.damaged
            || (run == Run::CrashDecided && copy.dirty);
        whole || (part == ONE && self.record_lost(m, s))
    }

    /// Whether the record of the copy is lost on its own, beside the copy.
    fn record_lost(&self, m: usize, s: usize) -> bool {
        let copy = self.shards[s].copies[m];
        copy.record_damaged || (self.machines[m].run == Run::CrashDecided && copy.record_dirty)
    }

    /// The copies of a set that are kept, with those of the code's own
    /// losses when `excused`: the least over the whole copies and the record.
    fn count(&self, s: usize, set: &BTreeSet<usize>, excused: bool) -> usize {
        let of = |part: usize| {
            let mut count = 0;
            for m in set {
                let kept = !self.lost(*m, s, part);
                let code = self.shards[s].who[*m][part] == Some(Who::Code);
                if kept || (excused && code) {
                    count += 1;
                }
            }
            count
        };
        of(WHOLE).min(of(ONE))
    }

    fn short(&self, s: usize, set: &BTreeSet<usize>, excused: bool) -> bool {
        self.count(s, set, excused) < self.shards[s].rule.needs(set.len())
    }

    /// Whether a set has room for a loss on `m`, past the code's own losses:
    /// a crash that is paid for on another machine holds its room (rule 9).
    fn has_room(&self, s: usize, set: &BTreeSet<usize>, m: usize) -> bool {
        let others: BTreeSet<usize> = set
            .iter()
            .copied()
            .filter(|at| *at != m && !self.machines[*at].paid.is_some_and(|paid| paid[s]))
            .collect();
        self.count(s, &others, true) >= self.shards[s].rule.needs(set.len())
    }

    fn sets_short(&self, excused: bool) -> Sets {
        let mut out = Sets::new();
        for s in [S, T] {
            for (index, set) in self.shards[s].sets.iter().enumerate() {
                if self.short(s, set, excused) {
                    out.insert((s, index));
                }
            }
        }
        out
    }

    /// Something happened to machine `m`: note who lost what is newly lost
    /// of each copy, and forget what is back.
    fn note(&mut self, m: usize, by: impl Fn(usize, usize) -> Who) {
        for s in [S, T] {
            let holds = self.holds(m, s);
            let mut code = Vec::new();
            for part in [WHOLE, ONE] {
                let lost = holds && self.lost(m, s, part);
                let who = &mut self.shards[s].who[m][part];
                if !lost {
                    *who = None;
                } else if who.is_none() {
                    // Rule 6: until the room is known, a loss of the code
                    // is a judged one.
                    let by = by(s, part);
                    if by == Who::Code {
                        code.push(part);
                        *who = Some(Who::Judged);
                    } else {
                        *who = Some(by);
                    }
                }
            }
            let short = self.shards[s]
                .sets
                .iter()
                .any(|set| set.contains(&m) && !self.has_room(s, set, m));
            if short {
                for part in code {
                    self.shards[s].who[m][part] = Some(Who::Code);
                }
            }
        }
    }

    /// Who loses the copies of `s` that machine `m` loses as it goes down.
    fn downer(&self, m: usize, s: usize) -> Who {
        let machine = &self.machines[m];
        let paid = machine.crashing_itself && machine.paid.is_some_and(|paid| paid[s]);
        if machine.own && !paid {
            Who::Code
        } else {
            Who::Judged
        }
    }

    fn note_down(&mut self, m: usize) {
        let who = [self.downer(m, S), self.downer(m, T)];
        self.note(m, |s, _| who[s]);
    }

    /// Whether the rule of `s` holds past the code's own losses when `m`
    /// loses its copy; `None` when it has none.
    fn room_without(&self, m: usize, s: usize) -> Option<bool> {
        self.holds(m, s).then(|| {
            self.shards[s]
                .sets
                .iter()
                .all(|set| self.has_room(s, set, m))
        })
    }

    /// The machine goes down by a fault of the engine or of the code.
    fn goes_down(&mut self, m: usize, to: Run, own: bool) {
        let machine = &mut self.machines[m];
        let was_down = machine.run == Run::Down;
        let after = match (machine.run, to) {
            (Run::Stopped, _) => Run::Stopped,
            (Run::WipeDecided, Run::CrashDecided) => Run::WipeDecided,
            _ => to,
        };
        if after != machine.run {
            machine.run = after;
            machine.own = own;
        }
        machine.pending |= !was_down;
        if to == Run::WipeDecided {
            machine.erases = true;
            machine.cancelled = false;
            machine.cancellable = !own;
        }
        machine.parked |= !own;
        // Only the crash is paid for, and only while it is the way the
        // machine goes down.
        let crashes = own && after == Run::CrashDecided;
        if !crashes {
            machine.paid = None;
        }
        machine.crashing_itself = crashes;
        self.note_down(m);
    }

    fn declare(&mut self, call: Call) {
        let broken_before = self.sets_short(true).iter().any(|(s, _)| *s == S);
        let rooms: Vec<Option<bool>> = (0..M).map(|m| self.room_without(m, S)).collect();
        let listed: BTreeSet<usize> = self.shards[S].sets.iter().flatten().copied().collect();
        let (rule, sets) = self.call(call);
        self.shards[S].rule = rule;
        self.shards[S].sets = sets;
        let now: BTreeSet<usize> = self.shards[S].sets.iter().flatten().copied().collect();
        // Rule 2: the code lists copies that hold nothing of the shard, or
        // hold damage.
        for m in 0..M {
            if !now.contains(&m) {
                self.shards[S].who[m] = [None; 2];
                self.shards[S].copies[m].unread = false;
            } else if !listed.contains(&m) {
                let keyed = self.shards[S].keyed;
                let copy = &mut self.shards[S].copies[m];
                copy.empty = keyed;
                copy.unread = true;
            }
        }
        for m in now.difference(&listed) {
            let copy = self.shards[S].copies[*m];
            let down = self.downer(*m, S);
            self.note(*m, |_, part| {
                if copy.empty || copy.damaged || (part == ONE && copy.record_damaged) {
                    Who::Code
                } else {
                    down
                }
            });
        }
        // Rule 8.
        for (m, before) in rooms.iter().enumerate() {
            let after = self.room_without(m, S);
            let machine = &mut self.machines[m];
            if let Some(paid) = &mut machine.paid {
                match (*before, after) {
                    (Some(true), Some(false)) | (_, None) => paid[S] = false,
                    (None, Some(true)) if !machine.crashing_itself => paid[S] = true,
                    _ => {}
                }
            }
        }
        // Rule 4: the wipes, then the blame.
        let needed: BTreeSet<usize> = self.shards[S]
            .sets
            .iter()
            .filter(|set| self.short(S, set, false))
            .flatten()
            .copied()
            .collect();
        for m in needed {
            if self.machines[m].run == Run::WipeDecided && self.machines[m].cancellable {
                let dirty = self
                    .shards
                    .iter()
                    .any(|shard| shard.copies[m].dirty || shard.copies[m].record_dirty);
                let machine = &mut self.machines[m];
                machine.erases = false;
                machine.cancellable = false;
                machine.cancelled = true;
                machine.run = if dirty { Run::Up } else { Run::CrashDecided };
                self.note_down(m);
            }
        }
        if !broken_before {
            let broken: BTreeSet<usize> = self.shards[S]
                .sets
                .iter()
                .filter(|set| self.short(S, set, true))
                .flatten()
                .copied()
                .collect();
            for m in broken {
                for who in &mut self.shards[S].who[m] {
                    if *who == Some(Who::Judged) {
                        *who = Some(Who::Code);
                    }
                }
            }
        }
    }

    /// The rule and the sets that `call` asks for.
    fn call(&self, call: Call) -> (Rule, Vec<BTreeSet<usize>>) {
        let shard = &self.shards[S];
        let set = |members: &[usize]| members.iter().copied().collect::<BTreeSet<usize>>();
        let sets = shard.sets.clone();
        match call {
            Call::Restate => (shard.rule, sets),
            Call::All => (Rule::All, sets),
            Call::Majority => (Rule::Majority, sets),
            Call::One => (Rule::One, sets),
            Call::Move => (shard.rule, vec![set(&[0, 1, 2]), set(&[1, 2, 3])]),
            Call::MoveDone => (shard.rule, vec![set(&[1, 2, 3])]),
            Call::AddSpare => (shard.rule, vec![set(&[0, 1, 2, 3])]),
            Call::Drop => (shard.rule, vec![set(&[0, 2])]),
            Call::Back => (shard.rule, vec![set(&[0, 1, 2])]),
        }
    }

    /// Whether `event` is possible now, the verdict of the engine aside.
    fn possible(&self, event: Event) -> bool {
        // The program of a machine runs until its kill lands.
        let runs = |m: usize| {
            let machine = &self.machines[m];
            machine.run == Run::Up || machine.pending
        };
        let up = |m: usize| runs(m) && !self.machines[m].parked;
        match event {
            Event::Reboot(m) | Event::Stop(m) | Event::Wipe(m) => !self.machines[m].parked,
            Event::Damage(m, s) => self.holds(m, s),
            Event::DamageRecord(m) => self.holds(m, S),
            Event::DiskError(m) => up(m) && !self.machines[m].pending,
            Event::Lands { m, torn } => {
                let machine = &self.machines[m];
                let dirty = self
                    .shards
                    .iter()
                    .any(|shard| shard.copies[m].dirty || shard.copies[m].record_dirty);
                let tears = dirty && !machine.erases && machine.run != Run::Up;
                machine.pending && (!torn || tears)
            }
            Event::Restarted(m) => {
                let machine = &self.machines[m];
                !machine.pending && matches!(machine.run, Run::Down | Run::Stopped)
            }
            Event::Declare(call) => {
                let shard = &self.shards[S];
                call == Call::Restate || self.call(call) != (shard.rule, shard.sets.clone())
            }
            Event::Write(m, s) => {
                let copy = self.shards[s].copies[m];
                up(m) && self.holds(m, s) && !copy.dirty && !copy.empty
            }
            Event::WriteRecord(m) => {
                let copy = self.shards[S].copies[m];
                up(m) && self.holds(m, S) && !copy.record_dirty && !copy.empty
            }
            Event::Sync(m) => {
                up(m)
                    && self
                        .shards
                        .iter()
                        .any(|shard| shard.copies[m].dirty || shard.copies[m].record_dirty)
            }
            Event::Repair(m, s) => {
                let copy = self.shards[s].copies[m];
                up(m) && self.holds(m, s) && (copy.damaged || copy.unread)
            }
            Event::RepairRecord(m) => {
                up(m) && self.holds(m, S) && self.shards[S].copies[m].record_damaged
            }
            Event::Keyed(m) => up(m) && self.holds(m, S) && self.shards[S].copies[m].empty,
            Event::OwnReboot(m) => {
                let machine = &self.machines[m];
                runs(m) && !machine.crashing_itself && machine.run != Run::Stopped
            }
            Event::OwnStop(m) => runs(m) && self.machines[m].run != Run::Stopped,
            // A fault on the disk of a stopped machine, or damage where it
            // is already, changes nothing a program sees.
            Event::Rot(m, s) => self.holds(m, s) && !self.shards[s].copies[m].damaged,
            Event::RotRecord(m) => self.holds(m, S) && !self.shards[S].copies[m].record_damaged,
        }
    }

    /// Apply `event`, which the engine allowed when it is a fault.
    fn apply(&mut self, event: Event) {
        self.happen(event);
        self.end_excuses();
    }

    /// Rule 10: the losses of the code whose breach is over are judged ones.
    fn end_excuses(&mut self) {
        for s in [S, T] {
            let firm = |m: &usize| !self.machines[*m].paid.is_some_and(|paid| paid[s]);
            let mut short = BTreeSet::new();
            for set in &self.shards[s].sets {
                let kept: BTreeSet<usize> = set.iter().copied().filter(firm).collect();
                if self.count(s, &kept, false) < self.shards[s].rule.needs(set.len()) {
                    short.extend(set.iter().copied());
                }
            }
            for m in (0..M).filter(|m| !short.contains(m)) {
                for who in &mut self.shards[s].who[m] {
                    if *who == Some(Who::Code) {
                        *who = Some(Who::Judged);
                    }
                }
            }
        }
    }

    /// The kill of machine `m` lands, and tears its dirty copies or none.
    fn lands(&mut self, m: usize, torn: bool) {
        let erases = self.machines[m].erases;
        for shard in &mut self.shards {
            let holds = shard.sets.iter().any(|set| set.contains(&m));
            let copy = &mut shard.copies[m];
            if torn && holds {
                copy.damaged |= copy.dirty;
                copy.record_damaged |= copy.record_dirty;
            }
            if erases {
                copy.damaged = false;
                copy.record_damaged = false;
                if holds {
                    copy.empty = true;
                    copy.unread = false;
                }
            }
            copy.dirty = false;
            copy.record_dirty = false;
        }
        let machine = &mut self.machines[m];
        machine.pending = false;
        machine.erases = false;
        machine.cancellable = false;
        machine.cancelled = false;
        machine.parked = false;
        machine.paid = None;
        machine.crashing_itself = false;
        if machine.run != Run::Stopped {
            machine.run = Run::Down;
        }
        // Rule 1: what lands was lost when it was decided.
        self.note(m, |_, _| Who::Nobody);
    }

    fn happen(&mut self, event: Event) {
        match event {
            Event::Reboot(m) => self.goes_down(m, Run::CrashDecided, false),
            Event::Stop(m) => self.goes_down(m, Run::Stopped, false),
            Event::Wipe(m) => self.goes_down(m, Run::WipeDecided, false),
            Event::OwnReboot(m) => self.goes_down(m, Run::CrashDecided, true),
            Event::OwnStop(m) => self.goes_down(m, Run::Stopped, true),
            Event::Damage(m, s) => {
                self.shards[s].copies[m].damaged = true;
                self.note(m, |_, _| Who::Judged);
            }
            Event::DamageRecord(m) => {
                self.shards[S].copies[m].record_damaged = true;
                self.note(m, |_, _| Who::Judged);
            }
            Event::DiskError(m) => {
                let room = |s| self.room_without(m, s) == Some(true);
                let mut paid = [room(S), room(T)];
                if let Some(before) = self.machines[m].paid {
                    paid[S] |= before[S];
                    paid[T] |= before[T];
                }
                self.machines[m].paid = Some(paid);
            }
            Event::Lands { m, torn } => self.lands(m, torn),
            Event::Restarted(m) => {
                self.machines[m].run = Run::Up;
                self.machines[m].own = false;
                self.note(m, |_, _| Who::Nobody);
            }
            Event::Declare(call) => self.declare(call),
            Event::Write(m, s) => {
                self.shards[s].copies[m].dirty = true;
                self.note_down(m);
            }
            Event::WriteRecord(m) => {
                self.shards[S].copies[m].record_dirty = true;
                self.note_down(m);
            }
            Event::Sync(m) => {
                for shard in &mut self.shards {
                    shard.copies[m].dirty = false;
                    shard.copies[m].record_dirty = false;
                }
                self.note(m, |_, _| Who::Nobody);
            }
            Event::Repair(m, s) => {
                self.shards[s].copies[m].damaged = false;
                self.shards[s].copies[m].unread = false;
                self.note(m, |_, _| Who::Nobody);
            }
            Event::RepairRecord(m) => {
                self.shards[S].copies[m].record_damaged = false;
                self.note(m, |_, _| Who::Nobody);
            }
            Event::Keyed(m) => {
                self.shards[S].copies[m].empty = false;
                self.note(m, |_, _| Who::Nobody);
            }
            Event::Rot(m, s) => {
                self.shards[s].copies[m].damaged = true;
                let who = self.rot(m, s);
                self.note(m, |_, _| who);
            }
            Event::RotRecord(m) => {
                self.shards[S].copies[m].record_damaged = true;
                let who = self.rot(m, S);
                self.note(m, |_, _| who);
            }
        }
    }

    /// The first read of a disk that shows damage ends what a listed copy
    /// may hold from before.
    fn read(&mut self, event: Event) {
        let (Event::Lands { m, .. } | Event::WriteRecord(m) | Event::Sync(m)) = event else {
            return;
        };
        let landed = matches!(event, Event::Lands { .. });
        for s in [S, T] {
            if self.holds(m, s) {
                let copy = &mut self.shards[s].copies[m];
                if copy.record_damaged || (landed && copy.damaged) {
                    copy.unread = false;
                }
            }
        }
    }

    /// Damage on a copy that no read showed since the code listed it was
    /// there before the call (rule 2); else nobody did it (rule 3).
    fn rot(&mut self, m: usize, s: usize) -> Who {
        if std::mem::take(&mut self.shards[s].copies[m].unread) {
            Who::Code
        } else {
            self.rotted = true;
            Who::Nobody
        }
    }
}

// ---------------------------------------------------------------------------
// The engine beside the model.
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct World {
    engine: Engine,
    model: Model,
}

impl World {
    fn new() -> Self {
        let mut engine = Engine::new();
        for m in 0..M {
            engine.add_machine(ip(m));
        }
        let model = Model::new();
        for (s, name) in NAMES.iter().enumerate() {
            let shard = &model.shards[s];
            let sets = ips(&shard.sets);
            engine
                .declare_sets(name, Some(shard.rule.keep()), sets)
                .expect("rule given");
            for m in shard.sets.iter().flatten() {
                if shard.keyed {
                    engine.keyed(ip(*m), name);
                }
                engine.repaired(ip(*m), name);
            }
        }
        Self { engine, model }
    }

    /// The simulator reads the disk of `m`: the engine learns of a damage
    /// that it admitted, and of a repair, from the read. A copy that is
    /// damaged whole shows no damaged record on its own.
    fn show_judged(&mut self, m: usize, s: usize) {
        let copy = self.model.shards[s].copies[m];
        let one = |shows: bool| -> BTreeSet<u64> {
            (shows && s == S).then_some(RECORD).into_iter().collect()
        };
        let read = CopyRead {
            damaged: copy.damaged,
            ruined: false,
            dirty: copy.dirty,
            records: Records {
                damaged: one(copy.record_damaged && !copy.damaged),
                dirty: one(copy.record_dirty),
                ..Records::default()
            },
            ..CopyRead::default()
        };
        self.engine.expect_damage(ip(m));
        self.engine.copy_read(ip(m), NAMES[s], read);
        self.engine.expect_nothing();
    }

    /// The records of `s` as the disk of `m` shows them.
    fn show_records(&mut self, m: usize) {
        let copy = self.model.shards[S].copies[m];
        let one = |shows: bool| -> BTreeSet<u64> { shows.then_some(RECORD).into_iter().collect() };
        let records = Records {
            damaged: one(copy.record_damaged),
            dirty: one(copy.record_dirty),
            ..Records::default()
        };
        self.engine.set_records(ip(m), NAMES[S], records);
    }

    /// Apply `event` to both sides. `None` when it is not possible now, or
    /// when the engine refuses it.
    fn step(&self, event: Event) -> Option<Result<Self, String>> {
        if !self.model.possible(event) {
            return None;
        }
        if let Some(fault) = event.fault()
            && self.engine.check(&fault).is_err()
        {
            return None;
        }
        if let Event::DiskError(m) = event
            && self.engine.check_crash_error(ip(m)).is_err()
        {
            return None;
        }
        let mut after = self.clone();
        after.model.apply(event);
        // Known gap (#804, point 10): a read blames the code for all the
        // damage on a machine that crashes itself, also for a fault that the
        // engine admitted there. The test tells the engine of that fault
        // itself, which the simulator does not do.
        let shown = match event {
            Event::Damage(m, _) => !self.model.machines[m].own,
            Event::Repair(..) => true,
            _ => false,
        };
        after.tell(event, shown);
        after.model.read(event);
        // (b): a judged fault costs no set its rule, now or as it lands.
        if event.fault().is_some() || matches!(event, Event::Lands { .. }) {
            let before = self.model.sets_short(false);
            let now = after.model.sets_short(false);
            if !now.is_subset(&before) {
                return Some(Err(format!(
                    "(b) {now:?} below the rule, before {before:?}"
                )));
            }
        }
        Some(after.judge().map(|()| after))
    }

    /// Tell the engine what happened, as the simulator does. `shown`: by a
    /// read of the disk.
    fn tell(&mut self, event: Event, shown: bool) {
        // A repair of the whole copy shows the record that is still damaged.
        if let Event::Damage(m, s) | Event::Repair(m, s) = event
            && shown
        {
            self.show_judged(m, s);
            return;
        }
        if let Some(fault) = event.fault() {
            self.engine.apply(&fault).expect("the engine allowed it");
            return;
        }
        match event {
            Event::DiskError(m) => self.engine.crash_paid(ip(m)),
            Event::Lands { m, .. } => {
                // The disk is read before the kill counts as landed; one
                // that a wipe erased shows no damage.
                for (s, name) in NAMES.iter().enumerate() {
                    if !self.model.holds(m, s) {
                        continue;
                    }
                    let copy = self.model.shards[s].copies[m];
                    if copy.damaged {
                        self.engine.damaged(ip(m), name);
                    } else if copy.empty && !copy.unread {
                        self.engine.repaired(ip(m), name);
                    }
                }
                self.show_records(m);
                self.engine.crash_landed(ip(m));
            }
            Event::Restarted(m) => self.engine.restarted(ip(m)),
            Event::Declare(_) => {
                let shard = &self.model.shards[S];
                let sets = ips(&shard.sets);
                self.engine
                    .declare_sets(NAMES[S], Some(shard.rule.keep()), sets)
                    .expect("rule given");
            }
            Event::Write(m, s) => self.engine.set_dirty(ip(m), NAMES[s], true),
            Event::Sync(m) => {
                for name in NAMES {
                    self.engine.set_dirty(ip(m), name, false);
                }
                self.show_records(m);
            }
            Event::Repair(m, s) => self.engine.repaired(ip(m), NAMES[s]),
            Event::WriteRecord(m) | Event::RepairRecord(m) | Event::RotRecord(m) => {
                self.show_records(m);
            }
            Event::Keyed(m) => self.engine.keyed(ip(m), NAMES[S]),
            Event::OwnReboot(m) => self.engine.record(&Fault::Reboot(ip(m))),
            Event::OwnStop(m) => self.engine.record(&Fault::Stop(ip(m))),
            Event::Rot(m, s) => self.engine.damaged(ip(m), NAMES[s]),
            _ => unreachable!("a fault is applied above"),
        }
    }

    /// The four requirements that hold in every state.
    fn judge(&self) -> Result<(), String> {
        for (m, machine) in self.model.machines.iter().enumerate() {
            let engine = self.engine.live(ip(m));
            let model = match machine.run {
                Run::Up => Live::Up,
                Run::CrashDecided => Live::Crashing,
                Run::WipeDecided => Live::Wiping,
                Run::Down => Live::Down,
                Run::Stopped => Live::Stopped,
            };
            if engine != model {
                return Err(format!("machine {m}: engine {engine:?}, model {model:?}"));
            }
            if self.engine.wipe_cancelled(ip(m)) != machine.cancelled {
                return Err(format!(
                    "machine {m}: the model has the wipe cancelled: {}",
                    machine.cancelled
                ));
            }
        }
        let same = |rule: &str, engine: Sets, model: Sets| {
            if engine == model {
                Ok(())
            } else {
                Err(format!("{rule} engine {engine:?}, model {model:?}"))
            }
        };
        let below = self.model.sets_short(false);
        same("(d)", sets(self.engine.below_rule()), below.clone())?;
        let unexplained = sets(self.engine.unexplained_breaches());
        if !self.model.rotted && !unexplained.is_empty() {
            return Err(format!("(e) nobody lost a copy, yet {unexplained:?}"));
        }
        same("(a)", unexplained, self.model.sets_short(true))?;
        let records = (0..M)
            .map(Event::DamageRecord)
            .filter(|event| self.model.possible(*event))
            .filter(|event| {
                let fault = event.fault().expect("a fault");
                self.engine.check(&fault).is_ok()
            });
        let allowed = self.engine.allowed();
        for event in allowed.iter().map(event_of).chain(records) {
            if !self.model.possible(event) {
                continue;
            }
            let mut after = self.model.clone();
            after.apply(event);
            let now = after.sets_short(false);
            if !now.is_subset(&below) {
                return Err(format!("(c) {event:?} is allowed, and {now:?} is short"));
            }
        }
        Ok(())
    }
}

fn ips(sets: &[BTreeSet<usize>]) -> Vec<BTreeSet<IpAddr>> {
    sets.iter()
        .map(|set| set.iter().copied().map(ip).collect())
        .collect()
}

/// The sets of an answer of the engine.
fn sets(answer: Vec<(String, usize, usize, usize, usize)>) -> Sets {
    answer
        .into_iter()
        .map(|(name, set, ..)| (usize::from(name == NAMES[T]), set))
        .collect()
}

fn event_of(fault: &Fault) -> Event {
    let m = (0..M)
        .find(|m| ip(*m) == fault.machine())
        .expect("a machine of the test");
    match fault {
        Fault::Reboot(_) => Event::Reboot(m),
        Fault::Stop(_) => Event::Stop(m),
        Fault::Wipe(_) => Event::Wipe(m),
        Fault::Damage(_, name) => Event::Damage(m, usize::from(name == NAMES[T])),
        Fault::Record(..) => Event::DamageRecord(m),
    }
}

/// Every event of the alphabet.
fn alphabet() -> Vec<Event> {
    let mut out: Vec<Event> = CALLS.into_iter().map(Event::Declare).collect();
    for m in 0..M {
        out.extend([
            Event::Reboot(m),
            Event::Stop(m),
            Event::Wipe(m),
            Event::DamageRecord(m),
            Event::DiskError(m),
            Event::Lands { m, torn: true },
            Event::Lands { m, torn: false },
            Event::Restarted(m),
            Event::WriteRecord(m),
            Event::Sync(m),
            Event::RepairRecord(m),
            Event::Keyed(m),
            Event::OwnReboot(m),
            Event::OwnStop(m),
            Event::RotRecord(m),
        ]);
        for s in [S, T] {
            out.extend([
                Event::Damage(m, s),
                Event::Write(m, s),
                Event::Repair(m, s),
                Event::Rot(m, s),
            ]);
        }
    }
    out
}

/// Run every sequence of `depth` events. Two orders that end in one state of
/// the engine and of the model go on as one.
fn every_order(depth: usize) -> usize {
    let alphabet = alphabet();
    let mut level: BTreeMap<String, (World, Vec<Event>)> = BTreeMap::new();
    level.insert(String::new(), (World::new(), Vec::new()));
    let mut states = 0;
    for _ in 0..depth {
        let mut next = BTreeMap::new();
        for (world, path) in level.into_values() {
            for event in &alphabet {
                let Some(after) = world.step(*event) else {
                    continue;
                };
                let mut path = path.clone();
                path.push(*event);
                match after {
                    Ok(after) => {
                        next.entry(state(&after)).or_insert((after, path));
                    }
                    Err(broken) => panic!("{broken}\nafter {path:?}"),
                }
            }
        }
        states += next.len();
        level = next;
    }
    states
}

/// The state of both sides, without the count of changes.
fn state(world: &World) -> String {
    let engine = format!("{:?}", world.engine);
    let version = format!("version: {}", world.engine.version());
    format!("{} {:?}", engine.replace(&version, ""), world.model)
}

/// How deep the orders go, and how many random ones run.
fn budget() -> (usize, u64) {
    if std::env::var_os("FAULT_ORDERS_DEEP").is_some() {
        (4, 400_000)
    } else {
        (3, 2_000)
    }
}

#[test]
fn every_short_order_of_faults_and_acts_is_judged_right() {
    let states = every_order(budget().0);
    println!("{states} states");
}

/// Run `path`, leaving out the events that are not possible: what broke.
fn replay(path: &[Event]) -> Option<String> {
    let mut world = World::new();
    for event in path {
        match world.step(*event) {
            Some(Ok(after)) => world = after,
            Some(Err(broken)) => return Some(broken),
            None => {}
        }
    }
    None
}

/// A short part of `path` that still breaks a requirement: drop one event at
/// a time while the rest does.
fn shorten(mut path: Vec<Event>) -> (String, Vec<Event>) {
    let mut broken = replay(&path).expect("the path breaks a requirement");
    let mut at = 0;
    while at < path.len() {
        let mut less = path.clone();
        less.remove(at);
        if let Some(still) = replay(&less) {
            broken = still;
            path = less;
            at = 0;
        } else {
            at += 1;
        }
    }
    (broken, path)
}

/// One quarter of the random orders. Four tests share the seeds, so that a
/// machine with several cores runs them side by side.
fn random_orders_are_judged_right(quarter: usize) {
    let alphabet = alphabet();
    for seed in (0..budget().1).skip(quarter).step_by(4) {
        let mut rng = Rng(seed);
        // Half of the seeds have no damage that nobody admitted.
        let rot = rng.below(2) == 0;
        let mut world = World::new();
        let mut path = Vec::new();
        while path.len() < 60 {
            let event = alphabet[rng.below(alphabet.len())];
            if !rot && matches!(event, Event::Rot(..) | Event::RotRecord(_)) {
                continue;
            }
            let Some(after) = world.step(event) else {
                continue;
            };
            path.push(event);
            if let Ok(after) = after {
                world = after;
            } else {
                let (broken, path) = shorten(path);
                panic!("seed {seed}: {broken}\nafter {path:?}");
            }
        }
    }
}

#[test]
fn long_random_orders_are_judged_right_first_quarter() {
    random_orders_are_judged_right(0);
}

#[test]
fn long_random_orders_are_judged_right_second_quarter() {
    random_orders_are_judged_right(1);
}

#[test]
fn long_random_orders_are_judged_right_third_quarter() {
    random_orders_are_judged_right(2);
}

#[test]
fn long_random_orders_are_judged_right_fourth_quarter() {
    random_orders_are_judged_right(3);
}

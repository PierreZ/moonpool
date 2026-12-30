//! The test of the fault engine alone.
//!
//! About ten machines hold a few dozen shards, so every machine holds copies
//! of several shards and one fault costs all of them at once. A small fake
//! program stands for the code: it declares the shards, moves some of them,
//! makes writes that are not synced yet, and repairs a lost copy after a
//! delay. The engine chooses the faults.
//!
//! An oracle that shares no code with the engine tries every case: for each
//! state it lists every pair of machine and fault and computes, with a plain
//! loop, which ones keep every shard inside its rule. At every step the set
//! of the engine must be the set of the oracle.
//!
//! Many seeds are judged; no seed is pinned.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use moonpool_sim::engine::{Engine, Fault, Keep, Kind};

const MACHINES: u8 = 10;
const SHARDS: usize = 36;
const STEPS: u64 = 250;
/// The seeds of each of the four tests that judge the engine.
const SEEDS: u64 = 8;
/// The machine whose group allows only reboots.
const REBOOT_ONLY: u8 = 10;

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

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

fn ip(last: u8) -> IpAddr {
    IpAddr::from([10, 0, 1, last])
}

// ---------------------------------------------------------------------------
// The oracle's own model of the world. It shares no code with the engine:
// machines and shards are plain indices, copies are flags in arrays.
// ---------------------------------------------------------------------------

const M: usize = MACHINES as usize;

/// Whether a machine runs, in the oracle's words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Run {
    Up,
    /// A crash is decided and has not landed: a copy with unsynced writes
    /// may be torn.
    CrashDecided,
    /// A wipe is decided and has not landed.
    WipeDecided,
    Down,
    Stopped,
}

#[derive(Debug, Clone)]
struct OracleShard {
    keep: Keep,
    members: Vec<usize>,
    next: Option<Vec<usize>>,
    /// The time of the last declaration that listed each machine.
    listed_at: [Option<u64>; M],
    /// Whether the disk shows damage in each machine's copy.
    damaged: [bool; M],
    /// Whether each machine's copy holds writes that are not synced.
    unsynced: [bool; M],
}

/// The oracle's world. A copy is whole when its machine runs with no crash
/// on its way, its disk shows no damage, and no wipe landed on its machine
/// after the last declaration that listed it (#628, "The model in short").
#[derive(Debug, Clone)]
struct World {
    clock: u64,
    run: [Run; M],
    /// The time the last wipe of each machine landed.
    wipe_landed_at: [Option<u64>; M],
    shards: Vec<OracleShard>,
}

/// The clean copies a rule needs out of `n`, computed again here.
fn oracle_needs(keep: Keep, n: usize) -> usize {
    match keep {
        Keep::Majority => n / 2 + 1,
        Keep::AllBut(k) => n.saturating_sub(k),
        Keep::All => n,
        Keep::AtLeast(k) => k.min(n),
    }
}

/// The index of a machine.
fn mi(ip: IpAddr) -> usize {
    match ip {
        IpAddr::V4(v4) => usize::from(v4.octets()[3]) - 1,
        IpAddr::V6(_) => unreachable!("the test uses IPv4"),
    }
}

/// The index of a shard.
fn si(name: &str) -> usize {
    name.trim_start_matches("shard ")
        .parse()
        .expect("shard names are `shard N`")
}

fn name(s: usize) -> String {
    format!("shard {s}")
}

fn machine(m: usize) -> IpAddr {
    ip(u8::try_from(m + 1).expect("few machines"))
}

/// A fault in the oracle's words: a kind, a machine, and the shard of a
/// damage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OFault {
    Reboot(usize),
    Stop(usize),
    Wipe(usize),
    Damage(usize, usize),
}

fn to_oracle(fault: &Fault) -> OFault {
    match fault {
        Fault::Reboot(m) => OFault::Reboot(mi(*m)),
        Fault::Stop(m) => OFault::Stop(mi(*m)),
        Fault::Wipe(m) => OFault::Wipe(mi(*m)),
        Fault::Damage(m, s) => OFault::Damage(mi(*m), si(s)),
        Fault::Record(..) => panic!("the engine never lists a record fault: {fault}"),
    }
}

fn to_engine(fault: OFault) -> Fault {
    match fault {
        OFault::Reboot(m) => Fault::Reboot(machine(m)),
        OFault::Stop(m) => Fault::Stop(machine(m)),
        OFault::Wipe(m) => Fault::Wipe(machine(m)),
        OFault::Damage(m, s) => Fault::Damage(machine(m), name(s)),
    }
}

impl OracleShard {
    fn holds(&self, m: usize) -> bool {
        self.members.contains(&m) || self.next.as_ref().is_some_and(|next| next.contains(&m))
    }
}

impl World {
    fn new() -> Self {
        Self {
            clock: 0,
            run: [Run::Up; M],
            wipe_landed_at: [None; M],
            shards: Vec::new(),
        }
    }

    /// Whether copy `(m, s)` is whole after `fault` (or now with `None`).
    fn whole_after(&self, fault: Option<OFault>, m: usize, s: usize) -> bool {
        let shard = &self.shards[s];
        let mut run = self.run[m];
        let mut damaged = shard.damaged[m];
        match fault {
            Some(OFault::Reboot(at)) if at == m => run = Run::CrashDecided,
            Some(OFault::Stop(at)) if at == m => run = Run::Stopped,
            Some(OFault::Wipe(at)) if at == m => run = Run::WipeDecided,
            Some(OFault::Damage(at, target)) if at == m && target == s => damaged = true,
            _ => {}
        }
        let torn = run == Run::CrashDecided && shard.unsynced[m];
        let runs = matches!(run, Run::Up | Run::Down | Run::CrashDecided);
        runs && !torn && !damaged && !self.erased(m, s)
    }

    fn lost_after(&self, fault: Option<OFault>, m: usize, s: usize) -> bool {
        !self.whole_after(fault, m, s)
    }

    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// Whether a wipe of `m` landed after the last declaration that listed
    /// it in shard `s`.
    fn erased(&self, m: usize, s: usize) -> bool {
        match (self.wipe_landed_at[m], self.shards[s].listed_at[m]) {
            (Some(wiped), Some(listed)) => wiped > listed,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }

    /// A decided crash or wipe lands.
    fn land(&mut self, m: usize) {
        if self.run[m] == Run::WipeDecided {
            self.wipe_landed_at[m] = Some(self.tick());
        }
        if self.run[m] != Run::Stopped {
            self.run[m] = Run::Down;
        }
        for shard in &mut self.shards {
            shard.unsynced[m] = false;
        }
    }

    /// The shards whose rule is broken now, with the set: `(shard, next)`.
    fn below_rule(&self) -> BTreeSet<(usize, bool)> {
        let mut out = BTreeSet::new();
        for (s, shard) in self.shards.iter().enumerate() {
            let mut sets = vec![(false, &shard.members)];
            if let Some(next) = &shard.next {
                sets.push((true, next));
            }
            for (next, set) in sets {
                if self.kept(None, set, s) < oracle_needs(shard.keep, set.len()) {
                    out.insert((s, next));
                }
            }
        }
        out
    }

    fn kept(&self, fault: Option<OFault>, set: &[usize], s: usize) -> usize {
        let mut count = 0;
        for m in set {
            if !self.lost_after(fault, *m, s) {
                count += 1;
            }
        }
        count
    }

    /// Whether `fault` keeps every set of every shard inside its rule: a set
    /// may only lose a copy while it keeps what its rule needs.
    fn keeps_rules(&self, fault: OFault) -> bool {
        let m = match fault {
            OFault::Reboot(m) | OFault::Stop(m) | OFault::Wipe(m) | OFault::Damage(m, _) => m,
        };
        for (s, shard) in self.shards.iter().enumerate() {
            // A fault on `m` changes only the copies of `m`.
            if !shard.holds(m) {
                continue;
            }
            let mut sets = vec![&shard.members];
            if let Some(next) = &shard.next {
                sets.push(next);
            }
            for set in sets {
                // A fault that takes `m`'s copy needs what the rule needs
                // on the other copies that are whole and running now: a
                // copy whose machine is down, or going down, comes back,
                // but only damage counts on it until it does (the first
                // damage of a copy heals: the code repairs it).
                let takes = !self.lost_after(None, m, s) && self.lost_after(Some(fault), m, s);
                if takes {
                    let heals = matches!(fault, OFault::Damage(_, target) if target == s);
                    let others = set
                        .iter()
                        .filter(|other| {
                            **other != m
                                && (self.running(**other)
                                    || (heals
                                        && matches!(
                                            self.run[**other],
                                            Run::Down | Run::CrashDecided
                                        )))
                                && !self.lost_after(None, **other, s)
                        })
                        .count();
                    if others < oracle_needs(shard.keep, set.len()) {
                        return false;
                    }
                }
                // A damaged copy can heal, a wiped or stopped one cannot
                // (nobody knows when a stop ends), and a second fault on a
                // damaged copy can leave it nothing to heal from. A wipe or a
                // stop of a copy that can heal, damage on a damaged copy, and
                // a crash of a damaged copy with unsynced writes keep the
                // copies that can heal at what the rule needs.
                let strikes = match fault {
                    OFault::Wipe(_) | OFault::Stop(_) => true,
                    OFault::Damage(_, target) => target == s && shard.damaged[m],
                    OFault::Reboot(_) => shard.damaged[m] && shard.unsynced[m],
                };
                if strikes && self.can_heal(m, s) {
                    let others = set
                        .iter()
                        .filter(|other| {
                            **other != m && self.can_heal(**other, s) && self.running(**other)
                        })
                        .count();
                    if others < oracle_needs(shard.keep, set.len()) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Whether machine `m` runs with no crash on its way.
    fn running(&self, m: usize) -> bool {
        matches!(self.run[m], Run::Up | Run::WipeDecided)
    }

    /// Whether copy `(m, s)` holds what it held, damaged or not: its
    /// machine is not stopped, no wipe of it is decided, and no wipe
    /// erased it.
    fn can_heal(&self, m: usize, s: usize) -> bool {
        !matches!(self.run[m], Run::Stopped | Run::WipeDecided) && !self.erased(m, s)
    }

    /// Every fault allowed now, by trying them all.
    fn allowed(&self) -> BTreeSet<Fault> {
        let mut out = BTreeSet::new();
        for m in 0..M {
            let limited = m == mi(ip(REBOOT_ONLY));
            let mut candidates = Vec::new();
            if self.run[m] == Run::Up {
                candidates.push(OFault::Reboot(m));
                if !limited {
                    candidates.push(OFault::Wipe(m));
                }
            }
            // A stop also holds down a machine that is down with a time to
            // come back.
            if !limited && matches!(self.run[m], Run::Up | Run::CrashDecided | Run::Down) {
                candidates.push(OFault::Stop(m));
            }
            if !limited {
                for (s, shard) in self.shards.iter().enumerate() {
                    if shard.holds(m) {
                        candidates.push(OFault::Damage(m, s));
                    }
                }
            }
            for fault in candidates {
                if self.keeps_rules(fault) {
                    out.insert(to_engine(fault));
                }
            }
        }
        out
    }

    fn slack(&self, s: usize) -> usize {
        let shard = &self.shards[s];
        let mut least = usize::MAX;
        let mut sets = vec![&shard.members];
        if let Some(next) = &shard.next {
            sets.push(next);
        }
        for set in sets {
            let kept = self.kept(None, set, s);
            least = least.min(kept.saturating_sub(oracle_needs(shard.keep, set.len())));
        }
        least
    }

    fn apply(&mut self, fault: OFault) {
        match fault {
            OFault::Reboot(m) => {
                if self.run[m] != Run::Stopped {
                    self.run[m] = Run::CrashDecided;
                }
            }
            OFault::Stop(m) => self.run[m] = Run::Stopped,
            OFault::Wipe(m) => {
                if self.run[m] != Run::Stopped {
                    self.run[m] = Run::WipeDecided;
                }
            }
            OFault::Damage(m, s) => self.shards[s].damaged[m] = true,
        }
    }

    fn declare(
        &mut self,
        s: usize,
        keep: Option<Keep>,
        members: Vec<usize>,
        next: Option<Vec<usize>>,
    ) {
        let now = self.tick();
        if s == self.shards.len() {
            self.shards.push(OracleShard {
                keep: keep.expect("a new shard gives its rule"),
                members: Vec::new(),
                next: None,
                listed_at: [None; M],
                damaged: [false; M],
                unsynced: [false; M],
            });
        }
        let shard = &mut self.shards[s];
        if let Some(keep) = keep {
            shard.keep = keep;
        }
        // Only a machine that the call adds holds a whole copy again.
        for m in members.iter().chain(next.iter().flatten()) {
            if !shard.holds(*m) {
                shard.listed_at[*m] = Some(now);
            }
        }
        shard.members = members;
        shard.next = next;
    }
}

// ---------------------------------------------------------------------------
// The fake program, which drives the world and the engine together.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum Due {
    /// A decided crash lands.
    Land(usize),
    /// A crashed or wiped machine runs again.
    Restart(usize),
    /// A stopped machine is restarted by hand.
    RestartStopped(usize),
    /// The store rewrites the damaged copy.
    Repair(usize, usize),
    /// The program drops the wiped copy and adds it back once it holds a
    /// whole copy again, if no later wipe started a new repair (the
    /// generation): restating a set refills nothing.
    Relist(usize, usize, u64),
}

/// What happened across a run that the test wants to see at least once
/// over all seeds.
#[derive(Debug, Default, Clone, Copy)]
struct Seen {
    pile_up: u64,
    waited_then_used: u64,
    loss_in_next_set: u64,
    crash_tore: u64,
}

impl Seen {
    fn add(&mut self, other: Self) {
        self.pile_up += other.pile_up;
        self.waited_then_used += other.waited_then_used;
        self.loss_in_next_set += other.loss_in_next_set;
        self.crash_tore += other.crash_tore;
    }
}

struct Program {
    rng: Rng,
    world: World,
    engine: Engine,
    due: Vec<(u64, u64, Due)>,
    order: u64,
    /// The repair generation of each wiped copy.
    generation: BTreeMap<(usize, usize), u64>,
    /// Shards seen with no room left, waiting for a repair.
    waiting: BTreeSet<usize>,
    trace: Vec<String>,
    seen: Seen,
}

fn draw_shard(rng: &mut Rng) -> (Keep, Vec<usize>) {
    let size = 3 + rng.below(3);
    let mut members = BTreeSet::new();
    while members.len() < size {
        members.insert(rng.below(M));
    }
    // `All` is rare: one such shard forbids every loss on its members.
    let keep = match rng.below(12) {
        0..=4 => Keep::Majority,
        5..=7 => Keep::AllBut(1),
        8 => Keep::AllBut(2),
        9 | 10 => Keep::AtLeast(2),
        _ => Keep::All,
    };
    (keep, members.into_iter().collect())
}

fn ips(set: &[usize]) -> Vec<IpAddr> {
    set.iter().map(|m| machine(*m)).collect()
}

fn engine_with_machines() -> Engine {
    let mut engine = Engine::new();
    for m in 0..M {
        engine.add_machine(machine(m));
    }
    engine.limit(ip(REBOOT_ONLY), &[Kind::Reboot]);
    engine
}

impl Program {
    fn new(seed: u64) -> Self {
        let mut program = Self {
            rng: Rng(seed),
            world: World::new(),
            engine: engine_with_machines(),
            due: Vec::new(),
            order: 0,
            generation: BTreeMap::new(),
            waiting: BTreeSet::new(),
            trace: Vec::new(),
            seen: Seen::default(),
        };
        for s in 0..SHARDS {
            let (keep, members) = draw_shard(&mut program.rng);
            program.declare(s, Some(keep), members, None);
        }
        program
    }

    fn after(&mut self, now: u64, delay: u64, due: Due) {
        self.order += 1;
        self.due.push((now + delay, self.order, due));
    }

    fn delay(&mut self, least: u64, spread: u64) -> u64 {
        least + self.rng.next() % spread
    }

    fn declare(
        &mut self,
        s: usize,
        keep: Option<Keep>,
        members: Vec<usize>,
        next: Option<Vec<usize>>,
    ) {
        self.trace
            .push(format!("declare {s} {keep:?} {members:?} {next:?}"));
        self.engine
            .declare(&name(s), keep, ips(&members), next.as_deref().map(ips))
            .expect("the shard has a rule");
        self.world.declare(s, keep, members, next);
    }

    fn fire(&mut self, now: u64, due: Due) {
        match due {
            Due::Land(m) => {
                // The crash tears what was not synced: half of the copies
                // with unsynced writes come back damaged.
                for s in 0..self.world.shards.len() {
                    if !self.world.shards[s].unsynced[m] {
                        continue;
                    }
                    if self.rng.chance(50) {
                        self.seen.crash_tore += 1;
                        self.world.shards[s].damaged[m] = true;
                        self.engine.damaged(machine(m), &name(s));
                        let delay = self.delay(3, 8);
                        self.after(now, delay, Due::Repair(m, s));
                    }
                }
                self.world.land(m);
                self.engine.crash_landed(machine(m));
                let delay = self.delay(1, 4);
                self.after(now, delay, Due::Restart(m));
            }
            Due::Restart(m) => {
                if self.world.run[m] == Run::Down {
                    self.world.run[m] = Run::Up;
                    self.engine.restarted(machine(m));
                }
            }
            Due::RestartStopped(m) => {
                self.world.run[m] = Run::Up;
                self.engine.restarted(machine(m));
            }
            Due::Repair(m, s) => {
                self.world.shards[s].damaged[m] = false;
                self.engine.repaired(machine(m), &name(s));
            }
            Due::Relist(m, s, generation) => {
                let current = self.generation.get(&(m, s)).copied();
                if current == Some(generation) && self.world.erased(m, s) {
                    let shard = self.world.shards[s].clone();
                    let without = |set: &[usize]| set.iter().copied().filter(|x| *x != m).collect();
                    self.declare(
                        s,
                        None,
                        without(&shard.members),
                        shard.next.as_deref().map(without),
                    );
                    self.declare(s, None, shard.members, shard.next);
                }
            }
        }
    }

    fn apply_engine_fault(&mut self, now: u64, fault: &Fault) {
        let of = to_oracle(fault);
        // Safety, judged by the oracle on its own model.
        assert!(
            self.world.keeps_rules(of),
            "the engine chose {fault}, which breaks a rule"
        );
        let m = mi(fault.machine());
        let holds: Vec<usize> = (0..self.world.shards.len())
            .filter(|s| self.world.shards[*s].holds(m))
            .collect();
        if !holds.is_empty() && holds.iter().all(|s| self.world.lost_after(None, m, *s)) {
            self.seen.pile_up += 1;
        }
        for &s in &holds {
            let loses = !self.world.lost_after(None, m, s) && self.world.lost_after(Some(of), m, s);
            if loses && self.waiting.remove(&s) {
                self.seen.waited_then_used += 1;
            }
            let in_next = self.world.shards[s]
                .next
                .as_ref()
                .is_some_and(|next| next.contains(&m));
            if loses && in_next {
                self.seen.loss_in_next_set += 1;
            }
        }
        let below_before = self.world.below_rule();
        self.trace.push(format!("fault {fault}"));
        self.world.apply(of);
        self.engine.apply(fault).expect("an allowed fault applies");
        let below_after = self.world.below_rule();
        assert!(
            below_after.is_subset(&below_before),
            "{fault} put a shard below its rule: {:?}",
            below_after.difference(&below_before).collect::<Vec<_>>()
        );
        match of {
            OFault::Reboot(_) => {
                let delay = self.delay(1, 3);
                self.after(now, delay, Due::Land(m));
            }
            OFault::Stop(_) => {
                let delay = self.delay(20, 20);
                self.after(now, delay, Due::RestartStopped(m));
            }
            OFault::Wipe(_) => {
                let delay = self.delay(1, 3);
                self.after(now, delay, Due::Land(m));
                for s in holds {
                    let generation = self.generation.entry((m, s)).or_default();
                    *generation += 1;
                    let generation = *generation;
                    let delay = self.delay(8, 16);
                    self.after(now, delay, Due::Relist(m, s, generation));
                }
            }
            OFault::Damage(_, s) => {
                let delay = self.delay(3, 8);
                self.after(now, delay, Due::Repair(m, s));
            }
        }
    }

    fn act(&mut self, now: u64) {
        let shards = self.world.shards.len();
        match self.rng.below(100) {
            0..=49 => {
                let rng = &mut self.rng;
                let chosen = self.engine.choose(&mut |n| rng.below(n));
                if let Some(fault) = chosen {
                    self.apply_engine_fault(now, &fault);
                }
            }
            50..=59 => {
                // Wipe a machine again while a repair of it runs, if the
                // engine allows it.
                let again: Vec<Fault> = self
                    .engine
                    .allowed()
                    .into_iter()
                    .filter(|fault| {
                        let m = mi(fault.machine());
                        matches!(fault, Fault::Wipe(_))
                            && (0..self.world.shards.len()).any(|s| self.world.erased(m, s))
                    })
                    .collect();
                if !again.is_empty() {
                    let fault = again[self.rng.below(again.len())].clone();
                    self.apply_engine_fault(now, &fault);
                }
            }
            60..=74 => {
                // A write that is not synced yet, or a sync. A machine whose
                // crash is decided does not write any more.
                let s = self.rng.below(shards);
                let shard = &self.world.shards[s];
                let members: Vec<usize> = shard
                    .members
                    .iter()
                    .chain(shard.next.iter().flatten())
                    .copied()
                    .collect();
                let m = members[self.rng.below(members.len())];
                if self.world.run[m] == Run::Up {
                    let unsynced = !self.world.shards[s].unsynced[m];
                    self.world.shards[s].unsynced[m] = unsynced;
                    self.engine.set_dirty(machine(m), &name(s), unsynced);
                }
            }
            75..=82 => {
                // Start a move: one member is replaced by another machine.
                let s = self.rng.below(shards);
                let shard = self.world.shards[s].clone();
                if shard.next.is_none() {
                    let mut next = shard.members.clone();
                    let out = self.rng.below(next.len());
                    let spare: Vec<usize> = (0..M).filter(|m| !next.contains(m)).collect();
                    next[out] = spare[self.rng.below(spare.len())];
                    next.sort_unstable();
                    self.declare(s, None, shard.members, Some(next));
                }
            }
            83..=88 => {
                // Finish a move.
                let s = self.rng.below(shards);
                if let Some(next) = self.world.shards[s].next.clone() {
                    self.declare(s, None, next, None);
                }
            }
            89..=90 => {
                // Abort a move.
                let s = self.rng.below(shards);
                let shard = self.world.shards[s].clone();
                if shard.next.is_some() {
                    self.declare(s, None, shard.members, None);
                }
            }
            91..=93 => {
                // The code stops itself: recorded, not judged.
                let m = self.rng.below(M);
                if self.world.run[m] == Run::Up {
                    let fault = Fault::Stop(machine(m));
                    self.trace.push(format!("record {fault}"));
                    self.world.apply(OFault::Stop(m));
                    self.engine.record(&fault);
                    let delay = self.delay(5, 10);
                    self.after(now, delay, Due::RestartStopped(m));
                }
            }
            94..=95 => {
                // The rule changes.
                let s = self.rng.below(shards);
                let keep = if self.rng.chance(50) {
                    Keep::Majority
                } else {
                    Keep::AllBut(1)
                };
                let shard = self.world.shards[s].clone();
                self.declare(s, Some(keep), shard.members, shard.next);
            }
            _ => {}
        }
    }

    fn compare(&mut self, now: u64) {
        let engine: BTreeSet<Fault> = self.engine.allowed().into_iter().collect();
        let oracle = self.world.allowed();
        assert_eq!(
            engine,
            oracle,
            "time {now}: the engine and the oracle disagree; engine only: {:?}; oracle only: {:?}",
            engine.difference(&oracle).collect::<Vec<_>>(),
            oracle.difference(&engine).collect::<Vec<_>>(),
        );
        let below: BTreeSet<(usize, bool)> = self
            .engine
            .below_rule()
            .into_iter()
            .map(|(shard, set, ..)| (si(&shard), set > 0))
            .collect();
        assert_eq!(
            below,
            self.world.below_rule(),
            "time {now}: shards below their rule"
        );
        for s in 0..self.world.shards.len() {
            let slack = self.world.slack(s);
            assert_eq!(
                self.engine.slack(&name(s)),
                Some(slack),
                "slack of shard {s}"
            );
            if slack == 0 {
                self.waiting.insert(s);
            }
        }
        // A machine whose every copy is lost takes reboots and wipes free.
        for m in 0..M {
            if m == mi(ip(REBOOT_ONLY)) || self.world.run[m] != Run::Up {
                continue;
            }
            let all_lost = (0..self.world.shards.len())
                .filter(|s| self.world.shards[*s].holds(m))
                .all(|s| self.world.lost_after(None, m, s));
            if all_lost {
                assert!(
                    engine.contains(&Fault::Wipe(machine(m))),
                    "a lost machine takes a wipe"
                );
                assert!(
                    engine.contains(&Fault::Reboot(machine(m))),
                    "a lost machine takes a reboot"
                );
            }
        }
    }

    fn run(mut self) -> (Vec<String>, Seen) {
        for now in 0..STEPS {
            self.due.sort_by_key(|(at, order, _)| (*at, *order));
            let ready = self.due.partition_point(|(at, _, _)| *at <= now);
            let fired: Vec<(u64, u64, Due)> = self.due.drain(..ready).collect();
            for (_, _, due) in fired {
                self.fire(now, due);
            }
            self.act(now);
            self.compare(now);
        }
        (self.trace, self.seen)
    }
}

/// Run the seeds `from..to` and check the engine against the oracle.
fn judge_seeds(from: u64, to: u64) -> Seen {
    let mut seen = Seen::default();
    for seed in from..to {
        let (_, one) = Program::new(seed).run();
        seen.add(one);
    }
    seen
}

/// Check what a share of the seeds must have seen.
fn assert_seen(seen: Seen) {
    eprintln!("seen: {seen:?}");
    assert!(seen.pile_up > 0, "no fault piled up on a lost machine");
    assert!(
        seen.waited_then_used > 0,
        "no shard waited for a repair and went on"
    );
    assert!(
        seen.loss_in_next_set > 0,
        "no loss landed in the next set of a move"
    );
    assert!(seen.crash_tore > 0, "no crash tore a copy");
}

// Four tests, so that nextest runs the seeds in parallel.

#[test]
fn the_engine_finds_every_allowed_fault_and_only_those_1() {
    assert_seen(judge_seeds(0, SEEDS));
}

#[test]
fn the_engine_finds_every_allowed_fault_and_only_those_2() {
    assert_seen(judge_seeds(SEEDS, 2 * SEEDS));
}

#[test]
fn the_engine_finds_every_allowed_fault_and_only_those_3() {
    assert_seen(judge_seeds(2 * SEEDS, 3 * SEEDS));
}

#[test]
fn the_engine_finds_every_allowed_fault_and_only_those_4() {
    assert_seen(judge_seeds(1 << 32, (1 << 32) + SEEDS));
}

/// A wipe in the middle of a repair is allowed, and the repair starts again:
/// the copy counts only once a declaration made after the second wipe
/// adds it back (a drop, then an add); restating the set is no repair.
#[test]
fn a_wipe_in_the_middle_of_a_repair_is_allowed() {
    let mut world = World::new();
    let mut engine = engine_with_machines();
    let members = vec![0, 1, 2];
    engine
        .declare(&name(0), Some(Keep::Majority), ips(&members), None)
        .expect("rule given");
    world.declare(0, Some(Keep::Majority), members.clone(), None);
    let check = |engine: &Engine, world: &World| {
        let ours: BTreeSet<Fault> = engine.allowed().into_iter().collect();
        assert_eq!(ours, world.allowed());
    };
    engine
        .apply(&to_engine(OFault::Wipe(0)))
        .expect("one loss fits");
    world.apply(OFault::Wipe(0));
    engine.crash_landed(machine(0));
    engine.restarted(machine(0));
    world.land(0);
    world.run[0] = Run::Up;
    check(&engine, &world);
    // The repair runs: the copy is still empty. A second wipe is free.
    assert!(!engine.allowed().contains(&Fault::Wipe(machine(1))));
    engine
        .apply(&Fault::Wipe(machine(0)))
        .expect("free: the copy is lost");
    world.apply(OFault::Wipe(0));
    engine.crash_landed(machine(0));
    engine.restarted(machine(0));
    world.land(0);
    world.run[0] = Run::Up;
    check(&engine, &world);
    assert_eq!(
        engine.slack(&name(0)),
        Some(0),
        "still waiting for the repair"
    );
    // Listing the set again refills nothing: the copy stays lost.
    engine
        .declare(&name(0), None, ips(&members), None)
        .expect("rule kept");
    world.declare(0, None, members.clone(), None);
    check(&engine, &world);
    assert_eq!(
        engine.slack(&name(0)),
        Some(0),
        "a restated set is no repair"
    );
    // The repair that started again ends: the program drops the copy and
    // adds it back.
    engine
        .declare(&name(0), None, ips(&[1, 2]), None)
        .expect("rule kept");
    world.declare(0, None, vec![1, 2], None);
    engine
        .declare(&name(0), None, ips(&members), None)
        .expect("rule kept");
    world.declare(0, None, members, None);
    check(&engine, &world);
    assert_eq!(engine.slack(&name(0)), Some(1));
}

#[test]
fn the_same_seed_gives_the_same_run() {
    for seed in [3, u64::MAX / 7] {
        let (first, _) = Program::new(seed).run();
        let (second, _) = Program::new(seed).run();
        assert_eq!(first, second, "seed {seed} ran two ways");
    }
}

/// The machines that hold at least one copy and may lose it: the machine
/// whose group allows only reboots never loses one.
fn holders(world: &World) -> Vec<usize> {
    (0..M)
        .filter(|m| *m != mi(ip(REBOOT_ONLY)))
        .filter(|m| world.shards.iter().any(|shard| shard.holds(*m)))
        .collect()
}

/// The largest set of machines that can all be lost at once, over every
/// subset.
fn largest_loss(world: &World) -> usize {
    let holders = holders(world);
    let mut best = 0;
    for mask in 0u32..(1 << holders.len()) {
        let lost: Vec<usize> = holders
            .iter()
            .enumerate()
            .filter(|(at, _)| mask & (1 << at) != 0)
            .map(|(_, m)| *m)
            .collect();
        let fits = world.shards.iter().all(|shard| {
            let kept = shard.members.iter().filter(|m| !lost.contains(m)).count();
            kept >= oracle_needs(shard.keep, shard.members.len())
        });
        if fits {
            best = best.max(lost.len());
        }
    }
    best
}

#[test]
fn the_engine_reaches_a_maximal_loss_and_often_the_largest() {
    let seeds = 200u64;
    let mut reached_largest = 0;
    let mut gaps = BTreeMap::<usize, u64>::new();
    for seed in 0..seeds {
        let mut rng = Rng(seed ^ 0x5EED);
        let mut world = World::new();
        let mut engine = engine_with_machines();
        // Fewer shards here, so that the largest loss is often above zero.
        for s in 0..12 {
            let (keep, members) = draw_shard(&mut rng);
            let keep = if keep == Keep::All {
                Keep::Majority
            } else {
                keep
            };
            engine
                .declare(&name(s), Some(keep), ips(&members), None)
                .expect("rule given");
            world.declare(s, Some(keep), members, None);
        }
        // Only wipes, so that `choose` picks among losses.
        for m in 0..M {
            let kinds: &[Kind] = if m == mi(ip(REBOOT_ONLY)) {
                &[]
            } else {
                &[Kind::Wipe]
            };
            engine.limit(machine(m), kinds);
        }
        let largest = largest_loss(&world);
        let holders = holders(&world);
        let mut lost = BTreeSet::new();
        let mut rounds = 0;
        // Until the oracle sees no machine that can take one more loss.
        while holders
            .iter()
            .any(|m| !lost.contains(m) && world.keeps_rules(OFault::Wipe(*m)))
        {
            rounds += 1;
            assert!(
                rounds < 10_000,
                "seed {seed}: the engine stopped choosing new losses"
            );
            let fault = engine
                .choose(&mut |n| rng.below(n))
                .expect("a loss is still allowed");
            assert!(
                world.keeps_rules(to_oracle(&fault)),
                "{fault} breaks a rule"
            );
            world.apply(to_oracle(&fault));
            engine.apply(&fault).expect("allowed");
            // The wipe lands and the machine comes back empty.
            let m = mi(fault.machine());
            world.land(m);
            world.run[m] = Run::Up;
            engine.crash_landed(fault.machine());
            engine.restarted(fault.machine());
            if holders.contains(&m) {
                lost.insert(m);
            }
        }
        // Maximal: the oracle finds no machine that can take one more loss.
        for m in &holders {
            if !lost.contains(m) {
                assert!(
                    !world.keeps_rules(OFault::Wipe(*m)),
                    "seed {seed}: machine {m} could still be lost"
                );
            }
        }
        assert!(
            lost.len() <= largest,
            "seed {seed}: more than the largest loss"
        );
        *gaps.entry(largest - lost.len()).or_default() += 1;
        if lost.len() == largest {
            reached_largest += 1;
        }
    }
    eprintln!("gap to the largest loss over {seeds} seeds (gap: seeds): {gaps:?}");
    assert!(
        reached_largest * 4 >= seeds,
        "the engine reached the largest loss on only {reached_largest} of {seeds} seeds"
    );
}

//! The description of a system of roles: [`System`].

use std::any::{Any, TypeId};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use moonpool_machine::{Done, Follow, Label, Modeled, Networked, NodeId, State, WriteOf};

use crate::walk::panic_message;
use crate::world::{SharedModel, Taken, observer, reached_site};
use crate::{
    Cx, DEFAULT_MAILBOX, Entry, Envelope, Harness, Model, Move, Phase, Rng, Run, Stage, Walk, World,
};

type Judge<Msg, L> = Box<dyn Fn(&World<Msg, L>) -> Result<(), String>>;
type Topology<Msg, L> = Box<dyn Fn(&mut Rng, &mut World<Msg, L>)>;
type Start<Msg, L> = Box<dyn Fn(&World<Msg, L>) -> Label>;

/// A move of the system, with its weights in the three phases.
pub(crate) struct Made<Msg: Clone + fmt::Debug + 'static, L: Default + 'static> {
    pub(crate) name: Move,
    weight: Weight,
    #[expect(clippy::type_complexity, reason = "one closure, named once")]
    pub(crate) act: Box<dyn Fn(&mut Stage<'_, '_, Msg, L>)>,
}

/// Everything that each run of a system shares.
pub(crate) struct Parts<Msg: Clone + fmt::Debug + 'static, L: Default + 'static> {
    pub(crate) topology: Vec<Topology<Msg, L>>,
    pub(crate) immortal: BTreeSet<NodeId>,
    pub(crate) moves: Vec<Made<Msg, L>>,
    pub(crate) always: Vec<(&'static str, Judge<Msg, L>)>,
    pub(crate) eventually: Vec<(&'static str, Judge<Msg, L>)>,
    pub(crate) observers: Rc<Vec<(TypeId, Box<dyn Any>)>>,
    pub(crate) model: Option<(SharedModel, Start<Msg, L>)>,
    pub(crate) must_reach: Vec<&'static str>,
}

/// How often the walk draws a move, against 45 for a delivery and 3 for a
/// crash. In the settle phase a weight is a switch: each round makes the move
/// once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Weight([u32; 3]);

impl Weight {
    /// In every phase.
    #[must_use]
    pub const fn always(weight: u32) -> Self {
        Self([weight; 3])
    }

    /// While the faults are on.
    #[must_use]
    pub const fn chaos(weight: u32) -> Self {
        Self([weight, 0, 0])
    }

    /// After the faults stopped.
    #[must_use]
    pub const fn quiet(weight: u32) -> Self {
        Self([0, weight, weight])
    }
}

/// A system of roles, their clients and their judges. It makes the walks.
///
/// The user writes the roles and says what must hold. The kit owns the world:
/// the messages in flight, one disk for each node, and the crashes. A node may
/// crash at any time, and at each [`CrashPoint`](crate::CrashPoint) inside a
/// step.
///
/// `Msg` is the message type that the roles share. `L` is a ledger: a value
/// that lives for one run, for an oracle that must remember the past.
pub struct System<Msg: Clone + fmt::Debug + 'static, L: Default + 'static = ()> {
    parts: Parts<Msg, L>,
    observers: Vec<(TypeId, Box<dyn Any>)>,
}

/// The nodes of one run, while its topology is drawn.
pub struct Nodes<'a, Msg: Clone + fmt::Debug + 'static, L: Default + 'static>(
    &'a mut World<Msg, L>,
);

impl<Msg: Clone + fmt::Debug + 'static, L: Default + 'static> Nodes<'_, Msg, L> {
    /// Add one node, with what its disk holds at the start.
    ///
    /// # Panics
    ///
    /// When a node has this name.
    pub fn add<M>(&mut self, id: NodeId, config: M::Config, disk: M::Disk)
    where
        M: Modeled + Networked<Message = Msg, Input: Clone> + 'static,
        WriteOf<M>: Clone,
    {
        self.0.add::<M>(id, config, disk);
    }
}

impl<Msg: Clone + fmt::Debug + 'static, L: Default + 'static> Default for System<Msg, L> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Msg: Clone + fmt::Debug + 'static, L: Default + 'static> System<Msg, L> {
    /// A system with no node.
    #[must_use]
    pub fn new() -> Self {
        Self {
            parts: Parts {
                topology: Vec::new(),
                immortal: BTreeSet::new(),
                moves: Vec::new(),
                always: Vec::new(),
                eventually: Vec::new(),
                observers: Rc::default(),
                model: None,
                must_reach: Vec::new(),
            },
            observers: Vec::new(),
        }
    }

    /// Add the nodes `ids` with the role `M`, each with an empty disk.
    #[must_use]
    pub fn machines<M>(
        self,
        ids: impl IntoIterator<Item = NodeId>,
        config: impl Fn(NodeId) -> M::Config + 'static,
    ) -> Self
    where
        M: Modeled + Networked<Message = Msg, Input: Clone, Disk: Default> + 'static,
        WriteOf<M>: Clone,
    {
        let ids: Vec<NodeId> = ids.into_iter().collect();
        self.topology(move |_, nodes| {
            for id in &ids {
                nodes.add::<M>(*id, config(*id), M::Disk::default());
            }
        })
    }

    /// Add nodes that each seed draws: how many acceptors, which quorums.
    #[must_use]
    pub fn topology(mut self, draw: impl Fn(&mut Rng, &mut Nodes<'_, Msg, L>) + 'static) -> Self {
        self.parts
            .topology
            .push(Box::new(move |rng, world| draw(rng, &mut Nodes(world))));
        self
    }

    /// The walk never crashes these nodes, at any point. Only
    /// [`Stage::crash`] does. For a party of the test, such as a client: a role
    /// of the system crashes.
    #[must_use]
    pub fn never_crash(mut self, ids: impl IntoIterator<Item = NodeId>) -> Self {
        self.parts.immortal.extend(ids);
        self
    }

    /// Add a move that the walk draws: a client asks, a timer fires, or a
    /// steer brings the run near a rare state.
    ///
    /// # Panics
    ///
    /// When a move has this name.
    #[must_use]
    pub fn on(
        mut self,
        name: &'static str,
        weight: Weight,
        act: impl Fn(&mut Stage<'_, '_, Msg, L>) + 'static,
    ) -> Self {
        let name = Move(name);
        let known = self.parts.moves.iter().any(|made| made.name == name);
        assert!(!known, "two moves have the name {name:?}");
        self.parts.moves.push(Made {
            name,
            weight,
            act: Box::new(act),
        });
        self
    }

    /// Safety: what must hold after each delivery and each step.
    #[must_use]
    pub fn always(
        mut self,
        name: &'static str,
        holds: impl Fn(&World<Msg, L>) -> Result<(), String> + 'static,
    ) -> Self {
        self.parts.always.push((name, Box::new(holds)));
        self
    }

    /// Liveness: what must become true once the faults stopped. `Err` says
    /// what is missing.
    #[must_use]
    pub fn eventually(
        mut self,
        name: &'static str,
        holds: impl Fn(&World<Msg, L>) -> Result<(), String> + 'static,
    ) -> Self {
        self.parts.eventually.push((name, Box::new(holds)));
        self
    }

    /// Look at each step of the role `M` once its writes are on the disk, and
    /// write to the ledger what an oracle must remember. A crash may still
    /// lose a [`relaxed`](moonpool_machine::Durable::relaxed) write that is
    /// here.
    #[must_use]
    pub fn observe<M: Modeled + Networked<Message = Msg> + 'static>(
        mut self,
        see: impl Fn(&mut L, NodeId, &Done<'_, M>) + 'static,
    ) -> Self {
        self.observers
            .push((TypeId::of::<M>(), observer::<M, L>(see)));
        self
    }

    /// Put a model beside the walk. It takes the label of each step, and of
    /// each crash, and its state must equal the view of each node.
    ///
    /// `start` gives the initial action of the model for the topology of the
    /// run. `moonpool_quint::Follower` is the model for a Quint file.
    #[must_use]
    pub fn model(
        mut self,
        model: impl Follow + 'static,
        start: impl Fn(&World<Msg, L>) -> Label + 'static,
    ) -> Self {
        self.parts.model = Some((Rc::new(RefCell::new(model)), Box::new(start)));
        self
    }

    /// Definitions of the model that some seed of a campaign must make true.
    /// The campaign fails when no seed does.
    #[must_use]
    pub fn must_reach(mut self, names: impl IntoIterator<Item = &'static str>) -> Self {
        self.parts.must_reach.extend(names);
        self
    }

    fn share(mut self) -> Rc<Parts<Msg, L>> {
        assert!(
            self.parts.must_reach.is_empty() || self.parts.model.is_some(),
            "must_reach names definitions of a model: call System::model"
        );
        self.parts.observers = Rc::new(self.observers);
        Rc::new(self.parts)
    }

    /// The walk of the system, with every setting of a [`Walk`].
    ///
    /// # Panics
    ///
    /// When the system has [`must_reach`](Self::must_reach) and no model.
    #[must_use]
    pub fn walk(self) -> Walk<World<Msg, L>> {
        walk(&self.share(), Script::default())
    }

    /// One run, moved by hand: a schedule that a seed found becomes a test.
    ///
    /// # Panics
    ///
    /// As [`walk`](Self::walk).
    #[must_use]
    pub fn harness(self, seed: u64) -> Harness<World<Msg, L>> {
        harness(&self.share(), seed, &Script::default())
    }

    /// Run a trace of the model on the code: a counterexample of a model
    /// checker, for example. `states` are the variables of the model in each
    /// state, as `ItfTrace::variables` of `moonpool-quint` gives them.
    ///
    /// A trace has states and no names of actions. So for each state, this
    /// looks for the steps of the code that bring the model to it: a delivery,
    /// a move, a crash. Then it runs them all with the model and the judges.
    /// A message stays in flight after its delivery, as in a model that keeps
    /// its messages in a set.
    ///
    /// # Errors
    ///
    /// The first state that no step of the code reaches. The model allows
    /// something there that the code does not do, or the view is too small.
    ///
    /// # Panics
    ///
    /// When the system has no model. When a judge refuses the run: the trace
    /// shows a bug of the code.
    pub fn replay(self, states: &[State]) -> Result<Run<World<Msg, L>>, String> {
        let parts = self.share();
        let script = search(&parts, states)?;
        Ok(harness(&parts, 1, &script).into_run())
    }

    /// The walk of the system, where each seed starts at the end of a trace of
    /// the model, and then goes on at random with faults. The trace is a rare
    /// state that the model checker found.
    ///
    /// # Errors
    ///
    /// As [`replay`](Self::replay).
    ///
    /// # Panics
    ///
    /// When the system has no model.
    pub fn steer(self, states: &[State]) -> Result<Walk<World<Msg, L>>, String> {
        let parts = self.share();
        let script = search(&parts, states)?;
        Ok(walk(&parts, script))
    }
}

fn walk<Msg: Clone + fmt::Debug + 'static, L: Default + 'static>(
    parts: &Rc<Parts<Msg, L>>,
    script: Script,
) -> Walk<World<Msg, L>> {
    let moves = parts.moves.iter().map(|made| (made.name, made.weight.0));
    let shared = Rc::clone(parts);
    let mut walk = Walk::new()
        .moves(moves.collect())
        .scripted(!script.plays.is_empty())
        .model(move |cx| begin(&shared, &script, cx));
    for name in &parts.must_reach {
        walk = walk.expect_sometimes(&reached_site(name));
    }
    walk
}

fn harness<Msg: Clone + fmt::Debug + 'static, L: Default + 'static>(
    parts: &Rc<Parts<Msg, L>>,
    seed: u64,
    script: &Script,
) -> Harness<World<Msg, L>> {
    Harness::build(seed, DEFAULT_MAILBOX, |cx| begin(parts, script, cx))
}

/// The world of a seed, after the script.
fn begin<Msg: Clone + fmt::Debug + 'static, L: Default + 'static>(
    parts: &Rc<Parts<Msg, L>>,
    script: &Script,
    cx: &mut Cx<'_, World<Msg, L>>,
) -> World<Msg, L> {
    // A script is one path of one topology.
    let mut fixed = Rng::new(1);
    let draws = if script.plays.is_empty() {
        cx.rng()
    } else {
        &mut fixed
    };
    let mut world = World::new(Rc::clone(parts), draws);
    world.start_model();
    if script.plays.is_empty() {
        return world;
    }
    world.beside.search = Some(Taken::default());
    for play in &script.plays {
        play.run(&mut world, cx);
        world.check();
        let taken = world.beside.search.as_ref();
        if let Some(why) = taken.and_then(|taken| taken.refused.as_ref()) {
            panic!("{why}");
        }
    }
    let taken = world.beside.search.take().unwrap_or_default();
    assert!(
        taken.states == script.states,
        "the run does not take the states of the trace: does the walk set a smaller mailbox?"
    );
    world
}

/// The steps of the code that follow a trace of a model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Script {
    plays: Vec<Play>,
    /// The states of the model that they lead to, the initial one left out.
    states: Vec<State>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Play {
    /// Deliver the message at this place in the mailbox, and keep it in
    /// flight: a model may use a message again.
    Deliver(usize),
    /// Make a move, with a generator of its own.
    Move(&'static str, u64),
    /// Crash a node, and keep this many of its unsynced batches.
    Crash(NodeId, usize),
    Restart(NodeId),
}

impl Play {
    fn run<Msg: Clone + fmt::Debug + 'static, L: Default + 'static>(
        &self,
        world: &mut World<Msg, L>,
        cx: &mut Cx<'_, World<Msg, L>>,
    ) {
        // No crash by chance in a script.
        let chance = std::mem::replace(&mut cx.core.crash_inside, false);
        match self {
            Self::Deliver(index) => {
                let envelope: Option<Envelope<Msg>> =
                    cx.core.mailbox.messages().get(*index).cloned();
                if let Some(envelope) = envelope {
                    cx.core.note(Entry::Deliver(envelope.clone()));
                    world.deliver(envelope, cx);
                }
            }
            Self::Move(name, seed) => {
                cx.core.note(Entry::Act(Move(name)));
                let draws = std::mem::replace(&mut cx.core.rng, Rng::new(*seed));
                world.make_move(name, cx);
                cx.core.rng = draws;
            }
            Self::Crash(id, keep) => {
                cx.crashed(id);
                world.crash_keeping(*id, *keep, cx);
            }
            Self::Restart(id) => {
                cx.core.note(Entry::Restart(*id));
                world.restart(id, cx);
            }
        }
        cx.core.crash_inside = chance;
    }
}

/// How many steps that the model does not see may stand between two states.
const HIDDEN: usize = 3;
/// How many draws to try for each move.
const DRAWS: u64 = 64;
/// How many steps of the code to try for one trace.
const TRIES: usize = 20_000;

/// Find the steps of the code that bring the model through `states`.
fn search<Msg: Clone + fmt::Debug + 'static, L: Default + 'static>(
    parts: &Rc<Parts<Msg, L>>,
    states: &[State],
) -> Result<Script, String> {
    let Some((model, _)) = &parts.model else {
        panic!("a trace is a trace of a model: call System::model");
    };
    let mut first = bare(parts, &[]);
    first.with(|world, _| world.start_model());
    let start = model.borrow().state();
    let Some(given) = states.first() else {
        return Err("the trace has no state".into());
    };
    if *given != start {
        return Err(format!(
            "the trace starts in another state than the model of the system: {}",
            difference(given, &start)
        ));
    }
    // A state that comes twice is no step.
    let mut distinct: Vec<&State> = states.iter().collect();
    distinct.dedup();
    let mut search = Search {
        parts,
        model,
        states: distinct,
        hidden: 0,
        furthest: 0,
        tries: TRIES,
        moves: BTreeMap::new(),
        panicked: None,
    };
    // Most traces need few hidden steps, and each more costs ten times more.
    for hidden in 0..=HIDDEN {
        search.hidden = hidden;
        if let Some(plays) = search.from(0, &[]) {
            let states = search.states[1..].iter().copied().cloned();
            return Ok(Script {
                plays,
                states: states.collect(),
            });
        }
    }
    let at = search.furthest;
    let looked = if search.tries == 0 {
        format!("in {TRIES} tries")
    } else {
        format!("with {HIDDEN} steps that the model does not see")
    };
    let panicked = search.panicked.map_or_else(String::new, |why| {
        format!("; a step that was tried panicked: {why}")
    });
    Err(format!(
        "no step of the code brings the model to state {} of the trace, {looked}: {}{panicked}",
        at + 1,
        difference(search.states[at + 1], search.states[at])
    ))
}

/// A search with a way back: the code may make a choice early that the model
/// sees late, such as the value that a client asks for.
struct Search<'a, Msg: Clone + fmt::Debug + 'static, L: Default + 'static> {
    parts: &'a Rc<Parts<Msg, L>>,
    model: &'a SharedModel,
    states: Vec<&'a State>,
    /// How many hidden steps may stand between two states now.
    hidden: usize,
    /// The last state that some steps reached.
    furthest: usize,
    tries: usize,
    /// The moves to try from each state.
    moves: BTreeMap<usize, Vec<Play>>,
    /// The last panic of a role. The step may be no step of the trace.
    panicked: Option<String>,
}

impl<Msg: Clone + fmt::Debug + 'static, L: Default + 'static> Search<'_, Msg, L> {
    /// The steps of the whole trace, when `script` brings the model to the
    /// state `at`.
    ///
    /// A hidden step waits until a state needs it: only the shortest paths to
    /// the next state are tried. So a step that must come early and that the
    /// model does not see can be missed.
    fn from(&mut self, at: usize, script: &[Play]) -> Option<Vec<Play>> {
        self.furthest = self.furthest.max(at);
        if at + 1 == self.states.len() {
            return Some(script.to_vec());
        }
        let mut seen = BTreeSet::new();
        let mut queue = VecDeque::from([script.to_vec()]);
        let mut longest = script.len() + self.hidden;
        let moves = self.moves(at, script);
        // The last step of a counterexample breaks an invariant. So a step
        // that a judge refuses counts, after the ones that no judge refuses.
        let mut refused = Vec::new();
        while let Some(before) = queue.pop_front() {
            if before.len() > longest {
                break;
            }
            let steps = options(self.parts, &before, script.len());
            for next in steps.into_iter().chain(moves.iter().cloned()) {
                self.tries = self.tries.checked_sub(1)?;
                let mut path = before.clone();
                path.push(next);
                let Some((taken, effect)) = self.take(at, &path) else {
                    continue;
                };
                if !seen.insert(effect) {
                    continue;
                }
                let count = taken.states.len();
                let ahead = &self.states[at + 1..];
                if count == 0 {
                    if taken.refused.is_none() && path.len() <= longest {
                        queue.push_back(path);
                    }
                } else if count <= ahead.len()
                    && taken.states.iter().eq(ahead[..count].iter().copied())
                {
                    if taken.refused.is_some() {
                        refused.push((path, count));
                        continue;
                    }
                    longest = before.len();
                    let rest = self.from(at + count, &path);
                    if rest.is_some() || self.tries == 0 {
                        return rest;
                    }
                }
            }
        }
        refused
            .into_iter()
            .find_map(|(path, count)| self.from(at + count, &path))
    }

    /// The moves with the draws that differ. Many draws do the same, so the
    /// first visit of the state `at` tries them all, and keeps these.
    fn moves(&mut self, at: usize, script: &[Play]) -> Vec<Play> {
        if let Some(moves) = self.moves.get(&at) {
            return moves.clone();
        }
        let mut seen = BTreeSet::new();
        let mut moves = draws(self.parts);
        moves.retain(|play| {
            let path: Vec<Play> = script.iter().chain([play]).cloned().collect();
            let taken = self.take(at, &path);
            taken.is_some_and(|(_, effect)| seen.insert(effect))
        });
        self.moves.insert(at, moves.clone());
        moves
    }

    /// Take the last step of `path` with the model in the state `at`: what the
    /// model did, and the log. `None` when a role panicked.
    fn take(&mut self, at: usize, path: &[Play]) -> Option<(Taken, String)> {
        let (last, before) = path.split_last().expect("a path has a step");
        let mut run = bare(self.parts, before);
        let restored = self.model.borrow_mut().restore(self.states[at]);
        restored.unwrap_or_else(|why| panic!("{why}"));
        run.model.beside.model = Some(Rc::clone(self.model));
        run.model.beside.search = Some(Taken::default());
        let step = catch_unwind(AssertUnwindSafe(|| {
            run.with(|world, cx| last.run(world, cx));
        }));
        if let Err(payload) = step {
            self.panicked = Some(panic_message(payload.as_ref()));
            return None;
        }
        let taken = run.model.beside.search.take().unwrap_or_default();
        let effect = format!("{:?} {:?}", taken.refused, run.log());
        Some((taken, effect))
    }
}

/// The run after `script`, with no model beside it.
fn bare<Msg: Clone + fmt::Debug + 'static, L: Default + 'static>(
    parts: &Rc<Parts<Msg, L>>,
    script: &[Play],
) -> Harness<World<Msg, L>> {
    let mut run = Harness::build(1, DEFAULT_MAILBOX, |_| {
        World::new(Rc::clone(parts), &mut Rng::new(1))
    });
    // A judge that refuses one of these steps speaks in the last run.
    run.model.beside.search = Some(Taken::default());
    for play in script {
        run.with(|world, cx| play.run(world, cx));
    }
    run
}

/// Each delivery, crash and restart that can follow `script`. The steps from
/// `hidden` on are the ones that the model did not see.
fn options<Msg: Clone + fmt::Debug + 'static, L: Default + 'static>(
    parts: &Rc<Parts<Msg, L>>,
    script: &[Play],
    hidden: usize,
) -> Vec<Play> {
    let run = bare(parts, script);
    let mut seen = BTreeSet::new();
    // Deliveries that the model does not see are tried in one order only.
    let after = script[hidden..].iter().rev().find_map(|play| match play {
        Play::Deliver(index) => Some(*index),
        _ => None,
    });
    let mut options: Vec<Play> = (0..run.mailbox().len())
        .filter(|index| after.is_none_or(|last| *index > last))
        .filter(|index| seen.insert(format!("{:?}", run.mailbox().messages()[*index])))
        .map(Play::Deliver)
        .collect();
    for id in run.model().nodes() {
        if parts.immortal.contains(&id) {
            continue;
        }
        if run.model().is_up(&id) {
            let unsynced = run.model().unsynced(id);
            options.extend((0..=unsynced).map(|keep| Play::Crash(id, keep)));
        } else {
            options.push(Play::Restart(id));
        }
    }
    options
}

/// The moves of the chaos phase, each with many draws.
fn draws<Msg: Clone + fmt::Debug + 'static, L: Default + 'static>(
    parts: &Rc<Parts<Msg, L>>,
) -> Vec<Play> {
    let moves = parts.moves.iter();
    moves
        .filter(|made| made.weight.0[Phase::Chaos as usize] > 0)
        .flat_map(|made| (0..DRAWS).map(|draw| Play::Move(made.name.0, draw)))
        .collect()
}

/// The variables where `wanted` and `have` differ.
fn difference(wanted: &State, have: &State) -> String {
    let names: BTreeSet<&String> = wanted.keys().chain(have.keys()).collect();
    let show = |state: &State, name: &String| {
        state
            .get(name)
            .map_or_else(|| "nothing".to_owned(), ToString::to_string)
    };
    names
        .into_iter()
        .filter(|name| wanted.get(*name) != have.get(*name))
        .map(|name| {
            format!(
                "{name} is {} in the trace, and {} before the step",
                show(wanted, name),
                show(have, name)
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

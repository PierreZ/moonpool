//! One run of a [`System`](crate::System): its nodes, their disks, and the
//! crash points.

use std::any::{Any, TypeId};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::{Future, ready};
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use moonpool_assertions::AssertKind;
use moonpool_machine::{
    Done, Driver, Follow, Host, Label, Modeled, Networked, NodeId, State, Stopped, WriteOf,
};

use crate::disk::SimDisk;
use crate::system::Parts;
use crate::{Cx, Model, Phase, Rng};

/// One chance in this many that a node crashes at a [`CrashPoint`] of a batch.
const CRASH_ODDS: u64 = 64;

/// A message in flight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope<Msg> {
    /// The receiver.
    pub to: NodeId,
    /// The message.
    pub message: Msg,
}

/// Where a crash hits a node inside a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashPoint {
    /// Before the writes reach the disk: the step never happened.
    BeforePersist,
    /// After the writes are durable, and before a message leaves.
    BeforeSend,
}

/// A fact of a run, in its log beside the messages, crashes and moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Happened {
    /// The model took this action for a node.
    Step(NodeId, Label),
    /// A node crashed inside a step.
    CrashedAt(NodeId, CrashPoint),
    /// A crash lost this many batches of writes that no fsync covered.
    LostBatches(NodeId, usize),
    /// A move gave a node this input, as its `Debug` text.
    Input(NodeId, String),
}

/// The name of a move of a system.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Move(pub(crate) &'static str);

impl Move {
    /// The move that [`System::on`](crate::System::on) added with this name,
    /// for [`Harness::act`](crate::Harness::act).
    #[must_use]
    pub const fn named(name: &'static str) -> Self {
        Self(name)
    }
}

impl fmt::Debug for Move {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

pub(crate) type SharedModel = Rc<RefCell<dyn Follow>>;
type Observer<M, L> = Box<dyn Fn(&mut L, NodeId, &Done<'_, M>)>;

/// What a step did to the model, for the search of a trace.
#[derive(Debug, Default)]
pub(crate) struct Taken {
    /// Each new state of the model, in order. One step of the code may be
    /// several of the model.
    pub(crate) states: Vec<State>,
    /// What the model or an oracle refused.
    pub(crate) refused: Option<String>,
}

/// What stands beside the nodes and looks at each step.
pub(crate) struct Beside<L> {
    pub(crate) model: Option<SharedModel>,
    /// Set while a search looks for the steps of a trace. Elsewhere a refusal
    /// is a panic: the walk catches it.
    pub(crate) search: Option<Taken>,
    ledger: L,
    observers: Rc<Vec<(TypeId, Box<dyn Any>)>>,
}

impl<L> Beside<L> {
    /// The model takes `labels` for `node`.
    fn follow(&mut self, node: NodeId, labels: Vec<Label>, happened: &mut Vec<Happened>) {
        for label in labels {
            if let Some(model) = &self.model {
                let mut model = model.borrow_mut();
                let before = self.search.as_ref().map(|_| model.state());
                let followed = model.follow(&label);
                if let Some(taken) = &mut self.search {
                    // A step that breaks an invariant has a new state too.
                    let after = model.state();
                    if before.as_ref() != Some(&after) {
                        taken.states.push(after);
                    }
                }
                drop(model);
                self.judge(followed.map_err(|why| format!("node {node}: {why}")));
            }
            happened.push(Happened::Step(node, label));
        }
    }

    /// The state that `role` shows is the state of the model.
    fn compare<M: Modeled>(&mut self, node: NodeId, role: &M) {
        if let Some(model) = &self.model {
            let compared = model.borrow_mut().compare(&role.view());
            self.judge(compared.map_err(|why| format!("node {node}: {why}")));
        }
    }

    fn judge(&mut self, verdict: Result<(), String>) {
        let Err(why) = verdict else {
            return;
        };
        match &mut self.search {
            Some(taken) => {
                taken.refused.get_or_insert(why);
            }
            None => panic!("{why}"),
        }
    }
}

pub(crate) fn observer<M, L>(see: impl Fn(&mut L, NodeId, &Done<'_, M>) + 'static) -> Box<dyn Any>
where
    M: Modeled + 'static,
    L: 'static,
{
    let see: Observer<M, L> = Box::new(see);
    Box::new(see)
}

/// What a node reaches while it takes a step.
struct Around<'a, Msg, L> {
    id: NodeId,
    beside: &'a mut Beside<L>,
    /// Where the walk may crash the node by chance, and its generator.
    chance: Option<&'a mut Rng>,
    /// A crash that a script asked for.
    armed: Option<CrashPoint>,
    out: Vec<Envelope<Msg>>,
    happened: Vec<Happened>,
}

/// A node of any role.
trait AnyNode<Msg, L> {
    fn is_up(&self) -> bool;
    /// Take the step of `message`. `Err` is a crash inside the step.
    fn deliver(&mut self, message: Msg, around: &mut Around<'_, Msg, L>) -> Result<(), CrashPoint>;
    fn unsynced(&self) -> usize;
    fn crash(&mut self, keep: usize, around: &mut Around<'_, Msg, L>);
    fn boot(&mut self, around: &mut Around<'_, Msg, L>);
    fn compare(&self, id: NodeId, beside: &mut Beside<L>);
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

struct Node<M: Networked> {
    config: M::Config,
    disk: SimDisk<M::Disk>,
    driver: Option<Driver<M>>,
}

/// The host of a node in a walk: the same loop as in production, over a disk
/// that is a value, with a crash in each of its two gaps.
struct SimHost<'n, 'a, M: Modeled + Networked, L> {
    disk: &'n mut SimDisk<M::Disk>,
    input: Option<M::Input>,
    around: &'n mut Around<'a, M::Message, L>,
}

impl<M: Modeled + Networked, L> SimHost<'_, '_, M, L> {
    fn strike(&mut self, point: CrashPoint) -> Result<(), CrashPoint> {
        let chance = self.around.chance.as_mut();
        let hit = chance.is_some_and(|rng| rng.chance(1, CRASH_ODDS));
        if hit || self.around.armed == Some(point) {
            return Err(point);
        }
        Ok(())
    }
}

impl<M, L> Host<M> for SimHost<'_, '_, M, L>
where
    M: Modeled + Networked + 'static,
    WriteOf<M>: Clone,
    L: 'static,
{
    type Error = CrashPoint;

    fn persist(&mut self, writes: &[WriteOf<M>]) -> impl Future<Output = Result<(), CrashPoint>> {
        let struck = self.strike(CrashPoint::BeforePersist);
        if struck.is_ok() {
            self.disk.persist(writes);
        }
        ready(struck)
    }

    fn done(&mut self, role: &M, done: &Done<'_, M>) {
        let done = Done {
            // Only the first batch of a step has the input as its cause.
            input: self.input.as_ref(),
            ..*done
        };
        let around = &mut *self.around;
        let observers = Rc::clone(&around.beside.observers);
        for (role, see) in observers.iter() {
            if *role == TypeId::of::<M>()
                && let Some(see) = see.downcast_ref::<Observer<M, L>>()
            {
                see(&mut around.beside.ledger, around.id, &done);
            }
        }
        let labels = role.labels(&done);
        around
            .beside
            .follow(around.id, labels, &mut around.happened);
        around.beside.compare(around.id, role);
        self.input = None;
    }

    fn send(&mut self, outputs: Vec<M::Output>) -> Result<(), CrashPoint> {
        self.strike(CrashPoint::BeforeSend)?;
        let sent = outputs.into_iter().flat_map(M::send);
        self.around
            .out
            .extend(sent.map(|(to, message)| Envelope { to, message }));
        Ok(())
    }
}

/// The value of a future that never waits. The disk of a walk answers at once.
fn now<T>(future: impl Future<Output = T>) -> T {
    let mut cx = Context::from_waker(Waker::noop());
    match pin!(future).poll(&mut cx) {
        Poll::Ready(value) => value,
        Poll::Pending => unreachable!("the disk of a walk answers at once"),
    }
}

impl<M> Node<M>
where
    M: Modeled + Networked<Input: Clone> + 'static,
    WriteOf<M>: Clone,
{
    fn input<L: 'static>(
        &mut self,
        input: M::Input,
        around: &mut Around<'_, M::Message, L>,
    ) -> Result<(), CrashPoint> {
        let Some(driver) = &mut self.driver else {
            return Ok(());
        };
        let mut host = SimHost::<M, L> {
            disk: &mut self.disk,
            input: Some(input.clone()),
            around,
        };
        match now(driver.step(input, &mut host)) {
            Ok(()) => Ok(()),
            Err(Stopped::Host(point)) => Err(point),
            Err(Stopped::Before) => unreachable!("a node that crashed has no driver"),
        }
    }
}

impl<M, L> AnyNode<M::Message, L> for Node<M>
where
    M: Modeled + Networked<Input: Clone> + 'static,
    WriteOf<M>: Clone,
    L: 'static,
{
    fn is_up(&self) -> bool {
        self.driver.is_some()
    }

    fn deliver(
        &mut self,
        message: M::Message,
        around: &mut Around<'_, M::Message, L>,
    ) -> Result<(), CrashPoint> {
        match M::receive(message) {
            Some(input) => self.input(input, around),
            None => Ok(()),
        }
    }

    fn unsynced(&self) -> usize {
        self.disk.unsynced()
    }

    fn crash(&mut self, keep: usize, around: &mut Around<'_, M::Message, L>) {
        self.driver = None;
        let lost = self.disk.crash(keep);
        if lost > 0 {
            around.happened.push(Happened::LostBatches(around.id, lost));
        }
        let labels = M::crash(&self.config, &self.disk.state());
        around
            .beside
            .follow(around.id, labels, &mut around.happened);
    }

    fn boot(&mut self, around: &mut Around<'_, M::Message, L>) {
        let driver = Driver::<M>::boot(&self.config, &self.disk.state());
        if let Some(role) = driver.role() {
            around.beside.compare(around.id, role);
        }
        self.driver = Some(driver);
    }

    fn compare(&self, id: NodeId, beside: &mut Beside<L>) {
        if let Some(role) = self.driver.as_ref().and_then(Driver::role) {
            beside.compare(id, role);
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

type Boxed<Msg, L> = Box<dyn AnyNode<Msg, L>>;

/// One run of a [`System`](crate::System).
///
/// An oracle reads it: [`role`](Self::role) and [`disk`](Self::disk) of a
/// node, and the [`ledger`](Self::ledger) of the run. The walk drives it as a
/// [`Model`].
pub struct World<Msg: Clone + fmt::Debug + 'static, L: Default + 'static = ()> {
    parts: Rc<Parts<Msg, L>>,
    nodes: BTreeMap<NodeId, Boxed<Msg, L>>,
    pub(crate) beside: Beside<L>,
    /// The definitions of the model that this run made true.
    reached: BTreeSet<&'static str>,
    armed: Option<(NodeId, CrashPoint)>,
    /// The state of the model at the end of the run.
    ended: Option<State>,
}

impl<Msg: Clone + fmt::Debug + 'static, L: Default + 'static> World<Msg, L> {
    pub(crate) fn new(parts: Rc<Parts<Msg, L>>, rng: &mut Rng) -> Self {
        let mut world = Self {
            nodes: BTreeMap::new(),
            beside: Beside {
                model: None,
                search: None,
                ledger: L::default(),
                observers: Rc::clone(&parts.observers),
            },
            reached: BTreeSet::new(),
            armed: None,
            ended: None,
            parts,
        };
        for topology in &Rc::clone(&world.parts).topology {
            topology(rng, &mut world);
        }
        world
    }

    /// Give the run its model, in the state of its start.
    pub(crate) fn start_model(&mut self) {
        let Some((model, start)) = &self.parts.model else {
            return;
        };
        let label = start(self);
        let started = model.borrow_mut().start(&label);
        started.unwrap_or_else(|why| panic!("the model does not start: {why}"));
        self.beside.model = Some(Rc::clone(model));
    }

    pub(crate) fn add<M>(&mut self, id: NodeId, config: M::Config, disk: M::Disk)
    where
        M: Modeled + Networked<Message = Msg, Input: Clone> + 'static,
        WriteOf<M>: Clone,
    {
        let node = Node::<M> {
            driver: Some(Driver::boot(&config, &disk)),
            disk: SimDisk::new(disk),
            config,
        };
        let before = self.nodes.insert(id, Box::new(node));
        assert!(before.is_none(), "two nodes have the name {id}");
    }

    /// The ledger of the run: what the observers wrote.
    #[must_use]
    pub fn ledger(&self) -> &L {
        &self.beside.ledger
    }

    /// The state of the model now, or at the end of a run that ended. `None`
    /// when no model stands beside the system.
    #[must_use]
    pub fn model_state(&self) -> Option<State> {
        let model = self.beside.model.as_ref();
        let now = model.map(|model| model.borrow().state());
        now.or_else(|| self.ended.clone())
    }

    /// The names of the nodes with the role `M`, in order.
    #[must_use]
    pub fn ids<M: Modeled + Networked<Message = Msg> + 'static>(&self) -> Vec<NodeId> {
        self.nodes
            .iter()
            .filter(|(_, node)| node.as_any().is::<Node<M>>())
            .map(|(id, _)| *id)
            .collect()
    }

    /// The role of the node `id`, or `None` when it is down or has another
    /// role.
    #[must_use]
    pub fn role<M: Modeled + Networked<Message = Msg> + 'static>(&self, id: NodeId) -> Option<&M> {
        self.node::<M>(id)?.driver.as_ref()?.role()
    }

    /// The disk of the node `id`, up or down, or `None` when it has another
    /// role.
    #[must_use]
    pub fn disk<M: Modeled + Networked<Message = Msg> + 'static>(
        &self,
        id: NodeId,
    ) -> Option<&SimDisk<M::Disk>> {
        Some(&self.node::<M>(id)?.disk)
    }

    fn node<M: Modeled + Networked<Message = Msg> + 'static>(
        &self,
        id: NodeId,
    ) -> Option<&Node<M>> {
        self.nodes.get(&id)?.as_any().downcast_ref()
    }

    /// Give the node `id` an input that is no message: for a script. A move
    /// uses [`Stage::input`].
    ///
    /// # Panics
    ///
    /// When `id` has another role.
    pub fn input<M>(&mut self, id: NodeId, input: M::Input, cx: &mut Cx<'_, Self>)
    where
        M: Modeled + Networked<Message = Msg, Input: Clone + fmt::Debug> + 'static,
        WriteOf<M>: Clone,
    {
        cx.record(Happened::Input(id, format!("{input:?}")));
        self.with_node(id, cx, |node, around| {
            let node = node.as_any_mut().downcast_mut::<Node<M>>();
            node.unwrap_or_else(|| panic!("the node {id} has another role"))
                .input(input, around)
        });
    }

    /// Crash the node `id` at `point` of its next step: for a script.
    pub fn crash_at(&mut self, id: NodeId, point: CrashPoint) {
        self.armed = Some((id, point));
    }

    /// Let `act` use the node `id`, then send what it sent and end its crash.
    fn with_node(
        &mut self,
        id: NodeId,
        cx: &mut Cx<'_, Self>,
        act: impl FnOnce(&mut Boxed<Msg, L>, &mut Around<'_, Msg, L>) -> Result<(), CrashPoint>,
    ) {
        let down = self.nodes.values().filter(|node| !node.is_up()).count();
        let core = &mut *cx.core;
        let chance = core.crash_inside
            && !self.parts.immortal.contains(&id)
            && core.phase == Phase::Chaos
            && core.max_down.is_none_or(|max| down < max);
        let Some(node) = self.nodes.get_mut(&id) else {
            panic!("the system has no node {id}");
        };
        let armed = self.armed.filter(|(node, _)| *node == id);
        let mut around = Around {
            id,
            beside: &mut self.beside,
            chance: chance.then_some(&mut core.rng),
            armed: armed.map(|(_, point)| point),
            out: Vec::new(),
            happened: Vec::new(),
        };
        let was_up = node.is_up();
        let outcome = act(node, &mut around);
        let Around { out, happened, .. } = around;
        if was_up && armed.is_some() {
            self.armed = None;
        }
        for fact in happened {
            cx.record(fact);
        }
        for envelope in out {
            cx.send(envelope);
        }
        if let Err(point) = outcome {
            cx.record(Happened::CrashedAt(id, point));
            cx.crashed(&id);
            self.crash_node(id, cx);
        }
    }

    /// Drop the role of `id`, and half of the time some of the batches that
    /// no fsync covers.
    fn crash_node(&mut self, id: NodeId, cx: &mut Cx<'_, Self>) {
        let unsynced = self.nodes.get(&id).map_or(0, |node| node.unsynced());
        let keep = if unsynced > 0 && cx.rng().chance(1, 2) {
            cx.rng().index(unsynced).unwrap_or(0)
        } else {
            unsynced
        };
        self.crash_keeping(id, keep, cx);
    }

    /// Crash the node `id` now, when it is up. The first `keep` of its batches
    /// of writes that no fsync covers reach the disk, and the others are lost.
    /// For a script: a walk draws `keep`.
    ///
    /// # Panics
    ///
    /// When the system has no node `id`.
    pub fn crash_losing(&mut self, id: NodeId, keep: usize, cx: &mut Cx<'_, Self>) {
        assert!(self.nodes.contains_key(&id), "the system has no node {id}");
        if self.is_up(&id) {
            cx.crashed(&id);
            self.crash_keeping(id, keep, cx);
        }
    }

    pub(crate) fn crash_keeping(&mut self, id: NodeId, keep: usize, cx: &mut Cx<'_, Self>) {
        self.with_node(id, cx, |node, around| {
            node.crash(keep, around);
            Ok(())
        });
    }

    pub(crate) fn unsynced(&self, id: NodeId) -> usize {
        self.nodes.get(&id).map_or(0, |node| node.unsynced())
    }

    pub(crate) fn make_move(&mut self, name: &str, cx: &mut Cx<'_, Self>) {
        let parts = Rc::clone(&self.parts);
        let made = parts.moves.iter().find(|made| made.name.0 == name);
        let made = made.unwrap_or_else(|| panic!("the system has no move {name:?}"));
        (made.act)(&mut Stage { world: self, cx });
    }
}

impl<Msg: Clone + fmt::Debug + 'static, L: Default + 'static> Model for World<Msg, L> {
    type Msg = Envelope<Msg>;
    type Node = NodeId;
    type Action = Move;
    type Event = Happened;

    /// Not used: a [`System`](crate::System) builds its worlds.
    fn new(_cx: &mut Cx<'_, Self>) -> Self {
        panic!("a World comes from a System: call System::walk or System::harness");
    }

    fn act(&mut self, action: Move, cx: &mut Cx<'_, Self>) {
        self.make_move(action.0, cx);
    }

    fn deliver(&mut self, message: Envelope<Msg>, cx: &mut Cx<'_, Self>) {
        let Envelope { to, message } = message;
        self.with_node(to, cx, |node, around| node.deliver(message, around));
    }

    fn nodes(&self) -> Vec<NodeId> {
        self.nodes.keys().copied().collect()
    }

    fn is_up(&self, id: &NodeId) -> bool {
        self.nodes.get(id).is_some_and(|node| node.is_up())
    }

    fn node_weight(&self, id: &NodeId) -> u32 {
        u32::from(!self.parts.immortal.contains(id))
    }

    fn crash(&mut self, id: &NodeId, cx: &mut Cx<'_, Self>) {
        if self.is_up(id) {
            self.crash_node(*id, cx);
        }
    }

    fn restart(&mut self, id: &NodeId, cx: &mut Cx<'_, Self>) {
        if !self.is_up(id) {
            self.with_node(*id, cx, |node, around| {
                node.boot(around);
                Ok(())
            });
        }
    }

    fn check(&mut self) {
        for (id, node) in &self.nodes {
            node.compare(*id, &mut self.beside);
        }
        if let Some(model) = &self.beside.model {
            for name in &self.parts.must_reach {
                if self.reached.contains(name) {
                    continue;
                }
                let holds = model.borrow_mut().holds(name);
                if holds.unwrap_or_else(|why| panic!("{why}")) {
                    self.reached.insert(name);
                    let site = reached_site(name);
                    moonpool_assertions::assertion_bool(AssertKind::Sometimes, true, true, &site);
                }
            }
        }
        for (name, holds) in &Rc::clone(&self.parts).always {
            let verdict = holds(self).map_err(|why| format!("{name}: {why}"));
            self.beside.judge(verdict);
        }
    }

    fn converged(&self) -> Result<(), String> {
        self.parts
            .eventually
            .iter()
            .try_for_each(|(name, holds)| holds(self).map_err(|why| format!("{name}: {why}")))
    }

    fn finish(&mut self) {
        // The next run of the walk starts the same model again.
        self.ended = self.model_state();
        self.beside.model = None;
    }

    fn describe(&self) -> String {
        use fmt::Write as _;
        let mut out = String::new();
        for (id, node) in &self.nodes {
            let up = if node.is_up() { "up" } else { "down" };
            // Writing to a string cannot fail.
            let _ = writeln!(out, "node {id}: {up}");
        }
        for (name, value) in self.model_state().unwrap_or_default() {
            let _ = writeln!(out, "model {name} = {value}");
        }
        out
    }
}

/// The coverage site of a definition of the model.
pub(crate) fn reached_site(name: &str) -> String {
    format!("the model reached {name}")
}

/// What a move of a system may do.
pub struct Stage<'a, 'c, Msg: Clone + fmt::Debug + 'static, L: Default + 'static> {
    world: &'a mut World<Msg, L>,
    cx: &'a mut Cx<'c, World<Msg, L>>,
}

impl<Msg: Clone + fmt::Debug + 'static, L: Default + 'static> Stage<'_, '_, Msg, L> {
    /// The nodes, their disks and the ledger.
    #[must_use]
    pub fn world(&self) -> &World<Msg, L> {
        self.world
    }

    /// The generator of the run. Every choice comes from it.
    pub fn rng(&mut self) -> &mut Rng {
        self.cx.rng()
    }

    /// Whether the faults are on.
    #[must_use]
    pub fn phase(&self) -> Phase {
        self.cx.phase()
    }

    /// One node with the role `M`, up or down, drawn at random.
    pub fn any<M: Modeled + Networked<Message = Msg> + 'static>(&mut self) -> Option<NodeId> {
        let ids = self.world.ids::<M>();
        self.cx.rng().pick(&ids).copied()
    }

    /// Give the node `id` an input that is no message: a request of a client,
    /// a tick. A node that is down loses it.
    ///
    /// # Panics
    ///
    /// When `id` has another role.
    pub fn input<M>(&mut self, id: NodeId, input: M::Input)
    where
        M: Modeled + Networked<Message = Msg, Input: Clone + fmt::Debug> + 'static,
        WriteOf<M>: Clone,
    {
        self.world.input::<M>(id, input, self.cx);
    }

    /// Put a message in flight, as a party outside of the system.
    pub fn send(&mut self, to: NodeId, message: Msg) {
        self.cx.send(Envelope { to, message });
    }

    /// Lose every message in flight that `lost` admits: a partition.
    pub fn drop_where(&mut self, lost: impl FnMut(&Envelope<Msg>) -> bool) -> usize {
        self.cx.drop_where(lost)
    }

    /// Crash the node `id` now, when it is up.
    pub fn crash(&mut self, id: NodeId) {
        if self.world.is_up(&id) {
            self.cx.crashed(&id);
            self.world.crash_node(id, self.cx);
        }
    }

    /// Restart the node `id`, when it is down.
    pub fn restart(&mut self, id: NodeId) {
        self.world.restart(&id, self.cx);
    }
}

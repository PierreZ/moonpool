//! Planted bugs. Each one wraps the correct role and changes one thing, so
//! the role itself stays clean.

use std::marker::PhantomData;

use moonpool_machine::{
    Done, Durable, Label, Machine, Modeled, Networked, NodeId, Step, View, WriteOf,
};

use crate::Msg;
use crate::acceptor::{Acceptor, AcceptorDisk, AcceptorWrite};

/// What a bug changes in the acceptor.
pub trait Bug: 'static {
    /// Whether the write reaches the disk.
    fn writes(write: &AcceptorWrite) -> bool {
        let _ = write;
        true
    }

    /// The message that leaves in place of `message`.
    fn sends(message: Msg) -> Msg {
        message
    }
}

/// The acceptor never writes its promise.
pub struct ForgetPromise;

impl Bug for ForgetPromise {
    fn writes(write: &AcceptorWrite) -> bool {
        !matches!(write, AcceptorWrite::Promised(_))
    }
}

/// A promise does not report the vote.
pub struct HideVote;

impl Bug for HideVote {
    fn sends(message: Msg) -> Msg {
        match message {
            Msg::Promise { from, ballot, .. } => Msg::Promise {
                from,
                ballot,
                vote: None,
            },
            other => other,
        }
    }
}

/// An acceptor with the bug `B`.
pub struct Broken<B>(Acceptor, PhantomData<B>);

impl<B: Bug> Machine for Broken<B> {
    type Config = NodeId;
    type Input = Msg;
    type Output = (NodeId, Msg);
    type Disk = AcceptorDisk;

    fn boot(me: &NodeId, disk: &AcceptorDisk) -> Self {
        Self(Acceptor::boot(me, disk), PhantomData)
    }

    fn step(&mut self, input: Msg) -> Step<Self> {
        let step = self.0.step(input);
        let writes: Vec<_> = step
            .writes()
            .iter()
            .filter(|write| B::writes(write))
            .cloned()
            .collect();
        let sent = step
            .persisted()
            .into_iter()
            .map(|(to, message)| (to, B::sends(message)));
        Step::new().persist_all(writes).send_all(sent)
    }
}

impl<B: Bug> Modeled for Broken<B> {
    fn labels(&self, done: &Done<'_, Self>) -> Vec<Label> {
        let Done {
            input,
            writes,
            outputs,
        } = *done;
        self.0.labels(&Done {
            input,
            writes,
            outputs,
        })
    }

    fn view(&self) -> View {
        self.0.view()
    }
}

impl<B: Bug> Networked for Broken<B> {
    type Message = Msg;

    fn receive(message: Msg) -> Option<Msg> {
        Acceptor::receive(message)
    }

    fn send(output: (NodeId, Msg)) -> Vec<(NodeId, Msg)> {
        Acceptor::send(output)
    }
}

/// The correct acceptor on a store that says "durable" and loses each vote.
pub struct OnBadStore(Acceptor);

#[derive(Clone, Debug, Default)]
pub struct BadStore(AcceptorDisk);

impl Durable for BadStore {
    type Write = AcceptorWrite;

    fn apply(&mut self, write: &AcceptorWrite) {
        if matches!(write, AcceptorWrite::Promised(_)) {
            self.0.apply(write);
        }
    }
}

impl Machine for OnBadStore {
    type Config = NodeId;
    type Input = Msg;
    type Output = (NodeId, Msg);
    type Disk = BadStore;

    fn boot(me: &NodeId, disk: &BadStore) -> Self {
        Self(Acceptor::boot(me, &disk.0))
    }

    fn step(&mut self, input: Msg) -> Step<Self> {
        let step = self.0.step(input);
        let writes: Vec<WriteOf<Self>> = step.writes().to_vec();
        Step::new().persist_all(writes).send_all(step.persisted())
    }
}

impl Modeled for OnBadStore {
    fn labels(&self, done: &Done<'_, Self>) -> Vec<Label> {
        let Done {
            input,
            writes,
            outputs,
        } = *done;
        self.0.labels(&Done {
            input,
            writes,
            outputs,
        })
    }

    fn view(&self) -> View {
        self.0.view()
    }
}

impl Networked for OnBadStore {
    type Message = Msg;

    fn receive(message: Msg) -> Option<Msg> {
        Acceptor::receive(message)
    }

    fn send(output: (NodeId, Msg)) -> Vec<(NodeId, Msg)> {
        Acceptor::send(output)
    }
}

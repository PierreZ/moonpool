//! The proposer of Paxos.

use std::collections::{BTreeMap, BTreeSet};

use moonpool_machine::{Done, Durable, Label, Machine, Modeled, Networked, NodeId, Step, label};

use crate::{Msg, Vote};

/// Opens ballots and proposes. Only its round is on its disk, so that it never
/// uses a ballot again. A crash loses the open ballot, and that is safe.
pub struct Proposer {
    config: ProposerConfig,
    round: u64,
    open: Option<Open>,
}

#[derive(Clone, Debug)]
pub struct ProposerConfig {
    pub me: NodeId,
    /// The place of this proposer among the ones that share the ballots.
    pub index: u64,
    pub proposers: u64,
    pub acceptors: BTreeSet<NodeId>,
}

/// A ballot of this proposer.
struct Open {
    ballot: u64,
    /// The value of the client, for a ballot that no vote binds.
    asked: u64,
    promises: BTreeMap<NodeId, Option<Vote>>,
    proposed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ProposerDisk {
    round: u64,
}

#[derive(Clone, Debug)]
pub struct SetRound(u64);

impl Durable for ProposerDisk {
    type Write = SetRound;

    fn apply(&mut self, SetRound(round): &SetRound) {
        self.round = *round;
    }
}

#[derive(Clone, Debug)]
pub enum Input {
    /// A client asks for a value.
    Ask(u64),
    Message(Msg),
}

impl Proposer {
    fn ask(&mut self, value: u64) -> Step<Self> {
        self.round += 1;
        // Two proposers never share a ballot.
        let ballot = (self.round - 1) * self.config.proposers + self.config.index + 1;
        self.open = Some(Open {
            ballot,
            asked: value,
            promises: BTreeMap::new(),
            proposed: false,
        });
        let prepare = Msg::Prepare {
            from: self.config.me,
            ballot,
        };
        Step::new()
            .persist(SetRound(self.round))
            .send_all(self.to_acceptors(&prepare))
    }

    fn promised(&mut self, from: NodeId, ballot: u64, vote: Option<Vote>) -> Step<Self> {
        let Some(open) = self
            .open
            .as_mut()
            .filter(|open| open.ballot == ballot && !open.proposed)
        else {
            return Step::new();
        };
        open.promises.insert(from, vote);
        if 2 * open.promises.len() <= self.config.acceptors.len() {
            return Step::new();
        }
        open.proposed = true;
        // The highest vote binds the value.
        let bound = open.promises.values().flatten().max();
        let value = bound.map_or(open.asked, |vote| vote.value);
        Step::new().send_all(self.to_acceptors(&Msg::Accept { ballot, value }))
    }

    fn to_acceptors(&self, message: &Msg) -> Vec<(NodeId, Msg)> {
        let acceptors = self.config.acceptors.iter();
        acceptors.map(|id| (*id, message.clone())).collect()
    }
}

impl Machine for Proposer {
    type Config = ProposerConfig;
    type Input = Input;
    type Output = (NodeId, Msg);
    type Disk = ProposerDisk;

    fn boot(config: &ProposerConfig, disk: &ProposerDisk) -> Self {
        Self {
            config: config.clone(),
            round: disk.round,
            open: None,
        }
    }

    fn step(&mut self, input: Input) -> Step<Self> {
        match input {
            Input::Ask(value) => self.ask(value),
            Input::Message(Msg::Promise { from, ballot, vote }) => {
                self.promised(from, ballot, vote)
            }
            Input::Message(_) => Step::new(),
        }
    }
}

impl Modeled for Proposer {
    /// One label for each broadcast, from the first message of it.
    fn labels(&self, done: &Done<'_, Self>) -> Vec<Label> {
        let label = match (done.outputs.first(), &self.open) {
            (Some((_, Msg::Prepare { ballot, .. })), _) => label!("Open", b = *ballot),
            (Some((_, Msg::Accept { ballot, value })), Some(open)) => {
                let from: BTreeSet<NodeId> = open.promises.keys().copied().collect();
                label!("Propose", b = *ballot, from = from, v = *value)
            }
            _ => return Vec::new(),
        };
        vec![label]
    }
}

impl Networked for Proposer {
    type Message = Msg;

    fn receive(message: Msg) -> Option<Input> {
        Some(Input::Message(message))
    }

    fn send(output: (NodeId, Msg)) -> Vec<(NodeId, Msg)> {
        vec![output]
    }
}

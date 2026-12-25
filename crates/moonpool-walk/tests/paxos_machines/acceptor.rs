//! The acceptor of Paxos.

use moonpool_machine::{
    Done, Durable, Label, Machine, Modeled, Networked, NodeId, Step, View, label, view,
};

use crate::{Msg, Vote};

/// Promises ballots and votes for values. All of its state is on its disk.
pub struct Acceptor {
    me: NodeId,
    disk: AcceptorDisk,
}

#[derive(Clone, Debug, Default)]
pub struct AcceptorDisk {
    promised: u64,
    vote: Option<Vote>,
}

#[derive(Clone, Debug)]
pub enum AcceptorWrite {
    Promised(u64),
    Voted(Vote),
}

impl Durable for AcceptorDisk {
    type Write = AcceptorWrite;

    fn apply(&mut self, write: &AcceptorWrite) {
        match write {
            AcceptorWrite::Promised(ballot) => self.promised = *ballot,
            AcceptorWrite::Voted(vote) => {
                self.promised = vote.ballot;
                self.vote = Some(*vote);
            }
        }
    }
}

impl Acceptor {
    /// Change the disk and the memory together.
    fn save(&mut self, write: AcceptorWrite) -> Step<Self> {
        self.disk.apply(&write);
        Step::new().persist(write)
    }
}

impl Machine for Acceptor {
    type Config = NodeId;
    type Input = Msg;
    type Output = (NodeId, Msg);
    type Disk = AcceptorDisk;

    fn boot(me: &NodeId, disk: &AcceptorDisk) -> Self {
        Self {
            me: *me,
            disk: disk.clone(),
        }
    }

    fn step(&mut self, input: Msg) -> Step<Self> {
        match input {
            Msg::Prepare { from, ballot } if ballot > self.disk.promised => {
                let promise = Msg::Promise {
                    from: self.me,
                    ballot,
                    vote: self.disk.vote,
                };
                self.save(AcceptorWrite::Promised(ballot))
                    .send((from, promise))
            }
            Msg::Accept { ballot, value } if ballot >= self.disk.promised => {
                self.save(AcceptorWrite::Voted(Vote { ballot, value }))
            }
            // Too old, or not for an acceptor.
            _ => Step::new(),
        }
    }
}

impl Modeled for Acceptor {
    /// The labels come from what the acceptor wrote and sent.
    fn labels(&self, done: &Done<'_, Self>) -> Vec<Label> {
        let promises = done
            .outputs
            .iter()
            .filter_map(|(_, message)| match message {
                Msg::Promise { ballot, vote, .. } => {
                    let (vb, vv) = vote.map_or((0, 0), |vote| (vote.ballot, vote.value));
                    Some(label!(
                        "Promise",
                        a = self.me,
                        b = *ballot,
                        vb = vb,
                        vv = vv
                    ))
                }
                _ => None,
            });
        let votes = done.writes.iter().filter_map(|write| match write {
            AcceptorWrite::Voted(Vote { ballot, value }) => {
                Some(label!("Vote", a = self.me, b = *ballot, v = *value))
            }
            AcceptorWrite::Promised(_) => None,
        });
        promises.chain(votes).collect()
    }

    fn view(&self) -> View {
        let (ballot, value) = self
            .disk
            .vote
            .map_or((0, 0), |vote| (vote.ballot, vote.value));
        view! {
            prom[self.me] = self.disk.promised,
            vbal[self.me] = ballot,
            vval[self.me] = value,
        }
    }
}

impl Networked for Acceptor {
    type Message = Msg;

    fn receive(message: Msg) -> Option<Msg> {
        Some(message)
    }

    fn send(output: (NodeId, Msg)) -> Vec<(NodeId, Msg)> {
        vec![output]
    }
}

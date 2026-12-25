//! Single-decree Paxos, written as two roles in the shape of
//! `moonpool-machine`: the worked example of the chapter "Write a Role as a
//! State Machine".
//!
//! `acceptor.rs` and `proposer.rs` are the roles. They know nothing of a walk
//! or of a model checker. The Quint model in `tests/paxos_quint` stands beside
//! them. This file puts them in a system and judges it, and `bugs.rs` shows
//! that the judges can turn red.

mod acceptor;
mod bugs;
mod proposer;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use moonpool_machine::{Machine, Modeled, Networked, NodeId, Value, WriteOf, label};
use moonpool_quint::{Follower, ItfTrace};
use moonpool_walk::{CrashPoint, Happened, Phase, System, Walk, WalkError, Weight, World};

use acceptor::{Acceptor, AcceptorWrite};
use bugs::{Broken, ForgetPromise, HideVote, OnBadStore};
use proposer::{Input, Proposer, ProposerConfig};

/// What the roles send to each other.
#[derive(Clone, Debug, PartialEq)]
pub enum Msg {
    Prepare {
        from: NodeId,
        ballot: u64,
    },
    Promise {
        from: NodeId,
        ballot: u64,
        vote: Option<Vote>,
    },
    Accept {
        ballot: u64,
        value: u64,
    },
}

/// The last vote of an acceptor. The order is the order of the ballots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Vote {
    pub ballot: u64,
    pub value: u64,
}

const ACCEPTORS: [NodeId; 3] = [0, 1, 2];
const PROPOSERS: [NodeId; 2] = [10, 11];

/// The memory of the run: every vote that was ever durable.
#[derive(Default)]
struct Votes(BTreeMap<Vote, BTreeSet<NodeId>>);

impl Votes {
    fn chosen(&self) -> BTreeSet<u64> {
        let quorums = self
            .0
            .iter()
            .filter(|(_, voters)| 2 * voters.len() > ACCEPTORS.len());
        quorums.map(|(vote, _)| vote.value).collect()
    }
}

/// Paxos with the acceptor `A`: the nodes, the clients and the oracles.
fn paxos<A>() -> System<Msg, Votes>
where
    A: Modeled
        + Networked<Message = Msg, Config = NodeId, Input = Msg, Disk: Default>
        + Machine
        + 'static,
    A::Disk: moonpool_machine::Durable<Write = AcceptorWrite>,
    WriteOf<A>: Clone,
{
    System::<Msg, Votes>::new()
        .machines::<A>(ACCEPTORS, |me| me)
        .machines::<Proposer>(PROPOSERS, |me| ProposerConfig {
            me,
            index: me - PROPOSERS[0],
            proposers: 2,
            acceptors: BTreeSet::from(ACCEPTORS),
        })
        .on("ask", Weight::always(8), |stage| {
            // After the faults one proposer leads, so that a ballot can end.
            let lead = stage.phase() != Phase::Chaos;
            if lead && !stage.world().ledger().chosen().is_empty() {
                return;
            }
            let proposer = if lead {
                Some(PROPOSERS[0])
            } else {
                stage.any::<Proposer>()
            };
            let value = 1 + stage.rng().below(4);
            if let Some(proposer) = proposer {
                stage.input::<Proposer>(proposer, Input::Ask(value));
            }
        })
        .observe::<A>(|votes: &mut Votes, me, done| {
            for write in done.writes {
                if let AcceptorWrite::Voted(vote) = *write {
                    votes.0.entry(vote).or_default().insert(me);
                }
            }
        })
        .always("at most one value is chosen", |world| {
            let chosen = world.ledger().chosen();
            if chosen.len() > 1 {
                Err(format!("{chosen:?}"))
            } else {
                Ok(())
            }
        })
        .eventually("a value is chosen", |world: &World<Msg, Votes>| {
            if world.ledger().chosen().is_empty() {
                Err("no value".into())
            } else {
                Ok(())
            }
        })
}

fn quint(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/paxos_quint")
        .join(name)
}

/// The Quint model of Paxos, to stand beside a system.
fn model() -> Follower {
    Follower::load(quint("Paxos.qnt"))
        .and_then(|model| model.invariant("safe"))
        .unwrap_or_else(|error| panic!("{error}"))
}

/// The system with its model beside it.
fn followed(system: System<Msg, Votes>) -> System<Msg, Votes> {
    system.model(model(), |_| label!("start", names = Value::set(ACCEPTORS)))
}

/// Many crashes and short runs.
fn short(walk: Walk<World<Msg, Votes>>) -> Walk<World<Msg, Votes>> {
    walk.chaos_steps(150)
        .quiet_steps(50)
        .crash_weights(20, 20)
        .deliver_weights(20, 45)
        .env_prefix(None)
}

#[test]
fn quint_follows_paxos_and_the_campaign_reaches_the_hard_states() {
    let system = followed(paxos::<Acceptor>()).must_reach(["adopted", "split"]);
    let report = short(system.walk())
        .env_prefix(Some("PAXOS_MACHINES"))
        .seeds(200)
        .run_each(|run| {
            let at = |point| {
                run.events()
                    .any(|fact| matches!(fact, Happened::CrashedAt(_, p) if *p == point))
            };
            moonpool_walk::sometimes!(at(CrashPoint::BeforePersist), "a crash before the writes");
            moonpool_walk::sometimes!(at(CrashPoint::BeforeSend), "a crash before the messages");
        })
        .unwrap_or_else(|error| panic!("{error}"));
    eprintln!("{report}");
    assert_eq!(report.seeds, 200);
}

/// A definition that no seed makes true fails the campaign.
#[test]
fn a_state_that_no_seed_reaches_is_red() {
    // `neverSplit` negated twice would hold: this one is false in each state.
    let system = followed(paxos::<Acceptor>()).must_reach(["disagreement"]);
    let error = short(system.walk())
        .seeds(20)
        .try_run()
        .expect_err("never true");
    let WalkError::Coverage(_) = &error else {
        panic!("the coverage fails, not a seed: {error}");
    };
    assert!(
        error.to_string().contains("the model reached disagreement"),
        "{error}"
    );
}

fn red(system: System<Msg, Votes>) -> String {
    let error = short(system.walk())
        .seeds(500)
        .try_run()
        .expect_err("a seed is red");
    let WalkError::Seed(failure) = error else {
        panic!("a seed fails, not the coverage: {error}");
    };
    eprintln!(
        "seed {}, step {}: {}",
        failure.seed, failure.step, failure.message
    );
    failure
        .message
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// The model names the bug at the step that makes it.
#[test]
fn the_model_refuses_each_planted_bug() {
    let forget = red(followed(paxos::<Broken<ForgetPromise>>()));
    assert!(forget.contains("prom["), "{forget}");
    let hide = red(followed(paxos::<Broken<HideVote>>()));
    assert!(hide.contains("no step Promise("), "{hide}");
}

/// The oracle alone finds the same bug, later: two values are chosen.
#[test]
fn the_oracle_finds_a_forgotten_promise_without_a_model() {
    let forget = red(paxos::<Broken<ForgetPromise>>());
    assert!(forget.contains("at most one value is chosen"), "{forget}");
}

/// The store lost a synced write. The view after the restart shows it.
#[test]
fn a_store_that_loses_a_synced_write_is_red_at_the_restart() {
    let lost = red(followed(paxos::<OnBadStore>()));
    assert!(lost.contains("prom[") || lost.contains("vbal["), "{lost}");
}

#[test]
fn two_runs_of_one_seed_give_the_same_log() {
    let walk = short(followed(paxos::<Acceptor>()).walk());
    for seed in 1..=20 {
        walk.check_determinism(seed)
            .unwrap_or_else(|why| panic!("{why}"));
    }
}

/// A trace that `quint run` found in the model.
fn trace(name: &str) -> Vec<moonpool_machine::State> {
    let trace = ItfTrace::load(quint(name));
    trace.unwrap_or_else(|error| panic!("{error}")).variables()
}

/// Two acceptors hold votes for two values, and none is chosen.
fn split() -> Vec<moonpool_machine::State> {
    trace("split.itf.json")
}

#[test]
fn a_trace_of_the_model_runs_on_the_code() {
    let states = split();
    let run = followed(paxos::<Acceptor>())
        .replay(&states)
        .unwrap_or_else(|why| panic!("{why}"));
    let steps = run
        .events()
        .filter(|fact| matches!(fact, Happened::Step(..)))
        .count();
    assert_eq!(
        steps,
        states.len() - 1,
        "each state is one step of the code"
    );
}

/// The model lets the ballots 2 and 4 run at the same time. In the code they
/// belong to one proposer, that drops 2 when it opens 4.
#[test]
fn a_trace_that_the_code_cannot_run_is_refused() {
    let system = followed(paxos::<Acceptor>());
    let error = system.replay(&trace("jump.itf.json")).err();
    let error = error.expect("the code has no such run");
    assert!(
        error.contains("no step of the code brings the model to state 6"),
        "{error}"
    );
    assert!(error.contains("proposals is Set("), "{error}");
}

/// Each seed starts in the rare state, and goes on with faults.
#[test]
fn a_walk_starts_from_a_trace_of_the_model() {
    let steered = followed(paxos::<Acceptor>())
        .must_reach(["split"])
        .steer(&split());
    let walk = short(steered.unwrap_or_else(|why| panic!("{why}")));
    // One seed is enough to reach the state.
    let report = walk
        .seeds(20)
        .run_each(|_| {})
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(report.seeds, 20);
}

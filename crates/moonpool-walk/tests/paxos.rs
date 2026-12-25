//! Single-decree Paxos under the walk: the proof that the crate carries a
//! real protocol, and that it bites.
//!
//! Three acceptors with a disk, two proposers. The correct protocol passes
//! every seed. A mutant whose acceptors keep their promise in memory only
//! (lost by a crash) chooses two values, and the walk finds the seed: about
//! one seed in a hundred, under a schedule with many crashes.
//!
//! The Quint model in `tests/paxos_quint` follows each step of the walk. It
//! is red at the first wrong step, so it catches that mutant and twelve others
//! within a few seeds. A script shows that each guard of the model refuses alone.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::rc::Rc;

use moonpool_quint::{Follower, Label, Refusal, Value as Shown, View, label, record, view};
use moonpool_tla::{Trace, TraceCheck, Value, Verdict};
use moonpool_walk::{Cx, DEFAULT_MAILBOX, Harness, Model, Phase, Walk, WalkError, sometimes};

const ACCEPTORS: usize = 3;
const PROPOSERS: usize = 2;
const MAJORITY: usize = ACCEPTORS / 2 + 1;

#[derive(Clone, Debug)]
enum Msg {
    Prepare {
        to: usize,
        from: usize,
        ballot: u64,
    },
    Promise {
        to: usize,
        from: usize,
        ballot: u64,
        accepted: Option<(u64, u64)>,
    },
    Accept {
        to: usize,
        ballot: u64,
        value: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    Propose,
}

/// What an acceptor's disk holds, and whether the acceptor is up.
#[derive(Default)]
struct Acceptor {
    promised: u64,
    accepted: Option<(u64, u64)>,
    down: bool,
}

/// One step of the protocol, as the TLA+ spec in `tests/paxos_tla` and the
/// Quint model in `tests/paxos_quint` name it. A run's events are the trace
/// that TLC checks.
#[derive(Clone, Debug, PartialEq)]
enum Step {
    /// A proposer opened a ballot (`Phase1a`).
    Prepare { ballot: u64 },
    /// An acceptor promised a ballot and reported its accept (`Phase1b`).
    Promise {
        acceptor: usize,
        ballot: u64,
        accepted: Option<(u64, u64)>,
    },
    /// A proposer counted a quorum of promises and asked to accept a value
    /// (`Phase2a`).
    Propose {
        ballot: u64,
        from: BTreeSet<usize>,
        value: u64,
    },
    /// An acceptor accepted a value (`Phase2b`).
    Accept {
        acceptor: usize,
        ballot: u64,
        value: u64,
    },
    /// A majority accepted the value.
    Chosen { value: u64 },
}

/// A proposer's open round.
#[derive(Default)]
struct Proposer {
    round: u64,
    ballot: u64,
    promises: BTreeMap<usize, Option<(u64, u64)>>,
    sent_accept: bool,
}

/// A planted bug: each one breaks one rule of the protocol.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Bug {
    /// An acceptor does not write its promise to disk.
    ForgetPromise,
    /// An acceptor promises a ballot below its promise.
    PromiseBelow,
    /// An acceptor promises another ballot than the one it was asked for.
    PromiseOther,
    /// An acceptor votes below its promise.
    VoteBelow,
    /// An acceptor votes for another value than the proposed one.
    VoteOther,
    /// A promise does not report the vote of the acceptor.
    HideVote,
    /// A proposer opens a ballot that it opened before.
    ReuseBallot,
    /// A proposer proposes with one promise less than a majority.
    SmallQuorum,
    /// A proposer counts a promise for another ballot than its own.
    CountStale,
    /// A proposer proposes its own value over the votes that it was told.
    IgnoreVotes,
    /// A proposer takes the value of the lowest vote, not of the highest.
    LowestVote,
    /// A proposer proposes again at each late promise.
    ProposeTwice,
    /// A value counts as chosen with one vote less than a majority.
    ChosenEarly,
}

/// The Quint model of a campaign: each run starts it again.
type Beside = Rc<RefCell<Follower>>;

struct Paxos {
    bug: Option<Bug>,
    follower: Option<Beside>,
    acceptors: Vec<Acceptor>,
    proposers: Vec<Proposer>,
    /// Every accept a disk ever held: `(ballot, value) -> acceptors`.
    votes: BTreeMap<(u64, u64), BTreeSet<usize>>,
    chosen: BTreeSet<u64>,
}

impl Paxos {
    fn build(bug: Option<Bug>, follower: Option<Beside>) -> Self {
        if let Some(follower) = &follower {
            let acceptors = Shown::set(0..ACCEPTORS);
            let started = follower
                .borrow_mut()
                .start(&label!("start", names = acceptors));
            started.unwrap_or_else(|refusal| panic!("{refusal}"));
        }
        Self {
            bug,
            follower,
            acceptors: (0..ACCEPTORS).map(|_| Acceptor::default()).collect(),
            proposers: (0..PROPOSERS).map(|_| Proposer::default()).collect(),
            votes: BTreeMap::new(),
            chosen: BTreeSet::new(),
        }
    }

    fn has(&self, bug: Bug) -> bool {
        self.bug == Some(bug)
    }

    fn on_promise(
        &mut self,
        to: usize,
        from: usize,
        ballot: u64,
        accepted: Option<(u64, u64)>,
        cx: &mut Cx<'_, Self>,
    ) {
        let bug = self.bug;
        let proposer = &mut self.proposers[to];
        if ballot != proposer.ballot && bug != Some(Bug::CountStale) {
            return;
        }
        let ballot = proposer.ballot;
        if proposer.sent_accept && bug != Some(Bug::ProposeTwice) {
            return;
        }
        proposer.promises.insert(from, accepted);
        let quorum = MAJORITY - usize::from(bug == Some(Bug::SmallQuorum));
        if proposer.promises.len() < quorum {
            return;
        }
        proposer.sent_accept = true;
        let mut votes: Vec<(u64, u64)> = proposer.promises.values().flatten().copied().collect();
        votes.sort_unstable();
        let inherited = match bug {
            Some(Bug::IgnoreVotes) => None,
            Some(Bug::LowestVote) => votes.first(),
            _ => votes.last(),
        };
        let inherited = inherited.map(|(_, value)| *value);
        let from: BTreeSet<usize> = proposer.promises.keys().copied().collect();
        sometimes!(
            inherited.is_some(),
            "a proposer adopted a value accepted at a lower ballot"
        );
        // A proposer's own value is its ballot: unique.
        let value = inherited.unwrap_or(ballot);
        let step = Step::Propose {
            ballot,
            from,
            value,
        };
        self.took(step, cx);
        for to in 0..ACCEPTORS {
            cx.send(Msg::Accept { to, ballot, value });
        }
    }

    fn on_accept(&mut self, to: usize, ballot: u64, value: u64, cx: &mut Cx<'_, Self>) {
        let below = self.has(Bug::VoteBelow);
        let value = value + u64::from(self.has(Bug::VoteOther));
        let quorum = MAJORITY - usize::from(self.has(Bug::ChosenEarly));
        let acceptor = &mut self.acceptors[to];
        if acceptor.down {
            return;
        }
        sometimes!(
            ballot < acceptor.promised,
            "an acceptor refused an accept below its promise"
        );
        if ballot < acceptor.promised && !below {
            return;
        }
        acceptor.promised = ballot;
        acceptor.accepted = Some((ballot, value));
        let voters = self.votes.entry((ballot, value)).or_default();
        voters.insert(to);
        let chosen = voters.len() == quorum && self.chosen.insert(value);
        let step = Step::Accept {
            acceptor: to,
            ballot,
            value,
        };
        self.took(step, cx);
        if chosen {
            self.took(Step::Chosen { value }, cx);
            sometimes!(
                cx.phase() == Phase::Chaos,
                "a value was chosen while faults were on"
            );
        }
    }

    /// The code took `step`: keep it for TLC, and let the model take it.
    fn took(&self, step: Step, cx: &mut Cx<'_, Self>) {
        if let (Some(follower), Some(label)) = (&self.follower, step.label()) {
            let followed = follower.borrow_mut().follow(&label);
            followed.unwrap_or_else(|refusal| panic!("{refusal}"));
        }
        cx.record(step);
    }

    /// The part of the state that the model has too.
    fn view(&self) -> View {
        let shown = view! {
            chosen = self.chosen.clone(),
            votes = Shown::set(self.votes.iter().flat_map(|((bal, value), voters)| {
                voters.iter().map(move |acc| record! { acc: *acc, bal: *bal, value: *value })
            })),
        };
        (0..ACCEPTORS)
            .map(|id| {
                let acceptor = &self.acceptors[id];
                let (ballot, value) = acceptor.accepted.unwrap_or((0, 0));
                view! { prom[id] = acceptor.promised, vbal[id] = ballot, vval[id] = value }
            })
            .fold(shown, View::and)
    }

    fn propose(&mut self, proposer: usize, cx: &mut Cx<'_, Self>) {
        let reuse = self.has(Bug::ReuseBallot);
        let state = &mut self.proposers[proposer];
        if !reuse || state.round == 0 {
            state.round += 1;
        }
        // Ballots of two proposers never collide.
        state.ballot = state.round * PROPOSERS as u64 + proposer as u64;
        state.promises.clear();
        state.sent_accept = false;
        let ballot = state.ballot;
        self.took(Step::Prepare { ballot }, cx);
        for to in 0..ACCEPTORS {
            cx.send(Msg::Prepare {
                to,
                from: proposer,
                ballot,
            });
        }
    }
}

impl Step {
    /// The action of the Quint model. The last step has none: the model
    /// computes the chosen values, and the view compares them.
    fn label(&self) -> Option<Label> {
        Some(match self {
            Self::Prepare { ballot } => label!("Open", b = *ballot),
            Self::Promise {
                acceptor,
                ballot,
                accepted,
            } => {
                let (vb, vv) = accepted.unwrap_or((0, 0));
                label!("Promise", a = *acceptor, b = *ballot, vb = vb, vv = vv)
            }
            Self::Propose {
                ballot,
                from,
                value,
            } => label!("Propose", b = *ballot, from = from.clone(), v = *value),
            Self::Accept {
                acceptor,
                ballot,
                value,
            } => label!("Vote", a = *acceptor, b = *ballot, v = *value),
            Self::Chosen { .. } => return None,
        })
    }
}

impl Model for Paxos {
    type Msg = Msg;
    type Node = usize;
    type Action = Action;
    type Event = Step;

    fn new(_cx: &mut Cx<'_, Self>) -> Self {
        Self::build(None, None)
    }

    fn actions() -> &'static [Action] {
        &[Action::Propose]
    }

    fn weight(_action: Action, _phase: Phase) -> u32 {
        8
    }

    fn act(&mut self, Action::Propose: Action, cx: &mut Cx<'_, Self>) {
        // In the quiet tail one proposer leads, so that a round can finish.
        let proposer = if cx.phase() == Phase::Chaos {
            cx.rng().index(PROPOSERS).unwrap_or(0)
        } else if self.chosen.is_empty() {
            0
        } else {
            return;
        };
        self.propose(proposer, cx);
    }

    fn deliver(&mut self, message: Msg, cx: &mut Cx<'_, Self>) {
        match message {
            Msg::Prepare { to, from, ballot } => {
                let below = self.has(Bug::PromiseBelow);
                let hide = self.has(Bug::HideVote);
                let ballot = ballot + 10 * u64::from(self.has(Bug::PromiseOther));
                let acceptor = &mut self.acceptors[to];
                if acceptor.down || (ballot <= acceptor.promised && !below) {
                    return;
                }
                acceptor.promised = ballot;
                let accepted = acceptor.accepted.filter(|_| !hide);
                let step = Step::Promise {
                    acceptor: to,
                    ballot,
                    accepted,
                };
                self.took(step, cx);
                cx.send(Msg::Promise {
                    to: from,
                    from: to,
                    ballot,
                    accepted,
                });
            }
            Msg::Promise {
                to,
                from,
                ballot,
                accepted,
            } => self.on_promise(to, from, ballot, accepted, cx),
            Msg::Accept { to, ballot, value } => self.on_accept(to, ballot, value, cx),
        }
    }

    fn nodes(&self) -> Vec<usize> {
        (0..ACCEPTORS).collect()
    }

    fn is_up(&self, node: &usize) -> bool {
        !self.acceptors[*node].down
    }

    fn crash(&mut self, node: &usize, _cx: &mut Cx<'_, Self>) {
        let forget = self.has(Bug::ForgetPromise);
        let acceptor = &mut self.acceptors[*node];
        acceptor.down = true;
        if forget {
            // The promise was in memory only: the disk knows the accept.
            acceptor.promised = acceptor.accepted.map_or(0, |(ballot, _)| ballot);
        }
    }

    fn restart(&mut self, node: &usize, _cx: &mut Cx<'_, Self>) {
        self.acceptors[*node].down = false;
    }

    fn check(&mut self) {
        if let Some(follower) = &self.follower {
            let compared = follower.borrow_mut().compare(&self.view());
            compared.unwrap_or_else(|refusal| panic!("{refusal}"));
        }
        assert!(
            self.chosen.len() <= 1,
            "at most one value is chosen: {:?}",
            self.chosen
        );
    }

    fn converged(&self) -> Result<(), String> {
        if self.chosen.is_empty() {
            Err("no value is chosen".into())
        } else {
            Ok(())
        }
    }

    fn describe(&self) -> String {
        let mut out = String::new();
        for (id, acceptor) in self.acceptors.iter().enumerate() {
            let _ = writeln!(
                out,
                "acceptor {id}: promised {} accepted {:?} down {}",
                acceptor.promised, acceptor.accepted, acceptor.down
            );
        }
        out
    }
}

#[test]
fn paxos_is_safe_under_chaos_and_live_after_it() {
    let mut chosen = 0;
    let report = Walk::<Paxos>::new()
        .seeds(300)
        .chaos_steps(300)
        .env_prefix(Some("PAXOS_WALK"))
        .run_each(|run| {
            let values = run
                .events()
                .filter(|step| matches!(step, Step::Chosen { .. }));
            assert_eq!(values.count(), 1, "seed {}: one value", run.seed);
            chosen += 1;
        })
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(chosen, report.seeds);
    assert!(report.stats.crashes > 0 && report.stats.duplicated > 0);
    assert_eq!(report.sites.len(), 3, "{report}");
    assert!(report.sites.iter().all(|site| site.hits > 0), "{report}");
}

/// The schedule that hunts the mutant: the bug needs a crash between a
/// promise and an older accept, so crashes are frequent and runs are short.
/// About one seed in a hundred catches it, so 2,000 seeds cannot miss.
fn hunt() -> Walk<Paxos> {
    Walk::new()
        .model(|_| Paxos::build(Some(Bug::ForgetPromise), None))
        .seeds(2_000)
        .chaos_steps(150)
        .crash_weights(20, 20)
        .deliver_weights(20, 45)
        .env_prefix(None)
}

#[test]
fn a_promise_kept_in_memory_only_is_caught() {
    let error = hunt()
        .try_run()
        .expect_err("the mutant chooses two values on some seed");
    let WalkError::Seed(failure) = error else {
        panic!("a seed fails, not the coverage: {error}");
    };
    assert!(
        failure.message.contains("at most one value is chosen"),
        "{failure}"
    );
    assert!(failure.seed < 500, "one seed in a hundred: {failure}");
    assert!(
        !failure.tail.is_empty(),
        "the failure keeps the steps that led to it"
    );
    assert!(failure.state.contains("acceptor 0"), "{failure}");

    // The seed fails again alone, at the same step: it is a regression test.
    let again = hunt()
        .replay(failure.seed)
        .err()
        .expect("the same seed fails again");
    assert_eq!(again.step, failure.step);
    assert_eq!(again.tail, failure.tail);

    // The same schedule finds nothing in the correct protocol.
    Walk::<Paxos>::new()
        .seeds(300)
        .chaos_steps(150)
        .crash_weights(20, 20)
        .deliver_weights(20, 45)
        .env_prefix(None)
        .run_each(|_| {})
        .map(|_| ())
        .or_else(|error| match error {
            // Short runs with many crashes may miss a `sometimes!` site.
            WalkError::Coverage(_) => Ok(()),
            other => Err(other),
        })
        .unwrap_or_else(|error| panic!("{error}"));
}

/// The schedule the walk found for the mutant, written by hand: acceptor 1
/// promises ballot 3, crashes, and then accepts the older ballot 2.
#[test]
fn the_lost_promise_schedule_by_hand() {
    fn accepts_the_old_ballot(bug: Option<Bug>) -> bool {
        let mut harness = Harness::build(1, DEFAULT_MAILBOX, |_| Paxos::build(bug, None));
        harness.act(Action::Propose); // may be proposer 0 or 1: only the ballot matters
        let first = harness
            .model()
            .proposers
            .iter()
            .map(|p| p.ballot)
            .max()
            .unwrap_or(0);
        // Acceptor 1 promises a newer ballot, then crashes and restarts.
        harness.deliver(Msg::Prepare {
            to: 1,
            from: 0,
            ballot: first + 10,
        });
        harness.crash(&1);
        harness.restart(&1);
        harness.deliver(Msg::Accept {
            to: 1,
            ballot: first,
            value: 7,
        });
        harness.model().acceptors[1].accepted == Some((first, 7))
    }
    assert!(!accepts_the_old_ballot(None), "the promise is durable");
    assert!(
        accepts_the_old_ballot(Some(Bug::ForgetPromise)),
        "the mutant forgot it"
    );
}

/// The check of a walk against the TLA+ spec of Paxos in `tests/paxos_tla`.
fn spec() -> TraceCheck {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/paxos_tla");
    TraceCheck::new(dir, "PaxosTrace")
}

/// Fail the test when TLC (`tlc`, in the nix dev shell) cannot run here:
/// a missing checker is a failure, never a skip.
fn require_tlc() {
    assert!(
        spec().tlc_available(),
        "TLC (`tlc`) is missing: run the tests in the nix dev shell"
    );
}

/// A ballot, a value or an acceptor as a TLA+ integer.
fn int(number: impl TryInto<i64>) -> Value {
    Value::Int(number.try_into().unwrap_or(i64::MAX))
}

/// The whole bridge between the two crates: each event a model recorded
/// becomes one event of the trace. Neither crate knows the other.
fn trace<'a>(steps: impl Iterator<Item = &'a Step>) -> Trace {
    let mut trace = Trace::new();
    trace.define(
        "TraceAcceptor",
        Value::Set((0..ACCEPTORS).map(int).collect()),
    );
    for step in steps {
        match *step {
            Step::Prepare { ballot } => trace.event("prepare", [("bal", int(ballot))]),
            Step::Promise {
                acceptor,
                ballot,
                accepted,
            } => {
                let (at, value) = accepted.unwrap_or((0, 0));
                trace.event(
                    "promise",
                    [
                        ("acc", int(acceptor)),
                        ("bal", int(ballot)),
                        ("vbal", int(at)),
                        ("vval", int(value)),
                    ],
                );
            }
            Step::Propose { ballot, value, .. } => {
                trace.event("propose", [("bal", int(ballot)), ("val", int(value))]);
            }
            Step::Accept {
                acceptor,
                ballot,
                value,
            } => trace.event(
                "accept",
                [
                    ("acc", int(acceptor)),
                    ("bal", int(ballot)),
                    ("val", int(value)),
                ],
            ),
            Step::Chosen { value } => trace.event("chosen", [("val", int(value))]),
        }
    }
    trace
}

/// The schedule of the TLC tests: short runs with many crashes, so that a
/// trace is a few dozen events and TLC answers in about a second.
fn short(bug: Option<Bug>) -> Walk<Paxos> {
    Walk::new()
        .model(move |_| Paxos::build(bug, None))
        .chaos_steps(150)
        .crash_weights(20, 20)
        .deliver_weights(20, 45)
        .env_prefix(None)
}

/// The walk checks the oracles of the model; TLC checks that every step of
/// the run is a step of the spec. The correct protocol passes both.
#[test]
fn tlc_accepts_the_walks_of_the_correct_protocol() {
    require_tlc();
    for seed in 1..=3 {
        let run = short(None)
            .replay(seed)
            .unwrap_or_else(|failure| panic!("{failure}"));
        let trace = trace(run.events());
        eprintln!("seed {seed}: {} events", trace.len());
        assert!(trace.len() >= 10, "seed {seed}: {} events", trace.len());
        let verdict = spec().check(&trace).expect("verdict");
        assert_eq!(verdict, Verdict::Accepted, "seed {seed}");
    }
}

/// TLC is a stricter judge than the oracle. The oracle of the model fails a
/// mutant seed only when two values are chosen, about one seed in a
/// hundred. TLC rejects a seed at the first step the spec forbids: the
/// acceptor that forgot its promise accepts, or promises, below it.
#[test]
fn tlc_rejects_a_walk_of_the_mutant_that_the_oracle_passed() {
    require_tlc();
    let mut rejected = None;
    for seed in 1..=10 {
        let Ok(run) = short(Some(Bug::ForgetPromise)).replay(seed) else {
            continue; // the oracle caught this seed itself
        };
        let steps: Vec<Step> = run.events().cloned().collect();
        if let Verdict::Rejected(rejection) = spec().check(&trace(steps.iter())).expect("verdict") {
            rejected = Some((seed, steps[rejection.index].clone(), rejection.state));
            break;
        }
    }
    let (seed, step, state) = rejected.expect("a mutant seed in ten breaks the spec");
    match step {
        Step::Accept {
            acceptor, ballot, ..
        }
        | Step::Promise {
            acceptor, ballot, ..
        } => eprintln!(
            "seed {seed}: acceptor {acceptor} took ballot {ballot} below its promise\n{state}"
        ),
        other => panic!("seed {seed}: the mutant only breaks a promise: {other:?}"),
    }
}

/// The lost promise by hand, under TLC: the spec's acceptor 1 still holds
/// the promise the mutant forgot, so the accept is not a step.
#[test]
fn tlc_names_the_accept_below_a_lost_promise() {
    fn verdict(bug: Option<Bug>) -> (Verdict, Vec<Step>) {
        let mut harness = Harness::build(1, DEFAULT_MAILBOX, |_| Paxos::build(bug, None));
        harness.with(|paxos, cx| paxos.propose(0, cx)); // ballot 2
        harness.with(|paxos, cx| paxos.propose(1, cx)); // ballot 3
        // Acceptors 0 and 2 promise ballot 2; acceptor 1 promises ballot 3,
        // then crashes and restarts.
        for (to, ballot) in [(0, 2), (2, 2), (1, 3)] {
            assert!(harness.deliver_where(
                |m| matches!(m, Msg::Prepare { to: t, ballot: b, .. } if (*t, *b) == (to, ballot))
            ));
        }
        harness.crash(&1);
        harness.restart(&1);
        // Proposer 0 has its majority and asks to accept; acceptor 1 hears it.
        while harness.deliver_where(|m| matches!(m, Msg::Promise { ballot: 2, .. })) {}
        harness.deliver_where(|m| {
            matches!(
                m,
                Msg::Accept {
                    to: 1,
                    ballot: 2,
                    ..
                }
            )
        });
        let run = harness.into_run();
        let steps: Vec<Step> = run.events().cloned().collect();
        (spec().check(&trace(steps.iter())).expect("verdict"), steps)
    }
    require_tlc();
    let (correct, steps) = verdict(None);
    assert_eq!(correct, Verdict::Accepted, "{steps:?}");
    assert!(!steps.iter().any(|s| matches!(s, Step::Accept { .. })));

    let (mutant, steps) = verdict(Some(Bug::ForgetPromise));
    let Verdict::Rejected(rejection) = mutant else {
        panic!("the spec forbids the accept: {mutant:?}");
    };
    assert_eq!(
        steps[rejection.index],
        Step::Accept {
            acceptor: 1,
            ballot: 2,
            value: 2
        }
    );
    assert_eq!(rejection.index, steps.len() - 1);
    assert!(rejection.state.contains("maxBal"), "{}", rejection.state);
}

/// The Quint model of Paxos, compiled once for a campaign.
fn quint() -> Beside {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/paxos_quint/Paxos.qnt");
    let follower = Follower::load(path)
        .and_then(|model| model.invariant("safe"))
        .unwrap_or_else(|error| panic!("{error}"));
    Rc::new(RefCell::new(follower))
}

/// The walk of the correct protocol or of one bug, with the model beside it.
fn followed(bug: Option<Bug>, model: &Beside) -> Walk<Paxos> {
    let model = Rc::clone(model);
    Walk::new()
        .model(move |_| Paxos::build(bug, Some(Rc::clone(&model))))
        .crash_weights(20, 20)
        .deliver_weights(20, 45)
        // A replayed seed is for the correct protocol: each bug has its own.
        .env_prefix(bug.is_none().then_some("PAXOS_QUINT"))
}

/// Every step of every seed is a step of the model, and after it the disks,
/// the votes and the chosen values are the ones of the model.
#[test]
fn quint_follows_every_seed_of_the_correct_protocol() {
    let model = quint();
    let mut adopted = 0;
    followed(None, &model)
        .seeds(200)
        .chaos_steps(150)
        .quiet_steps(50)
        .run_each(|_| {
            let held = model.borrow_mut().holds("adopted");
            adopted += u32::from(held.expect("a `val` of the model"));
        })
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(adopted > 0, "a seed reaches the hard case of the model");
    let model = model.borrow();
    eprintln!("{:?}, {adopted} seeds adopted a value", model.taken());
    // Each other variable is judged by the step that reads it.
    assert_eq!(
        model.never_compared(),
        ["acceptors", "opened", "promises", "proposals"]
    );
}

/// Each planted bug turns the follower red, where the oracles of the walk have
/// not seen it yet.
#[test]
fn quint_refuses_each_planted_bug() {
    let model = quint();
    for (bug, wanted) in [
        (Bug::ForgetPromise, "prom["),
        (Bug::PromiseBelow, "no step Promise("),
        (Bug::PromiseOther, "no step Promise("),
        (Bug::VoteBelow, "no step Vote("),
        (Bug::VoteOther, "no step Vote("),
        (Bug::HideVote, "no step Promise("),
        (Bug::ReuseBallot, "no step Open("),
        (Bug::SmallQuorum, "no step Propose("),
        (Bug::CountStale, "no step Propose("),
        (Bug::IgnoreVotes, "no step Propose("),
        (Bug::LowestVote, "no step Propose("),
        (Bug::ProposeTwice, "no step Propose("),
        (Bug::ChosenEarly, "chosen is Set("),
    ] {
        let walk = followed(Some(bug), &model).seeds(200).chaos_steps(150);
        let error = walk.try_run().expect_err("the model refuses the bug");
        let WalkError::Seed(failure) = error else {
            panic!("{bug:?}: a seed fails, not the coverage: {error}");
        };
        let first = failure.message.lines().next().unwrap_or_default();
        eprintln!(
            "{bug:?}: seed {}, step {}: {first}",
            failure.seed, failure.step
        );
        assert!(first.contains(wanted), "{bug:?}: {failure}");
    }
}

/// Each guard of the model has its control: a step that this guard alone
/// refuses. A bug of the walk cannot show that, because one bug may break two
/// guards.
#[test]
fn each_guard_of_the_quint_model_refuses_alone() {
    let model = quint();
    let mut model = model.borrow_mut();
    model
        .start(&label!("start", names = Shown::set(0..3_usize)))
        .unwrap_or_else(|refusal| panic!("{refusal}"));
    let mut step = |label: Label, guard: Option<&str>| match (model.follow(&label), guard) {
        (Ok(()), None) | (Err(Refusal::NoStep { .. }), Some(_)) => {}
        (Err(refusal), None) => panic!("a step of Paxos: {refusal}"),
        (other, Some(guard)) => panic!("{guard} refuses {label}: {other:?}"),
    };
    let open = |b: u64| label!("Open", b = b);
    let promise =
        |a: usize, b: u64, vb: u64, vv: u64| label!("Promise", a = a, b = b, vb = vb, vv = vv);
    let propose = |b: u64, from: &[usize], v: u64| {
        label!(
            "Propose",
            b = b,
            from = Shown::set(from.iter().copied()),
            v = v
        )
    };
    let vote = |a: usize, b: u64, v: u64| label!("Vote", a = a, b = b, v = v);

    step(open(0), Some("a ballot is positive"));
    step(open(2), None);
    step(open(2), Some("no ballot is opened twice"));
    step(promise(0, 3, 0, 0), Some("the ballot is open"));
    step(promise(0, 2, 0, 0), None);
    step(
        promise(0, 2, 0, 0),
        Some("a promise is higher than the last"),
    );
    step(propose(2, &[0], 2), Some("a quorum promised"));
    step(
        propose(2, &[0, 1], 2),
        Some("each one of the quorum promised"),
    );
    step(promise(1, 2, 0, 0), None);
    step(propose(2, &[0, 1], 0), Some("a value is positive"));
    step(vote(0, 2, 2), Some("the value is proposed"));
    step(propose(2, &[0, 1], 2), None);
    step(propose(2, &[0, 1], 2), Some("one proposal for each ballot"));
    step(vote(0, 2, 2), None);
    step(open(3), None);
    step(
        promise(0, 3, 0, 2),
        Some("the ballot of the vote is reported"),
    );
    step(
        promise(0, 3, 2, 0),
        Some("the value of the vote is reported"),
    );
    step(promise(0, 3, 2, 2), None);
    step(vote(0, 2, 2), Some("no vote below the promise"));
    step(promise(1, 3, 0, 0), None);
    step(promise(2, 3, 0, 0), None);
    step(propose(3, &[0, 1], 3), Some("the value of a vote is kept"));
    step(propose(3, &[1, 2], 3), None);
    step(vote(1, 3, 3), None);
    step(open(4), None);
    step(promise(0, 4, 2, 2), None);
    step(promise(1, 4, 3, 3), None);
    step(
        propose(4, &[0, 1], 2),
        Some("the highest vote gives the value"),
    );
    step(propose(4, &[0, 1], 3), None);
}

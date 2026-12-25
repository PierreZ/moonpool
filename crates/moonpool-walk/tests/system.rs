//! The world of a [`System`]: relaxed writes, the crash points, a role that
//! gives its work in batches, and a script by hand.
//!
//! The role is a log that appends first and syncs later. The bugs show that
//! each rule of the world can turn red.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::Path;
use std::rc::Rc;

use moonpool_machine::{
    Done, Durable, Label, Machine, Modeled, Networked, NodeId, State, Step, Value, View, label,
    view,
};
use moonpool_quint::Follower;
use moonpool_walk::{
    CrashPoint, Entry, Happened, Harness, Move, Run, SimDisk, System, WalkError, Weight, World,
    sometimes,
};

/// The role is correct.
const NONE: u8 = 0;
/// The role does not tell the model that a crash lost entries.
const SILENT_CRASH: u8 = 1;
/// The role says that a sync may wait too.
const LAZY_SYNC: u8 = 2;
/// The role loses a request where a `buggify!` site fires. This is no bug.
const BUGGIFIED: u8 = 3;

struct Log<const BUG: u8> {
    me: NodeId,
    entries: u64,
    /// Entries that a client gave, and that no batch wrote yet.
    queued: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Disk<const BUG: u8> {
    entries: u64,
}

#[derive(Clone, Debug, PartialEq)]
enum Write {
    Append,
    Sync,
}

impl<const BUG: u8> Durable for Disk<BUG> {
    type Write = Write;

    fn apply(&mut self, write: &Write) {
        self.entries += u64::from(*write == Write::Append);
    }

    fn relaxed(write: &Write) -> bool {
        *write == Write::Append || BUG == LAZY_SYNC
    }
}

#[derive(Clone, Debug)]
enum Input {
    Append(u64),
    Sync,
}

/// The entries up to this one are safe: an answer to the client.
#[derive(Clone, Debug, PartialEq)]
struct Synced(u64);

impl<const BUG: u8> Machine for Log<BUG> {
    type Config = NodeId;
    type Input = Input;
    type Output = Synced;
    type Disk = Disk<BUG>;

    fn boot(me: &NodeId, disk: &Disk<BUG>) -> Self {
        Self {
            me: *me,
            entries: disk.entries,
            queued: 0,
        }
    }

    fn step(&mut self, input: Input) -> Step<Self> {
        match input {
            Input::Append(_) if BUG == BUGGIFIED && moonpool_walk::buggify!() => Step::new(),
            Input::Append(count) => {
                self.queued += count;
                Step::new()
            }
            Input::Sync => Step::new().persist(Write::Sync).send(Synced(self.entries)),
        }
    }

    /// One batch for each entry, so that a crash hits between two.
    fn more(&mut self) -> Option<Step<Self>> {
        self.queued = self.queued.checked_sub(1)?;
        self.entries += 1;
        Some(Step::new().persist(Write::Append))
    }
}

impl<const BUG: u8> Modeled for Log<BUG> {
    fn labels(&self, done: &Done<'_, Self>) -> Vec<Label> {
        let label = |write: &Write| match write {
            Write::Append => label!("Append", n = self.me),
            Write::Sync => label!("Sync", n = self.me),
        };
        done.writes.iter().map(label).collect()
    }

    fn view(&self) -> View {
        view! { log[self.me] = self.entries }
    }

    fn crash(me: &NodeId, disk: &Disk<BUG>) -> Vec<Label> {
        if BUG == SILENT_CRASH {
            return Vec::new();
        }
        vec![label!("Crash", n = *me, kept = disk.entries)]
    }
}

impl<const BUG: u8> Networked for Log<BUG> {
    type Message = Infallible;

    fn receive(message: Infallible) -> Option<Input> {
        match message {}
    }

    fn send(_: Synced) -> Vec<(NodeId, Infallible)> {
        Vec::new()
    }
}

/// The highest answer that each log gave to its client.
type Answers = BTreeMap<NodeId, u64>;

fn logs<const BUG: u8>() -> System<Infallible, Answers> {
    System::<Infallible, Answers>::new()
        .topology(|rng, nodes| {
            for id in 1..=1 + rng.below(3) {
                nodes.add::<Log<BUG>>(id, id, Disk::default());
            }
        })
        .on("append", Weight::chaos(10), |stage| {
            let count = 1 + stage.rng().below(3);
            if let Some(id) = stage.any::<Log<BUG>>() {
                stage.input::<Log<BUG>>(id, Input::Append(count));
            }
        })
        .on("sync", Weight::always(5), |stage| {
            if let Some(id) = stage.any::<Log<BUG>>() {
                stage.input::<Log<BUG>>(id, Input::Sync);
            }
        })
        .observe::<Log<BUG>>(|answers: &mut Answers, me, done| {
            for Synced(entries) in done.outputs {
                answers.insert(me, *entries);
            }
        })
}

/// An answer is kept, by the disk itself and after any crash.
fn kept<const BUG: u8>(world: &World<Infallible, Answers>) -> Result<(), String> {
    for (id, answered) in world.ledger() {
        let disk = world.disk::<Log<BUG>>(*id).ok_or("no such log")?;
        let entries = disk.state().entries;
        if entries < *answered {
            return Err(format!("log {id} answered {answered} and has {entries}"));
        }
    }
    Ok(())
}

fn model() -> Follower {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/system_quint/Log.qnt");
    Follower::load(path)
        .and_then(|model| model.invariant("syncedIsShown"))
        .unwrap_or_else(|error| panic!("{error}"))
}

fn followed<const BUG: u8>() -> System<Infallible, Answers> {
    logs::<BUG>().model(model(), |world| {
        label!("start", names = Value::set(world.ids::<Log<BUG>>()))
    })
}

#[test]
fn a_crash_loses_a_suffix_that_no_sync_covered() {
    let report = followed::<NONE>()
        .always("an answer is kept", kept::<NONE>)
        .walk()
        .seeds(200)
        .chaos_steps(150)
        .env_prefix(Some("LOG_WALK"))
        .run_each(|run| {
            let some = |wanted: fn(&Happened) -> bool| run.events().any(wanted);
            let lost = some(|fact| matches!(fact, Happened::LostBatches(_, lost) if *lost > 0));
            let before = some(|f| matches!(f, Happened::CrashedAt(_, CrashPoint::BeforePersist)));
            let between = some(|f| matches!(f, Happened::CrashedAt(_, CrashPoint::BeforeSend)));
            sometimes!(lost, "a crash lost a write that no sync covered");
            sometimes!(before, "a crash before the writes of a batch");
            sometimes!(between, "a crash after the writes of a batch");
        })
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(report.seeds, 200);
}

/// The engine of the walk is the same: a branched run starts the model again,
/// and it replays.
#[test]
fn a_campaign_of_logs_explores_and_replays() {
    let walk = followed::<NONE>()
        .must_reach(["deep"])
        .walk()
        .seeds(2)
        .chaos_steps(60)
        .explore(20)
        .env_prefix(None);
    let mut branched = Vec::new();
    let report = walk.run_each(|run| {
        if !run.timeline.branches.is_empty() {
            branched.push((run.timeline.clone(), format!("{:?}", run.log)));
        }
    });
    report.unwrap_or_else(|error| panic!("{error}"));
    let (timeline, log) = branched.first().expect("a branched run");
    let again = walk.replay_timeline(timeline);
    let again = again.unwrap_or_else(|failure| panic!("{failure}"));
    assert_eq!(format!("{:?}", again.log), *log);
}

fn red(system: System<Infallible, Answers>) -> String {
    let walk = system.walk().seeds(200).chaos_steps(150).env_prefix(None);
    match walk.try_run().expect_err("a seed is red") {
        WalkError::Seed(failure) => failure.message,
        other => panic!("a seed fails, not the coverage: {other}"),
    }
}

/// Several walks share one model. Each starts it again, a bug is still red, and
/// the test reads the model at the end.
#[test]
fn walks_share_one_model() {
    let shared = Rc::new(RefCell::new(model()));
    let followed = |system: System<Infallible, Answers>| {
        system.model(Rc::clone(&shared), |world| {
            label!("start", names = Value::set(world.ids::<Log<NONE>>()))
        })
    };
    for _ in 0..2 {
        let walk = followed(logs::<NONE>()).must_reach(["deep"]).walk();
        let report = walk.seeds(20).env_prefix(None).try_run();
        report.unwrap_or_else(|error| panic!("{error}"));
    }
    assert!(shared.borrow().taken().contains_key("Sync"));
    let shared = Rc::clone(&shared);
    let message = red(logs::<LAZY_SYNC>().model(shared, |world| {
        label!("start", names = Value::set(world.ids::<Log<LAZY_SYNC>>()))
    }));
    assert!(message.contains("no step Crash("), "{message}");
}

/// "No label for a crash" is a claim, and the view after the boot judges it.
#[test]
fn a_crash_that_loses_memory_without_a_label_is_red() {
    let message = red(followed::<SILENT_CRASH>());
    assert!(message.contains("log["), "{message}");
}

/// A sync that may wait is no sync: the model and the oracle both see it.
#[test]
fn a_write_that_is_wrongly_relaxed_is_red() {
    let message = red(followed::<LAZY_SYNC>());
    assert!(message.contains("no step Crash("), "{message}");
    let message = red(logs::<LAZY_SYNC>().always("an answer is kept", kept::<LAZY_SYNC>));
    assert!(message.starts_with("an answer is kept: log"), "{message}");
}

/// One log with the name 1, moved by hand.
fn script() -> Harness<World<Infallible>> {
    System::new().machines::<Log<NONE>>([1], |me| me).harness(1)
}

fn give(harness: &mut Harness<World<Infallible>>, input: Input) {
    harness.with(|world, cx| world.input::<Log<NONE>>(1, input, cx));
}

fn entries(harness: &Harness<World<Infallible>>) -> (Option<u64>, u64) {
    let world = harness.model();
    let role = world.role::<Log<NONE>>(1).map(|log| log.entries);
    let disk = world.disk::<Log<NONE>>(1).expect("the log");
    (role, disk.state().entries)
}

/// A schedule that a seed found becomes a test: crash at one point of a step.
#[test]
fn a_script_crashes_a_node_inside_a_step() {
    for point in [CrashPoint::BeforePersist, CrashPoint::BeforeSend] {
        let mut harness = script();
        give(&mut harness, Input::Append(1));
        assert_eq!(entries(&harness), (Some(1), 1));
        harness.with(|world, _| world.crash_at(1, point));
        give(&mut harness, Input::Sync);
        assert_eq!(entries(&harness).0, None, "the log is down");
        // The batch reached the disk, or it did not. No client has an answer.
        let unsynced = harness.model().disk::<Log<NONE>>(1).map(SimDisk::unsynced);
        assert_eq!(unsynced, Some(0), "a crash leaves no write that waits");
        if point == CrashPoint::BeforeSend {
            assert_eq!(entries(&harness).1, 1, "the sync was durable");
        }
        harness.restart(&1);
        // The crash hits one step only.
        give(&mut harness, Input::Append(1));
        give(&mut harness, Input::Sync);
        let run = harness.into_run();
        let facts: Vec<_> = run
            .events()
            .filter(|fact| matches!(fact, Happened::CrashedAt(..)))
            .collect();
        assert_eq!(facts, [&Happened::CrashedAt(1, point)]);
    }
}

/// A script says how many batches of writes a crash keeps.
#[test]
fn a_script_says_what_a_crash_loses() {
    for (keep, kept) in [(0, 0), (1, 1), (2, 2)] {
        let mut harness = script();
        give(&mut harness, Input::Append(1));
        give(&mut harness, Input::Append(1));
        harness.with(|world, cx| world.crash_losing(1, keep, cx));
        assert_eq!(entries(&harness), (None, kept));
        // A node that is down does not crash again.
        harness.with(|world, cx| world.crash_losing(1, 0, cx));
        harness.restart(&1);
        assert_eq!(entries(&harness), (Some(kept), kept));
        let run = harness.into_run();
        let lost: Vec<_> = run.events().cloned().collect();
        let lost = lost.contains(&Happened::LostBatches(1, 2 - keep));
        assert_eq!(lost, keep < 2);
        assert_eq!(run.stats.crashes, 1);
    }
}

#[test]
fn a_disk_keeps_batches_in_order() {
    let mut disk = SimDisk::new(Disk::<NONE>::default());
    disk.persist(&[Write::Append]);
    disk.persist(&[Write::Append]);
    assert_eq!((disk.unsynced(), disk.state().entries), (2, 2));
    // The last one is lost.
    assert_eq!(disk.clone().crash(1), 1);
    // A batch of two is kept whole, or lost whole.
    let mut two = SimDisk::new(Disk::<NONE>::default());
    two.persist(&[Write::Append, Write::Append]);
    assert_eq!((two.unsynced(), two.crash(1)), (1, 0));
    two.persist(&[Write::Append, Write::Append]);
    assert_eq!((two.crash(0), two.state().entries), (1, 2));
    // A synced write takes the ones before it along.
    disk.persist(&[Write::Sync]);
    assert_eq!((disk.unsynced(), disk.crash(0)), (0, 0));
    assert_eq!(disk.state().entries, 2);
}

#[test]
fn a_node_that_never_crashes_stays_up() {
    let walk = logs::<NONE>()
        .never_crash([1])
        .walk()
        .seeds(100)
        .env_prefix(None);
    let mut crashes = 0;
    walk.run_each(|run| {
        for fact in run.events() {
            assert!(!matches!(fact, Happened::CrashedAt(1, _)), "{fact:?}");
            crashes += u64::from(matches!(fact, Happened::CrashedAt(..)));
        }
        let one_died = run
            .log
            .iter()
            .any(|logged| matches!(logged.entry, Entry::Crash(1)));
        assert!(!one_died, "seed {}", run.seed);
    })
    .unwrap_or_else(|error| panic!("{error}"));
    assert!(crashes > 0, "the other nodes crash inside a step");
}

#[test]
fn a_system_that_does_not_heal_is_red() {
    let system = logs::<NONE>().eventually("each log has 1000 entries", |world| {
        for id in world.ids::<Log<NONE>>() {
            if world
                .role::<Log<NONE>>(id)
                .is_none_or(|log| log.entries < 1000)
            {
                return Err(format!("log {id} is short"));
            }
        }
        Ok(())
    });
    let message = red(system);
    let wanted = "each log has 1000 entries: log 1 is short";
    assert!(message.contains(wanted), "{message}");
}

/// The state of a run stays the one of that run.
#[test]
fn a_run_that_ended_keeps_the_state_of_its_model() {
    let walk = followed::<NONE>().walk().env_prefix(None);
    let run = |seed| {
        walk.replay(seed)
            .unwrap_or_else(|failure| panic!("{failure}"))
    };
    let first = run(1);
    let state = first.model.model_state();
    assert!(state.is_some());
    let second = run(2);
    assert_ne!(second.model.model_state(), state, "another run");
    assert_eq!(first.model.model_state(), state);
}

/// A trace of the model for the log 1: how many entries it shows, with none
/// synced.
fn trace(entries: &[u64]) -> Vec<State> {
    let one = |count: u64| Value::map([(1_u64, count)]);
    let state = |count: &u64| State::from([("log".into(), one(*count)), ("synced".into(), one(0))]);
    entries.iter().map(state).collect()
}

/// One log beside its model.
fn single<const BUG: u8>() -> System<Infallible> {
    System::<Infallible>::new()
        .machines::<Log<BUG>>([1], |me| me)
        .on("append", Weight::chaos(10), |stage| {
            let count = 1 + stage.rng().below(3);
            stage.input::<Log<BUG>>(1, Input::Append(count));
        })
        .model(model(), |_| label!("start", names = Value::set([1_u64])))
}

fn steps(run: &Run<World<Infallible>>) -> Vec<String> {
    let step = |fact: &Happened| match fact {
        Happened::Step(_, label) => Some(label.to_string()),
        _ => None,
    };
    run.events().filter_map(step).collect()
}

fn replay(system: System<Infallible>, entries: &[u64]) -> Vec<String> {
    let run = system.replay(&trace(entries));
    steps(&run.unwrap_or_else(|why| panic!("{why}")))
}

/// Each state of the trace is a state of the run, also when the trace comes
/// back to an old one, and when one step of the code is three of the model.
#[test]
fn a_replay_takes_each_state_of_the_trace() {
    let append = "Append(n = 1)";
    assert_eq!(
        replay(single::<NONE>(), &[0, 1, 0]),
        [append, "Crash(kept = 0, n = 1)"]
    );
    assert_eq!(replay(single::<NONE>(), &[0, 1, 2, 3]), [append; 3]);

    // No step takes the log from 0 to 5 at once.
    let error = single::<NONE>().replay(&trace(&[0, 5, 0])).err();
    let error = error.expect("the code has no such step");
    assert!(error.contains("to state 1 of the trace"), "{error}");
    let system = single::<NONE>().never_crash([1]);
    let error = system.replay(&trace(&[0, 1, 0])).err();
    let error = error.expect("this node does not crash");
    assert!(error.contains("to state 2 of the trace"), "{error}");
}

fn fewer_than_three(world: &World<Infallible>) -> Result<(), String> {
    match world.role::<Log<NONE>>(1) {
        Some(log) if log.entries >= 3 => Err(format!("{} entries", log.entries)),
        _ => Ok(()),
    }
}

/// A judge speaks for the steps of the trace, and not for the other steps
/// that the search tries.
#[test]
fn a_replay_is_judged_on_its_own_steps() {
    let system = single::<NONE>().always("fewer than three", fewer_than_three);
    assert_eq!(replay(system, &[0, 1]).len(), 1);
}

#[test]
#[should_panic(expected = "fewer than three: 3 entries")]
fn a_trace_that_shows_a_bug_is_red() {
    let system = single::<NONE>().always("fewer than three", fewer_than_three);
    replay(system, &[0, 1, 2, 3]);
}

/// The script of a steered walk runs as it was found, and the buggify sites
/// fire after it.
#[test]
fn a_steered_walk_reaches_the_trace_with_buggify_on() {
    let walk = single::<BUGGIFIED>().steer(&trace(&[0, 1, 2, 0]));
    let walk = walk.unwrap_or_else(|why| panic!("{why}"));
    let report = walk.seeds(50).env_prefix(None).try_run();
    report.unwrap_or_else(|error| panic!("{error}"));
}

/// The log of a seed has the node and the value of each input, and a script
/// can make the same move.
#[test]
fn a_script_makes_a_move_of_the_system() {
    let mut harness = single::<NONE>().harness(3);
    harness.act(Move::named("append"));
    let run = harness.into_run();
    let given = run
        .events()
        .any(|fact| matches!(fact, Happened::Input(1, text) if text.starts_with("Append(")));
    assert!(given, "{:?}", run.log);
}

#[test]
#[should_panic(expected = "two nodes have the name 1")]
fn two_nodes_with_one_name_are_refused() {
    let system = System::<Infallible>::new().machines::<Log<NONE>>([1, 1], |me| me);
    drop(system.harness(1));
}

#[test]
#[should_panic(expected = "call System::model")]
fn must_reach_without_a_model_is_refused() {
    drop(System::<Infallible>::new().must_reach(["done"]).walk());
}

# A Quint Model Beside the Code

<!-- toc -->

TLC judges a finished trace, and each trace costs about a second ([Checking Runs Against a TLA+ Spec](./35-trace-checking.md)). So we check three seeds with TLC and hope that the other thousands are like them. What if the model could run next to the code, in the same process, and judge **every step of every seed**?

[Quint](https://quint-lang.org) makes this possible. It is a language for specifications with the ideas of TLA+ and the syntax of a programming language. Its evaluator is a Rust library. `moonpool-quint` puts that library behind a small type, the `Follower`. The code takes a step, the model takes the same step, and then both must have the same state.

## One Step

Here is a rule of Paxos in the model. An acceptor promises a ballot only when it is higher than its last promise, and it reports its last vote:

```text
action Promise(a: int, b: int, vb: int, vv: int): bool = all {
  opened.contains(b),
  b > prom.get(a),
  vb == vbal.get(a),
  vv == vval.get(a),
  prom' = prom.set(a, b),
  promises' = promises.union(Set({ acc: a, bal: b, vbal: vb, vval: vv })),
  // ... every other variable keeps its value
}
```

The lines without a prime are **guards**: they say when the step is allowed. The lines with a prime give the next state. The test calls the action by its name, with every argument:

```rust,ignore
use moonpool_quint::{Follower, Value, label, view};

let mut model = Follower::load("tests/paxos_quint/Paxos.qnt")?.invariant("safe")?;
model.start(&label!("start", names = Value::set(0..3)))?;

// The code: acceptor 1 promised ballot 7, and it had no vote.
model.follow(&label!("Promise", a = 1, b = 7, vb = 0, vv = 0))?;
// The disk of the code against the state of the model.
model.compare(&view! { prom[1] = acceptor.promised })?;
```

Three things can go wrong, and each one is a finding:

| Refusal | Meaning |
|---------|---------|
| the model has no step `Promise(a = 1, b = 3, ..)` in its state | The code took a step that a guard forbids. The message gives the state of the model. |
| `prom[1]` is 0 in the code and 7 in the model | The step was allowed, but the code did something else with its state. |
| the step breaks `safe` in the model | The model itself is wrong: its guards allow a bad state. |

The other refusals are mistakes of the test: an action that does not exist, an argument with a wrong name or a wrong type, a random choice inside the action. They fail too. No refusal is a skip.

## Beside a Walk

A [random walk](../part5-building-on-top/09-walk.md) over pure state machines is the best driver for a follower. Load the model once, because the compilation takes about a second. Start it again for each seed. Then follow in the place where the code takes a step, and compare in `check`, which the walk calls after every step:

```rust,ignore
let model = Rc::new(RefCell::new(Follower::load(path)?.invariant("safe")?));
Walk::new()
    .model(move |_| Paxos::with_model(Rc::clone(&model)))
    .seeds(200)
    .run();

// In the model of the walk, when an acceptor promised:
self.follower.borrow_mut().follow(&label!("Promise", a = to, b = ballot, vb = vb, vv = vv))
    .unwrap_or_else(|refusal| panic!("{refusal}"));

// In `check`:
self.follower.borrow_mut().compare(&self.view())
    .unwrap_or_else(|refusal| panic!("{refusal}"));
```

With the shape of [Write a Role as a State Machine](../part5-building-on-top/10-machines.md) you write none of these calls: `System::model` makes them.

The panic becomes a failed seed, with its number, its step and the last steps before it. `crates/moonpool-walk/tests/paxos.rs` does this for real: 200 seeds, about 4 seconds in a debug build.

What does the walk gain? Its own oracle says "at most one value is chosen". An acceptor that forgets its promise breaks that rule in about one seed in a hundred, and only at the end of a long chain of events. The follower is red on the first seed, at the crash that lost the promise. The invariant on the outcome waits for the damage. **The follower sees the wrong step.**

## Write a Model That Can Follow

- **Each choice is a parameter.** An action with a `nondet` or an `any` has many possible next states, and the follower would pick one at random. It refuses such an action. Put the choices in `step`, which only the simulator and the model checkers of Quint use.
- **The topology is a parameter too.** Write an action `start(names)`, so that each seed has its own set of nodes. A `const` with an instance is not supported.
- **One module, no import.** The follower reads the variables of the main module only, so it refuses to load a model with an `import` or an instance.
- **Every action gives a value to every variable.** The follower refuses a step that forgets one.
- **One action is one step.** `then`, `reps`, `expect` and `fail` are for the `run` tests of Quint. An action that uses one does not load, because the states between its steps would have no judge.
- **Messages stay in a set forever.** A lost, late or repeated message then needs no step in the model.
- **A crash is a step when it loses something.** In this model a promise is on the disk before anybody sees it, so a crash changes nothing and has no action. When your protocol has memory that a crash loses, give it an action.

A step of the code that the model does not have is either a bug or a missing action. Fix one of them. There is no list of steps to skip, because a skipped step is a place where nobody looks.

The same file works with the tools of Quint. `quint run Paxos.qnt --invariant safe` explores the model alone. Do this first: a model that is wrong makes a bad judge.

## What the Follower Cannot See

An accepted run proves little if the follower cannot refuse. There are three blind spots, and a tool for each one:

- **A variable that no view shows.** `never_compared()` lists them. A view of one entry counts for the whole variable, so show the entries of every node. In the Paxos test, `promises` is such a variable. It is judged later, by the guard of `Propose` that reads it.
- **An action that no seed takes.** `taken()` counts each action. Use `holds("adopted")` with a `val` of the model to ask if a seed reached the state that you care about.
- **A rule that the model does not state.** Plant bugs. The Paxos test has thirteen, and each one must turn the follower red. Then turn the question around: remove one guard of the model, and see if a test turns red. A planted bug often breaks two guards at once, so it does not show that each one works. The same file has a short script for that, with one wrong step for each guard.

The follower judges **safety**. It says nothing about a system that stops: keep the convergence check of the walk or of the simulation for that.

## TLC or a Follower?

| | Trace with TLC | Follower |
|---|---|---|
| Cost | about a second for each trace | tens of microseconds for a step, one second to load |
| Coverage | a few seeds | every seed |
| When it is red | after the run | at the step |
| A step that the code does not log | TLC can search for it | not possible: each step has a label with every argument |
| Runs in | any test with a `Trace` | a dev-dependency on `moonpool-quint` |

Use a trace when the spec is in TLA+ already, or when you cannot name each step of the code. Use a follower for a protocol core without I/O, where one function call is one step.

`moonpool-quint` is not on crates.io, because the evaluator of Quint is not there. Depend on it by git, in `dev-dependencies`:

```toml
[dev-dependencies]
moonpool-quint = { git = "https://github.com/PierreZ/moonpool" }
```

`Follower::load` runs the program `quint` to compile the model. The nix dev shell has it, and `MOONPOOL_QUINT` names another one. A test fails when it is missing. The model is compiled at each load, so the test never judges the code with an old version.

## A Trace from Quint

The simulator and the model checkers of Quint write traces in the ITF format. `ItfTrace::parse` reads one: the variables of each state, and with `quint run --mbt` also the action and its choices. Use it to run the code along a path that the model found. Keep the file of the trace, not the seed of `quint run`: another version of Quint gives another run for the same seed.

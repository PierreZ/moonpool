# Write a Role as a State Machine

<!-- toc -->

Deterministic simulation asks one thing of our architecture: the code reaches the world through providers, so one seed owns the world. This chapter asks for a second thing, one level lower. **A role is a function of its state and of one input. It returns writes and messages, and it shows its state.**

Why pay for that? Because one description of the role then gets three judges:

- A **walk** runs the real code on random schedules, and crashes it at each point between a write and a message.
- A **model** follows each step of each walk, and is red at the first wrong one.
- A **model checker** explores the model, and the walk runs its counterexample on the real code.

The shape is in `moonpool-machine`. It has no dependency, so a production crate uses it. The walk is in [`moonpool-walk`](./09-walk.md), and the model runs in [`moonpool-quint`](../part3-building/37-quint-follower.md). Both are for tests.

## The Seven Rules

1. **No I/O, no clock, no random number.** Time is an input. So is a random number.
2. **One step takes one input.** It returns writes, then messages.
3. **The durable state is a value.** `boot(disk)` rebuilds the role from it, the first time and after each crash.
4. **`assert!` judges the state of the role only.** Never use it on what a peer sends. A fault of the network must not look like a bug.
5. **Each step has a label** with every argument of it: what the role did, in the words of the model.
6. **The role shows a view**: the part of its state that the model has too.
7. **A model stands beside the role**, and each guard of the model has a control: a test where this guard alone turns red.

Rules 1 to 4 make the role testable. Rules 5 to 7 make it verifiable. You can stop after rule 4 and still have the walk and its crashes.

## A Role

Our example is an acceptor of single-decree Paxos. The whole program is in `crates/moonpool-walk/tests/paxos_machines`. First, what is on the disk:

```rust,ignore
#[derive(Clone, Default)]
struct AcceptorDisk {
    promised: u64,
    vote: Option<Vote>,
}

enum AcceptorWrite {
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
```

Then the role:

```rust,ignore
impl Machine for Acceptor {
    type Config = NodeId;
    type Input = Msg;
    type Output = (NodeId, Msg);
    type Disk = AcceptorDisk;

    fn boot(me: &NodeId, disk: &AcceptorDisk) -> Self {
        Self { me: *me, disk: disk.clone() }
    }

    fn step(&mut self, input: Msg) -> Step<Self> {
        match input {
            Msg::Prepare { from, ballot } if ballot > self.disk.promised => {
                let promise = Msg::Promise { from: self.me, ballot, vote: self.disk.vote };
                self.save(AcceptorWrite::Promised(ballot)).send((from, promise))
            }
            Msg::Accept { ballot, value } if ballot >= self.disk.promised => {
                self.save(AcceptorWrite::Voted(Vote { ballot, value }))
            }
            // Too old, or not for an acceptor.
            _ => Step::new(),
        }
    }
}
```

`Config` is what the role gets at each boot and never changes: its name, its peers, its limits. `save` is a helper of the acceptor: it applies the write to the memory, and adds it to the step.

There is no error path for the disk and no `await`. A unit test is a few lines, because the disk is a value: `acceptor.step(input).save(&mut disk)` gives the messages of the step.

### Persist, then Send

The oldest bug of a consensus core is a message that leaves before its write is durable. So a `Step` keeps its outputs private. You read its `writes()`, you persist them, and then `persisted()` gives you the outputs. The name of the method is the promise that you make. The compiler hides the outputs, but it does not check that promise.

Better, do not write that loop. `Driver` has it. You give it a `Host`, with one method for the store and one for the network:

```rust,ignore
impl Host<Acceptor> for Node {
    type Error = std::io::Error;

    async fn persist(&mut self, writes: &[AcceptorWrite]) -> std::io::Result<()> {
        if writes.is_empty() {
            return Ok(());
        }
        self.journal.append(writes).await?;
        self.journal.sync().await
    }

    fn send(&mut self, outputs: Vec<(NodeId, Msg)>) -> std::io::Result<()> {
        self.network.queue(outputs);
        Ok(())
    }
}

let mut driver = Driver::<Acceptor>::boot(&me, &node.journal.load().await?);
while let Some(message) = node.network.next().await {
    driver.step(message, &mut node).await?;
}
```

The walk has a `Host` too, over a disk that is a value. **Production and the walk run the same loop**, so the order that the walk judges is the order that production has.

What if the disk gives an error in the middle of a step? The memory of the role is then ahead of its disk. The driver drops the role, and each later step answers `Stopped::Before`. The only way on is a new boot from the disk. The same is true when the future of a step is dropped.

### A Write That May Wait

An fsync for each step is expensive, and some writes do not need one. "This slot is chosen" can be learned again. `Durable::relaxed` marks such a write. A batch of relaxed writes alone waits for the next fsync, and a crash may lose the last ones. The writes of one step stay atomic.

The walk takes you at your word. It loses the relaxed writes at a crash, so a write that is wrongly relaxed turns red.

### A Core That Gives Its Work in Batches

Many cores have another surface: `ready()` gives a batch, the caller persists it, sends it, and calls `advance()`. An adapter gives that core the shape. Its `step` feeds the input and returns the first batch. `Machine::more` returns the next batch until there is none. Each batch is a step of its own for the driver, so a crash can hit between two of them.

A core that lives in another crate needs a type of yours around it, because Rust lets you implement a foreign trait only for your own type. That is also the place for what the core does not show, such as the acceptors whose promise it counted.

## The Label and the View

Two more methods link the role to its model:

```rust,ignore
impl Modeled for Acceptor {
    fn labels(&self, done: &Done<'_, Self>) -> Vec<Label> {
        // From each promise that it sends:
        //     label!("Promise", a = self.me, b = *ballot, vb = vb, vv = vv)
        // From each vote that it wrote:
        //     label!("Vote", a = self.me, b = *ballot, v = *value)
    }

    fn view(&self) -> View {
        view! {
            prom[self.me] = self.disk.promised,
            vbal[self.me] = ballot,
            vval[self.me] = value,
        }
    }
}
```

`Done` holds what the step did: its input, its writes and its outputs. **Build the label from what the role did, not from what it should do.** The promise above reports the vote that is in the message. If a bug hides the vote, the label shows it, and the model refuses the step. A label that reads `self.disk.vote` would hide the bug.

No label means that the model has nothing to do: a repeated message, a refusal. The view is compared after such a step too, so a step that changes something in silence is red.

### A Crash Is a Step Too

The default is that a crash has no label. That is a claim: "the model loses nothing". The view after the next boot judges it. The acceptor makes this claim, because everything it shows is on its disk.

A role that shows a part of its memory, or that has relaxed writes, loses something. Then `Modeled::crash` gives the label, from what the crash left on the disk. The action of the model says what a crash may take:

```text
action Crash(n: int, kept: int): bool = all {
  synced.get(n) <= kept,
  kept <= log.get(n),
  log' = log.set(n, kept),
  synced' = synced.set(n, kept),
}
```

## The System

The roles share one message type. `Networked` says which inputs are messages, and who gets each output. Then the test describes the system:

```rust,ignore
fn paxos() -> System<Msg, Votes> {
    System::new()
        .machines::<Acceptor>([0, 1, 2], |me| me)
        .machines::<Proposer>([10, 11], |me| ProposerConfig { me, /* .. */ })
        .on("ask", Weight::always(8), |stage| {
            let value = 1 + stage.rng().below(4);
            if let Some(proposer) = stage.any::<Proposer>() {
                stage.input::<Proposer>(proposer, Input::Ask(value));
            }
        })
        .observe::<Acceptor>(|votes: &mut Votes, me, done| { /* keep each vote */ })
        .always("at most one value is chosen", |world| { /* Err(why) is red */ })
        .eventually("a value is chosen", |world| { /* Err says what is missing */ })
}

#[test]
fn paxos_follows_its_model() {
    let model = Follower::load("tests/paxos_quint/Paxos.qnt")?.invariant("safe")?;
    paxos()
        .model(model, |_| label!("start", names = Value::set([0, 1, 2])))
        .must_reach(["adopted", "split"])
        .walk() // a Walk, with every setting of the last chapter
        .seeds(200)
        .run();
}
```

You write the roles, the clients and the judges. The kit owns the rest:

| The kit has | What it does |
|-------------|--------------|
| the mailbox | delivers in any order, drops, repeats |
| a disk for each node | keeps the synced writes, and may lose the last relaxed batches at a crash |
| the crashes | at any time, and inside a step: before its writes, or between its writes and its messages (one chance in 64 for each) |
| the restarts | `boot` from the disk, then the view against the model |
| the model | takes each label, and is compared with every node that is up |

The parts of a system:

- **`machines`** adds nodes with an empty disk. `topology` draws the nodes from the seed, with what is on their disks. `never_crash` is for a party of the test, such as a client: only a move can crash it.
- **`on`** adds a move: a client asks, a timer fires, or a steer brings the run near a rare state. The `Weight` says in which phase. The `Stage` can give an input to a node, crash it, restart it, or lose messages in flight.
- **`observe`** sees each step of a role once its writes are on the disk, and writes to the **ledger**, a value that lives for one run. An oracle often needs the past: "every vote that was ever durable" is in no state of a role. A relaxed write is seen too, and a crash may still lose it.
- **`always`** is safety, after each delivery and each step. **`eventually`** is liveness, once the faults stopped.
- **`must_reach`** names definitions of the model. The campaign is red when no seed makes one true. A walk that never reaches the hard case proves nothing about it.

`System::walk` gives a [`Walk`](./09-walk.md). So the seeds, the replay of one seed, the exploration, the swarm and the check of determinism are the ones that you know. `System::harness(seed)` gives one run to move by hand, and `World::crash_at` crashes a node at one point of its next step. `World::crash_losing` crashes it now, and says how many of the batches that no fsync covers reach the disk.

Several walks can share one model: give each system a clone of `Rc<RefCell<Follower>>`. The file is compiled once, and the test can ask the model at the end which actions it took and which variables no view showed.

## Write a Model That Can Turn Red

The chapter on the [follower](../part3-building/37-quint-follower.md) has the form of a model that can follow. Here is how to make it a judge.

- **Write the model from the paper, not from the code.** A model that copies the code accepts its bugs.
- **Model what the protocol says, and no more.** The batching, the retries and the caches have no action. They are steps with no label, and the view proves that they change nothing.
- **Put each rule in one guard**, and give each guard its control. A script gives the model a step that this guard alone forbids. Remove the guard, and the script must be red. `each_guard_of_the_quint_model_refuses_alone` in `tests/paxos.rs` does this for the fourteen guards of Paxos.
- **State the hard cases as definitions**, and pass them to `must_reach`. In our model `split` is the state where two acceptors hold votes for two values and none is chosen. The next proposer must take the value of the higher ballot.
- **Plant bugs in the role.** Wrap the role, and change one thing: a write that is lost, a field that is hidden. The role itself stays clean. `tests/paxos_machines/bugs.rs` has three.

What does each judge see? The oracle "at most one value is chosen" is red when the damage is done: two values are chosen, after a long chain of events. The model is red at the first wrong step, on almost any seed. Keep both. The oracle does not depend on the model, so it is there on the day the model is wrong.

## From the Model Back to the Code

A model checker explores states that a random walk seldom reaches. Quint writes its trace in a file, in a format named ITF. Ask it for a rare state as if it were a bug:

```text
quint run Paxos.qnt --max-steps 10 --invariant neverSplit --out-itf split.itf.json
```

`System::replay` runs the trace on the code:

```rust,ignore
let trace = ItfTrace::load("tests/paxos_quint/split.itf.json")?;
let run = paxos().model(model, start).replay(&trace.variables())?;
```

A trace has states, and no names of steps. So the kit looks for them. For each state, it tries the deliveries, the moves, the crashes and the restarts that the code can do, and keeps the ones that bring the model there. Each state of the trace must be a state of the model in the run, in order. Up to three steps that the model does not see may stand between two states.

There are three results:

- **The trace runs and the judges are green.** The code does what the model says, in this rare case too.
- **The trace runs and a judge is red.** The counterexample of the model is a bug of the code.
- **No step of the code brings the model to a state.** The error names the state and the difference. The model allows something that the code never does. This is common: in our model the ballots 2 and 4 may run at the same time, but in the code they belong to one proposer. The model is wider than the code, so it is still a safe judge.

`System::steer` goes one step further. Each seed of the walk starts at the end of the trace, and then goes on at random with faults. The checker finds the rare state, and the walk looks around it.

Keep the ITF file in the repository, not the seed of `quint run`. The seed gives another trace on another version of Quint.

## What This Does Not Do

- **It does not test your store or your network.** The disk of the walk is a value. The code of your `Host` needs a [simulation](../part3-building/01-first-simulation.md).
- **It is not a proof.** A walk samples schedules, and a follower judges the steps that were taken. The model checker enumerates the model, within the bounds that you give it.
- **It searches a trace in one topology.** A script is one path, so `replay` and `steer` use the nodes of one fixed draw.
- **It can miss the steps of a trace.** The search stops after 20,000 tries. It takes a hidden step only where a state needs it, and it tries each move with 64 draws. An error of `replay` is a question, not a verdict.
- **It does not shrink a failing seed.** The log has each message, each input of a move, each crash and each label, and `System::harness` turns the part that matters into a test.

The old way stays. A type that implements [`Model`](./09-walk.md#a-model) owns its whole world, and the walk drives it. Use it for a core that is not a set of roles with disks. For everything else, start here.

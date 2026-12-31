# Health: Is the System Settled?

<!-- toc -->

A machine dies at 3 in the morning. Your system starts to heal: it picks a new replica, copies the data, and moves the traffic. When is it done? The operator wants to know before they go back to bed. Your test wants to know before it checks the data.

Most systems cannot answer. So each test reads the inside of the system, guesses, and then sleeps for some seconds. FoundationDB took another way: its tests ask the roles of the database for the work that is left. The system answers for itself.

`Health` in `moonpool-health` gives your system the place for that answer. The crate has no dependency, so the pure core of your protocol can use it. The facade has it as `moonpool::health`. The answer that we want is precise: **nothing to repair, nothing in flight, nothing planned**.

## Three States

Each part of the system holds one handle and says one of three states:

| State | Meaning |
|---|---|
| `Settled` | Nothing to repair, nothing in flight, nothing planned. |
| `Working` | Open work that this part does alone, now or later. |
| `Stuck` | Open work that this part cannot close alone. |

The parts form a tree. A machine is the top, its roles are children, and each role can have children too.

```rust,ignore
use moonpool_health::{Health, State};

let machine = Health::new("machine-3");
machine.settled();

let replica = machine.child("replica");
replica.working("replica behind", "1200 of 1500");

println!("{}", machine.report());
```

```text
working
  machine-3/replica: working: replica behind (1200 of 1500)
```

The first argument of `working` and `stuck` is a name that does not change while the work advances. A test or an alert can compare it. The second one is a detail for a person.

`report()` covers the part and everything below it. **The worst state wins**: one `Stuck` replica makes the machine `Stuck`. `Report::open` has one item for each part that is not `Settled`, sorted by path, so one seed always gives the same report.

But what does a part say before it says something? A new part is `Working`, with the item "did not report yet". Silence is never `Settled`.

## A Drop Closes the Part

What happens when a task dies? Its handle drops with it. When the last clone of a handle drops, the part leaves the tree, and **all its children leave with it**. No report shows the work of a task that is gone.

Then who says that a task is missing? The one who owns the list of tasks. The machine knows that it must run a replica, so the machine says `working("replica down", ..)` in its own state. The object has no call for a missing part, because it cannot know what you expect.

Three details matter when you place the handles:

- **The owner holds the handle.** A child does not keep its parent open. Keep the handle of the machine for as long as the machine lives.
- **A clone keeps the part open.** Give a reader a clone of the top, not of a part that must close.
- **A name belongs to the last one who takes it.** `child("replica")` takes the place of an older part with this name. This is what a task that starts again wants: it does not wait for the drop of the old one.

A handle can outlive its place in the tree: its parent closed, or a new part took its name. It is then the top of its own small tree. Its calls still work, and nothing that it says reaches the tree that it left.

## Wait for a Change

A reader does not poll. Each report has a `version` that goes up at each change of the part or of a part below it. A call that says the same state again changes nothing. `changed(seen)` returns when the version is not `seen`, so no change is lost between the report and the wait:

```rust,ignore
async fn wait_until_settled(health: &Health) -> Result<(), String> {
    loop {
        let report = health.report();
        match report.state {
            State::Settled => return Ok(()),
            State::Stuck => return Err(report.to_string()),
            State::Working => health.changed(report.version).await,
        }
    }
}
```

This function needs no runtime and no clock. It runs the same on tokio and under the simulator. In production, a loop of the same shape prints each report for the operator. In a test, the error names the part that needs help.

## Six Rules of Use

The object is only as honest as the parts that write in it.

1. **Each part sets its own state from its own facts.** No part guesses the state of another part.
2. **Planned work is `Working`.** A balancer that waits 60 seconds before it moves data is not done.
3. **Periodic work is not open work.** A scrub that runs is `Settled`. Damage that the scrub found, and that is not repaired, is `Working`.
4. **`Stuck` means that the system needs help.** In a simulation, treat a `Stuck` as a red run.
5. **A drop closes the part and all its children.** The one who owns a list answers for what is missing in it.
6. **No new timer.** The object needs none, and a reader waits with `changed`.

## What It Does Not Do Yet

The simulator does not read this object. `Health` does **not** change how a simulation ends a run: the runner knows nothing about it, and a `Stuck` does not fail a seed by itself. A test that wants the answer must wait for it, as in the function above, and must fail on `Stuck` itself.

The answer is also what the system believes. A bug can make a part say `Settled` too early. So wait for `Settled`, then [check the data](./12-assertions.md) as before.

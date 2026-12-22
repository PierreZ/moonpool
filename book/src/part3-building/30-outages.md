# Correlated Outages and Self-Crashes

<!-- toc -->

## The Whole Rack Goes Dark

Attrition takes one process or one failure domain at a time, and that is the point: it models the steady drizzle of failures a healthy cluster rides through. A rack-wide power loss is a different fault. Every process of a group loses power **at the same instant**. Every process memory is gone, and no peer can repair a copy from memory, because no peer is awake. What survives is what the disks hold, plus the page cache of a victim whose crash the fault engine refused (see below). Then the machines come back one by one, each on its own schedule, and one straggler takes much longer than the rest.

FoundationDB's simulator models this as `killDataCenter` in `sim2.actor.cpp`: it kills every machine of a datacenter in one loop and lets each machine's own reboot delay bring it back. A quorum protocol that never faces it has never had its recovery path tested from cold disks alone.

## Chaos::Outage

```rust
use std::time::Duration;
use moonpool_sim::{Chaos, ChaosMode, Outage, SimulationBuilder};

SimulationBuilder::new()
    .processes(3, || Box::new(Acceptor::new()))
    .processes(2, || Box::new(Matchmaker::new()))
    .enable_chaos([Chaos::Outage {
        config: Outage {
            start: Duration::from_secs(10)..Duration::from_secs(25),
            down: Duration::from_secs(1)..Duration::from_secs(5),
            straggler: Some(Duration::from_secs(20)..Duration::from_secs(40)),
            ..Outage::groups(["acceptor"])
        },
        mode: ChaosMode::Swarm,
    }])
    .chaos_duration(Duration::from_secs(30))
```

`Outage::groups` names the process groups that lose power together (their `Process::name`). It sets `probability` to 1.0, `start` to the first ten seconds of the window, `down` to one to ten seconds, and no straggler. Override the fields you care about.

| Field | Meaning |
|-------|---------|
| `groups` | The groups whose running processes crash together. Must name registered groups. |
| `probability` | Whether a seed has an outage at all. In `0..=1`. |
| `start` | When the outage strikes, measured from the opening of the chaos window. A draw past the window's end means no outage. |
| `down` | How long each victim stays down, drawn per victim. |
| `straggler` | How long the one straggler stays down. Must start at or after the end of `down`, so the straggler is always the last one back. |

The builder validates the regime before the first seed. An unregistered group (declare a group spawned mid-run with `SimulationBuilder::spawnable_group`), a probability outside `0..=1`, a range that ends before it starts, or a straggler range inside `down` returns `SimulationError::InvalidConfiguration` from `run()`. So does an outage registered without `chaos_duration`.

At most once per run, with `probability`, at a time drawn from `start`, every running process of the named groups crashes in the same tick. Each one restarts after its own draw from `down`. With a `straggler` range, one victim, picked at random, is held down for a draw from that range instead. A process already down at the outage instant is not a victim: it comes back on its own schedule. A process in the grace period of a graceful reboot still runs, so it is a victim: its grace ends at the outage instant, and it restarts after the outage's delay instead of its reboot's. A `.cluster()` group whose per-seed count drew zero has no live victim, so the outage lands on no one and the run goes on.

`ChaosMode::Random` keeps the outage on every seed, still subject to `probability`. `ChaosMode::Swarm` drops the outage on half the seeds and the straggler on half the rest, in two draws made whether or not the outage survives.

## Why the Fault Is Trustworthy

Two properties make the outage safe to build on.

Every draw comes from the simulation stream. The probability and start are drawn when the window opens. The delays are drawn at the outage instant, in ascending IP order. A seed or an exploration recipe replays **the same kill and restart schedule**.

Each restart is a scheduled `ProcessRestart` event, not a step of the injector. A restart lands even after the chaos window closes and the injector is gone, so a victim is never stranded down into the recovery tail. Victims count toward `dead_count`, and attrition never draws a dead process. Give the workload enough time after the window for the last straggler to come back.

## OutageLanded: Acting at the Instant No Copy Lives

The injector tells you when it has landed. Once every victim's kill has run, it publishes an `OutageLanded` under `OUTAGE_STATE_KEY` in the run's `StateHandle`:

```rust
use moonpool_sim::{OUTAGE_STATE_KEY, OutageLanded};

if let Some(landed) = ctx.state().get::<OutageLanded>(OUTAGE_STATE_KEY) {
    // landed.at: the instant the kills were decided.
    // landed.victims: every victim, ascending IP order.
    // landed.down: each victim's time down, parallel to victims.
    // landed.straggler: the one held longest, if any.
}
```

A custom injector that waits for that key can plan latent disk damage at the one moment no process of the group is awake to repair it. A process can read it after its own reboot to learn it came back from a group-wide cut.

## What the Fault Engine Spares

An outage is not a license to lose data no design survives. Each victim's crash goes to the [fault engine](33-aimed-faults.md) before it lands, one victim after the other, and the engine applies each admitted crash before it judges the next. A crash that would leave a shard with fewer copies than its `Keep` needs becomes a kill that keeps the page cache, as an attrition reboot does: the victim still goes down at the instant and its memory still empties, but its unsynced writes survive, so no copy is lost. The outage keeps its promise that every memory of the group is gone at once.

What can a crash cost? A process that goes down with a restart delay keeps its copies: a reboot is a pause. A crash costs a copy only when that copy holds bytes not synced yet, since the crash may tear them. The engine reads those bytes when it decides the crash, and the kill lands one scheduler tick later. A write, a length change or a namespace change that the process submits in that tick parks and never reaches the disk, so the crash costs what it was judged on. (A self-crash is different: the code chose it, and its writes still count until the kill lands.) So on a cold, synced cluster every victim crashes. With a commit in flight on every replica, enough of them keep their page cache for each shard to keep its rule.

A victim stays up only when its group leaves out `Kind::Reboot`, when the engine already knows it down, or when the end of its boot would abandon a declaration still being written whose bytes are damaged. `OutageLanded::victims` lists only the processes that went down. The engine draws nothing, so the delays drawn at the instant are the same whatever it spares. When every victim stays up, nothing lands and no `OutageLanded` is published. `crates/moonpool-sim/tests/outage.rs` shows both cases: an outage over a group whose `.only(..)` leaves out reboots takes nobody down, and an outage over a `Keep::All` group with unsynced writes on every copy still takes every victim down.

## Self-Crashes: A Process Chooses the Instant

An outage and attrition are the environment's decisions. A `hint!` is a request the simulator may refuse. Sometimes a test needs a crash at an exact point of a process's own protocol, with no regime in the way: mid-append, between two syncs, right after a lease is written. `SimContext::crash_self` is that command.

```rust
use std::time::Duration;
use moonpool_sim::RebootKind;

file.write_at(0, &new_sectors).await?;
// The kill lands one tick from now, while the sync is in flight.
ctx.crash_self(RebootKind::Crash, Some(Duration::from_millis(50)))?;
file.sync_all().await?; // never completes
```

The call schedules the same force kill a fault injector's `reboot` or `crash` does, one scheduler tick away. The process's tasks abort, its connections reset, and its storage goes through crash resolution, so every write not yet synced, including the one whose sync is in flight, resolves by crash physics. `RebootKind::CrashAndWipe` also wipes the disk. Call it, then keep awaiting the work it interrupts: the kill lands before that work's next storage completion.

With `Some(delay)` the process restarts that long after the kill. With `None` it stays down until a fault injector restarts it. No randomness is drawn, and the process counts as dead until it restarts. A self-crash is the code's own decision, so the fault engine records it and never refuses it. It excuses only the copies on its own machine, also a copy that a write makes dirty before the kill lands (the code keeps running until then); after a disk error the engine admitted at the price of that crash, it excuses nothing. With `None` it is a stop, and every copy the process holds counts as lost until the restart. Two calls are errors: `RebootKind::Graceful` (a process shuts down gracefully by returning) and a call from a workload (only a process can crash itself).

Code that holds no `SimContext`, such as a driver's hooks generic over `Providers`, takes a handle at boot:

```rust
// A SelfCrash is Clone + Send + Sync + 'static, so it rides into a hook.
let handle = ctx.self_crash()?;
handle.crash(RebootKind::Crash, Some(Duration::from_millis(10)))?;
```

`crates/moonpool-sim/tests/crash_self.rs` crashes a process between a write and its sync and checks, on the next boot, that every sector resolved to one of the two values the barrier-bounded crash model allows. Use a self-crash when the test is the point. Use a `hint!` when the shipped code should name the moment and the seed should decide.

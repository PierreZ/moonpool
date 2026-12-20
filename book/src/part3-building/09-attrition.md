# Attrition: Process Reboots

<!-- toc -->

## Why Processes Need to Die

A distributed system that only works while every node is healthy is a single point of failure with extra network hops. Real clusters lose nodes all the time. A rolling deployment restarts a process. A kernel panic kills one. A power failure wipes its storage. Your system must handle all three while it keeps serving requests.

Attrition is moonpool's built-in injector for that drizzle of failures. During the chaos window it waits an interval (1 to 5 simulated seconds by default), picks a live victim, kills it in one of three ways, and restarts it after a recovery delay. Then it waits again. The goal is to prove the system tolerates node loss without anyone writing a test per failure.

## Three Kinds of Reboot

`RebootKind` models three real failures.

**`Graceful`** is the controlled shutdown. The process's `ctx.shutdown()` token fires. The process gets a grace period to drain buffers, close connections and flush writes. If it has not returned when the period ends, it is force-killed. Send buffers drain during the grace period (FIN semantics). Then a fresh instance boots. This models rolling deployments and well-behaved process managers.

**`Crash`** is sudden death. The process task is cancelled at the crash instant, before its connections abort, so nothing the crash disturbs can wake it again. Connections abort with no drain. Peers see connection resets. Unsynced storage resolves by the disk's crash physics. The process runs no work until its restart. This models kernel panics, OOM kills and hardware faults.

**`CrashAndWipe`** is the worst case. Same as `Crash`, and every file the process owns is deleted. The process restarts as a brand-new node. The wipe is scoped to the process's IP, so other processes keep their disks. This models a replaced machine or a lost disk.

## The Attrition Configuration

```rust
use moonpool_sim::{Attrition, AttritionScope};

Attrition {
    prob_graceful: 0.3,
    prob_crash: 0.5,
    prob_wipe: 0.2,
    recovery_delay_ms: Some(1000..10000),
    grace_period_ms: Some(2000..5000),
    interval_ms: None,
    scope: AttritionScope::PerProcess,
}
```

**`prob_graceful`, `prob_crash`, `prob_wipe`** are weights, not probabilities. They need not sum to 1.0. The injector normalizes them and draws a kind. `prob_wipe: 0.0` disables wipes. All three at zero is the never-reboot regime.

**`recovery_delay_ms`** is the range a dead process stays dead, drawn per reboot. `None` means `1000..10000`.

**`grace_period_ms`** is the range a graceful shutdown may take, drawn per reboot. `None` means `2000..5000`.

**`interval_ms`** is the range the injector waits between two rounds, drawn per round. `None` means `1000..5000`. A short range keeps the cluster in constant churn; a long one leaves quiet spells.

**`scope`** is the failure domain a reboot targets. `PerProcess` kills one process. `PerMachine`, `PerZone` and `PerDatacenter` kill every collocated process together and need a `.cluster()` topology.

What is missing is a count of how many processes may die. Attrition does not decide who may go down. The [fault engine](33-aimed-faults.md) does. Victims are drawn only from live processes, and a reboot aimed at a dead process is skipped, so one outage never schedules two restarts.

## Using Attrition

```rust
use std::time::Duration;
use moonpool_sim::{Attrition, AttritionScope, Chaos, ChaosMode, GroupFaults, Keep, SimulationBuilder};

SimulationBuilder::new()
    .processes(3, || Box::new(MyProcess::new()))
    // Three replicas that must keep a majority: one may be down or empty.
    .faults(GroupFaults::Static(Keep::Majority))
    .enable_chaos([Chaos::Attrition {
        config: Attrition {
            prob_graceful: 0.3,
            prob_crash: 0.5,
            prob_wipe: 0.2,
            recovery_delay_ms: None,
            grace_period_ms: None,
            interval_ms: None,
            scope: AttritionScope::PerProcess,
        },
        mode: ChaosMode::Random,
    }])
    .chaos_duration(Duration::from_secs(60))
    .workload(MyWorkload::new())
    .run()?;
```

`chaos_duration` is required. `run()` returns `SimulationError::InvalidConfiguration` for a builder that registers attrition without it, instead of dropping the injector unrun. It also refuses a correlated scope when no group has a `.cluster()` topology: that regime would leave the seed green while no reboot happens. When the window closes, no new reboot is scheduled. A reboot already decided still completes: its restart is a scheduled event, so no victim is stranded down into the recovery tail. The tail is where the rebooted process rejoins and the cluster reconverges, so give the workload enough time there.

## Random or Swarm

`ChaosMode::Random` runs the regime as written on every seed. `ChaosMode::Swarm` draws the **regime** per seed, in seven draws on the simulation stream:

1. Every weight becomes 0 on half the seeds. That is the never-reboot regime, which finds the slow leaks and timer bugs that constant restarting hides.
2. Each reboot kind is masked off on half the seeds. One kind left is a single-mode regime, such as always-crash or graceful-only.
3. The recovery-delay range is scaled to between 50% and 200% of the configured one.
4. With `.cluster()`, the scope is drawn among `PerProcess` and the correlated scopes whose domains all hold processes. A flat `.processes()` campaign keeps its scope.
5. The interval between rounds is scaled to between 25% and 200% of the configured one, so some seeds strike four times as often.

The injector still makes its usual draws per reboot for kind, delay and victim. The regime costs a fixed footprint at a fixed position, so it replays with the seed. Regimes are drawn in registration order after the stream is reseeded. [Swarm Testing](28-swarm-testing.md) explains why the never-reboot seed is as valuable as the crash-heavy one.

## Who May Go Down: the Fault Engine

Attrition draws a kind, then the fault engine chooses the victim from what the rule allows. The engine knows what each process group holds, because the harness set it with `.faults(..)` and the code declared it with `shard!`. Its one rule: after the fault, every shard still keeps the copies its `Keep` needs. [Shards and the Fault Engine](33-aimed-faults.md) has the full model.

Each round of a `PerProcess` regime goes like this:

1. Draw a kind from the regime's weights.
2. For each live process, find the strongest kind, from the drawn one down, that the rule allows there. A wipe falls back to a crash, a crash to a kill that keeps the page cache. A graceful reboot and a kill that keeps the page cache lose nothing, so they need only a group that takes reboots and a machine that is up.
3. Draw one process by weight. A process that takes the drawn kind itself weighs four times more, so a wipe finds a target whenever one exists. A process that holds a shard in a move weighs more. A process that already has a lost copy weighs more: faults pile up there for free.

So a round is never lost to a refusal. A process whose group leaves out `Kind::Reboot` (`.only(&[..])`) takes no attrition reboot at all.

Each seed also draws its own pressure, with no setting:

- **Edge rounds.** A share of the rounds (0, 30, 60 or 90 percent) aims at the limit. Such a round takes the regime's strongest kind (a wipe, when the regime has wipes), and a fault that costs a shard a copy weighs more, most of all one that leaves a shard with no room. So some seeds spend much of the run at the limit, and some never go there.
- **Quorum rounds.** In a `PerProcess` regime, a share of the rounds (0, 5, 15 or 30 percent) takes one shard's quorum down by reboots: it reboots all but `needs - 1` of the machines of one set that are up, each with a kind drawn from the regime's weights (a graceful-only regime stays graceful). A reboot is a pause, not a loss, so the rule allows it while no copy holds unsynced writes. A crash the rule refuses keeps the page cache.
- **Strikes during recovery.** In a `PerProcess` regime, a share of the process rounds (0, 10, 30 or 60 percent) strikes its victim again 0 to 500 ms after it restarts (plus up to 10 ms of polling), while it replays its state or joins its peers again: a crash during recovery is a classic source of bugs. The injector waits for the restart in steps of 10 ms, and the fault engine judges the second strike like any round, at the strongest kind the rule allows. The next interval starts after the strike, so on such seeds rounds come less often. The injector stops waiting when the victim leaves the run or stays down past the regime's longest grace and recovery (another injector holds it down).

This is why the old dead-process budget is gone. A wiped process is dead only during its recovery delay. It then restarts, alive but empty, long before the system has rebuilt what it lost. A budget that counts dead processes lets two wipes a few seconds apart erase two of three replicas. A Paxos deployment with three matchmakers lost two of them that way, 6 s apart. The engine counts the empty copy as lost until the code adds that machine back in a `shard!` call (one that follows a call without it), so it chooses the second wipe elsewhere, or a crash.

The engine itself draws nothing: the regime gives the draws. A reboot hint from the code (see [hint!](29-hints.md)) goes to the seed's first regime, and the hinting process takes the strongest kind, from the drawn one down, that the rule allows there.

## One Regime per Entry

Every `Chaos::Attrition` entry adds one independent injector, and each injector draws over every live server process. Two entries are two drizzles of failure side by side, for example a slow graceful regime and a fast crash regime:

```rust
.enable_chaos([
    Chaos::Attrition {
        // Rolling deployments, regime swarmed per seed.
        config: Attrition { prob_graceful: 1.0, prob_crash: 0.0, prob_wipe: 0.0, ..base.clone() },
        mode: ChaosMode::Swarm,
    },
    Chaos::Attrition {
        // Kernel panics and lost disks.
        config: Attrition { prob_graceful: 0.0, prob_crash: 0.7, prob_wipe: 0.3, ..base },
        mode: ChaosMode::Random,
    },
])
```

To keep a role safe, tell the engine what that role holds instead of filtering victims. A group of spares stays `GroupFaults::Random` and takes any fault. A consensus tier takes `GroupFaults::Static(Keep::Majority)`. A group that must never lose its disk takes `.only(&[Kind::Reboot])`.

## Failure Domains: Correlated Reboots

A per-process regime kills one process at a time. Real outages are rarely random and rarely one node at a time. A host reboots and every process pinned to it dies together. These are **correlated failures**, and they break quorum logic because the nodes that die were never independent.

Flat IPs cannot express this, so moonpool uses FoundationDB's hierarchy: datacenter, zone, machine, process. You describe it with `.cluster()` and a `LocalityConfig`, which [Process Groups, Tags and Topology](27-process-groups.md) covers. With a topology in place, `scope` earns its keep:

```rust
.enable_chaos([Chaos::Attrition {
    config: Attrition {
        scope: AttritionScope::PerMachine,
        ..base
    },
    mode: ChaosMode::Random,
}])
```

`PerMachine` picks a machine and reboots **every process on it in the same instant**, as a host kernel panic would. `PerZone` does the same one level up, and `PerDatacenter` takes a region. The fault engine judges each process of the domain, one after the other, and applies each admitted fault before it judges the next. So a machine that holds two copies of one shard is judged as two losses. A `PerMachine`, `PerZone` or `PerDatacenter` round draws the domain first. Each process of the domain then takes the strongest kind, from the drawn one down, that the rule allows there: a wipe, else a crash, else a kill that keeps the page cache. A domain with no live process is never drawn.

A machine reboot and a rack power loss look alike but differ in one way: attrition asks the engine, so the declared shards always keep their copies. A fault that takes a **whole group** at once is `Chaos::Outage`, in [Correlated Outages and Self-Crashes](30-outages.md). A scripted sequence ("crash node X, wait for the workload, bring X back") is a custom injector, in [Custom Fault Injectors](31-custom-faults.md).

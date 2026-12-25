# Chaos in Moonpool

<!-- toc -->

## Make Rare Bugs Common

Real distributed systems fail in ways that are individually rare and collectively certain. A partition happens once a month. A disk tears a write once a year. A process dies during recovery once in a thousand deployments. Multiply enough small probabilities across enough nodes and enough time, and the question is not **if** but **when**.

The principle behind chaos in moonpool is simple: **amplify failure probabilities so that rare bugs become common**. A monthly partition happens every few seconds in simulation. A yearly torn write happens every hundred writes. A crash at the worst possible moment happens on the seed that chose that moment.

This is not reckless. Because every fault is drawn from the seed, the bug found at high probability is the same bug that would appear at low probability in production, found a thousand times faster, with a replay attached.

## Two Sides of a Fault

Faults enter the simulation from two sides, and the split matters.

The **environment** side is the builder. `SimulationBuilder::enable_chaos` takes a list of `Chaos` surfaces. The runner samples each one per seed, runs it during the chaos window, and switches it off when the window closes. The code under test never knows a surface exists.

The **code** side is the shipped program. `buggify!` makes a rare-but-legal decision of the code's own (a tiny batch, a skipped resend). `hint!` names a moment where an environmental fault would be interesting (a batch is durable but not yet sent), and the simulator decides whether to strike. Both are no-ops in production, so the code that ships is the code that runs under chaos.

## Every Chaos Surface

`enable_chaos` accepts any mix of these variants. Each one is sampled by a `ChaosMode` where it has one.

| Variant | What it does | Chapter |
|---------|--------------|---------|
| `Chaos::Network(mode)` | Clogs, partitions, bit flips, random closes, connect failures, clock drift, buggified delays, slow pairs, black holes, at the TCP connection level. Datagrams that are lost, doubled or out of order, on UDP sockets. | [Network Faults](10-network-faults.md) |
| `Chaos::Storage(mode)` | Corruption, EIO, misdirected and phantom writes, sync failures, short transfers, lost directory entries, crash damage, stalls and throttles, disk failure. | [Storage Faults](11-storage-faults.md), [Shards and the Fault Engine](33-aimed-faults.md) |
| `Chaos::Attrition { config, mode }` | Reboots processes one at a time (or one failure domain at a time). The fault engine judges each reboot against the shards each group protects. One injector per entry. | [Attrition](09-attrition.md) |
| `Chaos::Outage { config, mode }` | A correlated outage: every process of the named groups loses power in the same tick, and each comes back on its own delay. At most once per run. | [Correlated Outages](30-outages.md) |
| `Chaos::BuggifyKnobs` | A modifier. On surfaces already enabled, some seeds push a knob to an extreme (a disk at 100 IOPS, 1% of sends corrupted). Never switches a surface on by itself. | [Buggify](08-buggify.md#spiking-config-knobs) |
| `Chaos::Cpu(mode)` | The CPU model: every poll of a process task costs CPU time on the process's one core, so a busy machine answers late. | [CPU Time and Gray Failures](26-cpu-and-gray-failure.md) |
| `Chaos::Clocks(mode)` | Per-process clocks: each boot starts its `now()` near zero, and each machine's clock runs fast or slow, sleeps included. Each machine's `wall_clock()` is off and is stepped forward and back during the chaos window. Workloads keep world time. | [Provider Traits](../part2-foundations/07-provider-traits.md) |
| `Chaos::GrayFailure { config, mode }` | One or more machines stay alive and slow for a long window: CPU, disk or network multiplied by a factor. At most `max_slow` at once. | [CPU Time and Gray Failures](26-cpu-and-gray-failure.md) |

Two surfaces are not in the list because they are not sampled per seed. Custom fault injectors are registered with `fault_factory` and script whatever they want through `FaultContext`, see [Custom Fault Injectors](31-custom-faults.md). The fault engine judges every storage fault against the shards' rules, see [Shards and the Fault Engine](33-aimed-faults.md).

No surface decides who may go down. The **fault engine** does: each process group says what it must keep with `.faults(..)` and `.only(..)`, the code declares its data with `shard!`, and every reboot, wipe and storage fault is judged against that one rule. Network faults are not judged.

```rust
use moonpool_sim::{Attrition, AttritionScope, Chaos, ChaosMode, GroupFaults, Keep, SimulationBuilder};

SimulationBuilder::new()
    .processes(3, || Box::new(MyProcess))
    .faults(GroupFaults::Static(Keep::Majority))
    .workload(MyWorkload)
    .enable_chaos([
        Chaos::Network(ChaosMode::Swarm),
        Chaos::Storage(ChaosMode::Swarm),
        Chaos::Attrition {
            config: Attrition {
                prob_graceful: 0.3,
                prob_crash: 0.5,
                prob_wipe: 0.2,
                recovery_delay_ms: None,
                grace_period_ms: None,
                interval_ms: None,
                scope: AttritionScope::PerProcess,
            },
            mode: ChaosMode::Swarm,
        },
        Chaos::BuggifyKnobs,
    ])
    .chaos_duration(Duration::from_secs(30))
    .run()?;
```

A surface absent from the list stays off. Its configuration is the default: low latency, no faults.

## ChaosMode: Random or Swarm

Every sampled surface takes one of two modes.

**`ChaosMode::Random`** turns on the whole surface and draws its intensities per seed. Every network family is a little bit on, on every seed. For attrition and outages, `Random` runs the configured regime as written.

**`ChaosMode::Swarm`** turns on a random **subset** of the surface's fault families per seed and fully disables the rest. One seed is clog-only. Another is partition plus bit flip. Another is the all-off baseline. For attrition, `Swarm` draws the reboot regime itself, including the never-reboot regime. For outages, `Swarm` drops the outage on half the seeds.

Swarm is the mode we recommend. [Swarm Testing: Masks and Budgets](28-swarm-testing.md) explains why, lists every mask and budget, and shows how one workload under swarm covers more than many workloads without it.

## The Chaos Window

Every surface runs inside the window `chaos_duration` sets. The builder refuses a campaign that registers attrition, an outage, a gray failure or a `fault_factory` without one: `run()` returns `SimulationError::InvalidConfiguration` instead of never running the injector.

The window closes at its exact time, also when the run has no event near it. The runner then ends chaos in one step:

1. It cancels `FaultContext::chaos_shutdown`, so injector loops wind down.
2. It calls `SimWorld::enter_recovery_mode`, which turns off every configuration-driven network, storage and block-device fault family and heals the partitions it holds.
3. It calls `moonpool_buggify::buggify_enter_recovery`, so disruptive buggify sites and every `hint!` fall silent.

The cutoff bounds **fault generation**, nothing else. Corrupted sectors stay corrupted. Lost writes stay lost. A process already killed restarts on its own schedule. The cluster is not healthy at the cutoff. The environment has stopped making it worse, and recovering is now the system's job. The quiet tail between the cutoff and workload completion is where a rebooted process rejoins and a cluster reconverges. Give the workload enough simulated time there, then assert on convergence.

### Chaos for the Whole Run

A fixed window has a weakness: the workload's operations and the faults meet only while both happen to run. If the window is short, most operations run in the quiet tail and never meet a fault. `chaos_until_run_ends()` uses FoundationDB's test shape instead. The fault surfaces run for the whole run phase, beside the client workload, and the checks run on a quiet, live cluster:

```rust
SimulationBuilder::new()
    .enable_chaos([Chaos::Network(ChaosMode::Swarm)])
    .chaos_duration(Duration::from_secs(300)) // the cap
    .chaos_until_run_ends()
```

In this mode:

- Chaos ends when the last workload's `run()` returns, or at `chaos_duration`, which is now a cap. The run's length is the workload's choice: it can draw one per seed.
- A `run()` that returns early does not shut its siblings down.
- `check()` runs on the **live** processes after the cutoff. It is the quiet tail: there the system recovers, and the workload reads its final state back and judges convergence. Killed processes come back on their usual schedule, and no new fault starts.
- Fault injectors keep running until `check()` ends, with their `chaos_shutdown` cancelled. The processes are aborted only after `check()`.
- `chaos_duration` is also the reference length of a gray failure's window. Set it near the longest run the workload draws.

`moonpool_sim::chaos_ended_at()` gives the cutoff time (and `in_chaos()` whether it passed), so code that times a step from the cutoff can find it.

### Several Windows per Run

One window tests a fault and the recovery from it. It does not test that the recovery leaves the system ready for the next fault: a heal that leaves a node half-joined, or a rule that holds only once. `chaos_rounds(rounds, quiet_gap)` runs several windows in one run, with a quiet gap after each window but the last:

```rust
SimulationBuilder::new()
    .enable_chaos([Chaos::Network(ChaosMode::Swarm), Chaos::Storage(ChaosMode::Swarm)])
    .chaos_duration(Duration::from_secs(30)) // the length of each window
    .chaos_rounds(1..=3, Duration::from_secs(60)..=Duration::from_secs(120))
```

- Each seed draws how many windows it runs, in `rounds`, and the length of each gap, in `quiet_gap`. The draws come after every other surface's, and only with this option, so opting in shifts no other sample. The workload never steers the windows.
- Every window is a whole chaos phase of `chaos_duration`: the seed's network and storage families, and a fresh copy of every injector (attrition, outages, gray failures, pauses, the clock model, each `fault_factory`), started at the window's start. A seed that draws one window runs as before, and each later window is as strong as the first.
- A gap stops every fault source, as the cutoff does, and keeps the world's fault configuration. At the end of each gap the fault engine asserts that every shard is back within its rule, as after the last quiet tail. So pick gaps as long as the system needs to heal. One case waits: a shard that the code declared just before, and that is below its rule only because new copies hold no record yet. The next window then starts when the records are there, or after one more gap of the same length, and the assertion runs at that moment. Then the next window starts every source again. A disk size limit comes back only from that window's injector, and an injector still running from an earlier window is aborted.
- `in_chaos()` and `chaos_ended_at()` follow the windows, and `chaos_window()` gives the index of the current one, from 0.
- `chaos_duration` is required, and `chaos_until_run_ends()` is refused with it: that chaos phase has no fixed length to repeat.

## Determinism Is Not Negotiable

Every chaos decision is a draw on the one simulation stream. The same seed produces the same faults in the same order at the same times. So:

- A failing seed is a permanent, reproducible bug report.
- You debug a failure by replaying it with tracing turned up.
- Fixing a bug and re-running the seed verifies the fix.
- Different seeds explore different fault combinations on their own.

The draw order is a contract. The process counts and the network and storage profiles are drawn first, from a configuration stream that the runner derives from the seed. Then the world reseeds the stream with the seed itself for the run, so no run draw repeats a configuration draw: the process count of a group does not decide the operation mask or the attrition regime. The operation-alphabet mask comes next, then attrition regimes in registration order, then outages, then the CPU model and gray failures. Moving one draw shifts every seed, which is why the runner pins the order and why a surface you leave off costs no draw. The [Fault Reference](../appendix/04-fault-reference.md) lists every family, its default rate and its mask bit.

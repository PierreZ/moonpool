# Running and Observing

<!-- toc -->

You have a Process, a Workload and a builder. Now we run the campaign, read the report, and learn what stops a run.

## Two Ways to Run

A simulation is ordinary Rust that calls `SimulationBuilder::run()`. There is no runtime to build: `run()` drives each seed on a fresh [deterministic executor](../part2-foundations/11-executor.md) on one OS thread. A bare `tokio::spawn` inside it panics, because there is no tokio runtime.

**As a test.** Put the builder in a `#[test]` and run it with nextest:

```bash
nix develop --command cargo nextest run -p moonpool-sim process_groups --nocapture
```

Fast, coverage-blind, and the way every integration test under `crates/moonpool-sim/tests/` runs.

**As a binary.** The examples in `crates/moonpool-sim-examples/src/bin/sim/` are the pattern. xtask builds them with sancov instrumentation and runs them:

```bash
cargo xtask sim list            # every simulation binary
cargo xtask sim run maze        # binaries whose name matches
cargo xtask sim run-all         # all of them
```

A binary's `main` gives its campaigns to `campaign::main`:

```rust
use std::process::ExitCode;
use moonpool_sim::campaign::{self, Run};

fn main() -> ExitCode {
    campaign::main([Run::new("kv", || {
        SimulationBuilder::new()
            .processes(3, || Box::new(KvServer))
            .workload_factory(|| Box::new(KvWorkload::new(200)))
            .enable_chaos([Chaos::Network(ChaosMode::Swarm)])
            .set_iterations(100)
    })
    .must_reach(["kv: set failed under chaos"])
    .canary(8)])
}
```

A `Run` is one campaign: a name, a closure that builds the simulation, and what the campaign must show. A binary can hold several.

- `.must_reach(messages)` fails the run when one of these assertions was never reached. Use it for an assertion that the simulator or a library owns, because one that nobody reached is absent from the report.
- `.check(|report| ..)` adds a judge of the whole report, such as a floor on the share of seeds that reach a state.
- `.verdict(|report| ..)` replaces the default judge, `report.exit_code()`. It is for a campaign that must find a planted bug.
- `.canary(n)` runs `n` seeds twice after the campaign ([Checking Determinism](#checking-determinism)).

Every run is run and judged, also after a red one. `campaign::main` installs a stdout log at the `WARN` level, unless the binary installed a `tracing` subscriber first (`init_sim_tracing(Level::DEBUG)`). There is no `RUST_LOG` plumbing. [Running Simulation Binaries with xtask](../appendix/08-xtask.md) covers registering a new binary.

### The Flags of a Simulation Binary

The builder gives the defaults, and the command line changes them:

| Flag | Effect |
|------|--------|
| `--run <name>` | Run this one alone. May be repeated. An unknown name is refused. |
| `--seed <seed>` | Replay this seed. May be repeated. Its coverage is not judged. |
| `--seeds <count>` | The seeds of each run. |
| `--base-seed <seed>` | The seed that the seeds derive from. |
| `--jobs <count>` | The threads. By default one per core, and one for a campaign that needs one thread. |
| `--canary <count>` | The seeds that run twice after each run, 0 for none. With `--seed`, 1 runs the replayed seeds twice. |
| `--budget <seconds>` | Stop each run after this long. |
| `--report-json <path>` | Write the verdict of each run, and how many seeds reached each assertion site, to this file. |

With xtask, the flags come after `--`: `cargo xtask sim run journal -- --run honest --seeds 5000`.

For each failing seed, the binary prints the command that replays it:

```text
ERROR: kv: 1 seeds failed, 1 assertion violations, 0 dropped assertion allocations
  Replay: cargo run -p my-crate --bin sim-kv -- --run kv --seed 7891
ERROR: 1 of 2 campaigns failed: kv
```

## Seeds on Every Core

A seed uses one thread, so a campaign started with `run()` uses one core. `campaign::run(jobs, build)` runs the same campaign on `jobs` threads and returns one report for all the seeds. `campaign::cores()` is the number of threads the machine runs at once:

```rust
let report = campaign::run(campaign::cores(), || {
    SimulationBuilder::new()
        .processes(3, || Box::new(KvServer))
        .workload_factory(|| Box::new(KvWorkload::new(200)))
        .set_iterations(1_000)
})
.expect("simulation configuration is valid");
```

It takes a closure, not a builder, because each thread builds its own. The closure must describe the same campaign each time. With the same `base_seed`, the seeds, their verdicts and the assertion counts do not depend on the job count, and the report lists the seeds in the same order. Only the wall times differ, and the log lines of the threads mix. The report then has one more line, `Elapsed`, because the total of **Wall Time** adds the time of every thread.

A campaign where a seed depends on the seeds before it needs one job. With more, `campaign::run` returns `InvalidConfiguration` for `until_coverage_stable` (the default, so call `set_iterations`), `enable_exploration`, `corpus_file`, and a `workload` instance (use `workload_factory`).

Code under test that keeps state in a `static` shares it between the threads. That state already survived from one seed to the next, and it breaks the replay of a seed on one thread too: keep the state in the process or the workload.

## Reading the Report

`report.eprint()` prints to stderr, coloured when stderr is a terminal and `NO_COLOR` is unset. `format!("{report}")` is the same text without colour. A healthy campaign looks like this:

```text
━━━ Simulation Report ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
  100 iterations   100 passed   0 failed   ✓ 100.0%

  Wall Time    12ms avg        1.20s total
  Sim Time     45.23s avg
  Events       8,432 avg

━━━ Assertions (4) ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
  ✓  always       "kv: read matches the model"   12,847 pass  0 fail
  ✓  always       "kv: model never holds more..." 100 pass  0 fail
  ✓  sometimes    "kv: set failed under chaos"   412 / 6,514  (6.3%)
  ✓  sometimes    "kv: set succeeded"            6,102 / 6,514  (93.7%)
```

The lines that matter:

- **✓ 100.0%**: no seed returned an error, panicked or deadlocked.
- **0 fail** on an `always` row: no invariant violation.
- **✓** on a `sometimes` row: the path fired at least once. A **○** marks one that never did.

Four more sections appear when there is something to show. **Violations** lists every failed always-assertion. **Coverage Gaps** lists every sometimes or reachable assertion that never fired. **Saturated** or **Saturation FAILED** explains how an `UntilCoverageStable` run stopped. **Seeds** lists each seed with its wall time, sim time and event count, failing seeds in red.

## What Success Means

A campaign succeeds when two conditions hold at once:

1. **No always-assertion violated.** Every `assert_always!` passed on every evaluation, on every seed.
2. **Every sometimes-assertion fired.** Every `assert_sometimes!` and `assert_reachable!` was true at least once across the campaign.

Both matter. A run that never violates an invariant but never reaches an error path is not testing enough. A run that reaches every path but tolerates wrong answers is not checking enough.

`report.is_failure()` covers the first condition and more: it is true when `seeds_failing` is non-empty, when `assertion_violations` is non-empty, or when `dropped_assertion_allocations` is above zero, which means the assertion table overflowed and some evaluations were never counted. Coverage is deliberately not part of it. `report.exit_code()` adds the coverage checks: it is 1 also when `coverage_violations` is non-empty or `convergence_timeout` is set.

## When Things Fail

```text
━━━ Simulation Report ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
  100 iterations   98 passed   2 failed   ✗ 98.0%
  Base seed    1730000000 (replay the run with .base_seed(1730000000))

  Wall Time    12ms avg        1.20s total
  Sim Time     45.23s avg
  Events       8,432 avg

  Faulty seeds: [7891, 42033]
  Seed 7891: an always assertion was violated: 'kv: read matches the model'
    First violation at 12.400s: kv: read matches the model
    Regimes: attrition(crash); network: partition, random_close; storage: corruption
    Faults: partition_created x3, process_force_kill x1
    Last faults before it:
      11.200s partition_created from=10.0.1.1 to=10.0.1.2
      12.100s process_force_kill ip=10.0.1.2 cause=crash
  Replay: .set_debug_seeds(vec![7891])
  Seed 42033: an always assertion was violated: 'kv: read matches the model'
  Replay: .set_debug_seeds(vec![42033])

━━━ Assertions (4) ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
  ✗  always       "kv: read matches the model"   12,800 pass  47 fail
  ...

━━━ Violations ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
  ✗  assert_always!('kv: read matches the model') failed 47 times out of 12,847
```

The report says which seeds failed and why (`report.failure_causes`: the error of a workload's `run()` or `check()`, a panic, a stall guard, a settle timeout, each violated always-assertion by its message; `report.seed_violations` lists those messages for each seed), which assertion broke, and how rare it was. Under each failing seed it tells the seed's fault story (`report.failed_seeds`, one `FailedSeedReport` per seed): when the first always-assertion broke and its message (`first_violation`), the chaos regimes the seed ran under (`regimes`: attrition, outage, CPU, gray failure, clocks, pause, custom injectors, and the network and storage families after swarm), how many faults of each kind struck (`fault_counts`, or "Faults: none struck"; a repair, such as a restart or a healed partition, is not counted), and the last eight faults and repairs at or before the violation (`last_faults`). A red seed then says at once whether a fault was near it, and which. An assertion written with a detail block also printed `[ASSERTION FAILED] kv: read matches the model (seed=7891) | key=k3 server=10.0.1.2` on stderr the moment it failed, which is why the workload chapter attached the key and the server. [Debugging a Failing Seed](./20-debugging.md) takes it from here: pin seed 7891 with `set_debug_seeds(vec![7891])` and `set_iterations(1)`, raise the trace level, read backwards from the first violation.

A green campaign must also show that its faults fired. The **Faults** section counts, over the root seeds, how many seeds each fault kind struck in and how often (`report.fault_census`, a `FaultTally { seeds, total }` per kind), and flags each family that some seed had on and that never struck (`report.families_never_struck`). A fault the harness asked for (a `FaultContext` or `SimWorld` injection) is counted apart, as `scripted <kind>`: it is no strike of the random family.

```text
━━━ Faults (3) ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
  partition_created           98 seeds  412 total
  storage_write_fault(eio)    41 seeds  57 total
  random_close                12 seeds  12 total
  ○  never struck: storage: phantom_write (on in 37 seeds)
```

A family that never struck is not a failure: a low rate and a short run can miss it. It is a sign that the campaign does not test what its configuration says, so raise the rate, the run length or the seed count until it strikes.

## Stop Conditions

How long should a campaign run? Any fixed count is wrong: too small misses bugs, too large burns time. The right answer is to **stop on a signal, not a count**.

**`UntilCoverageStable { plateau_seeds, max_iterations }`** is the default. It stops when every observed sometimes, numeric-sometimes and reachable assertion has fired **and** coverage has not grown for `plateau_seeds` consecutive seeds. Under `cargo xtask sim run` the binary is sancov-instrumented, so the signal is **real code coverage**, the count of distinct edges exercised. Under `cargo nextest run` there is no instrumentation and it falls back to **assertion coverage**, the set of coverage messages that fired. The **Saturated** section names which signal it used. A campaign with no coverage assertion stops on the plateau alone and logs a warning. `max_iterations` is a safety cap: hitting it sets `report.convergence_timeout = true` and prints **Saturation FAILED**, so CI can fail loudly instead of treating "we ran out of seeds" as success. `report.exit_code()` is 1 on a failing seed, a violation, a coverage gap or an unsaturated sweep. No fork happens unless `enable_exploration` is set.

**`FixedCount(n)`** runs exactly `n` seeds. Use it to replay, and when a budget must be predictable.

## Stall Detection

A seed must end. Four deterministic guards make sure it does, each a pure function of the simulated schedule, so a replay hits the same guard at the same step. A guard that requests a shutdown **fails the seed**, also when the workloads then obey `ctx.shutdown()` and return `Ok`: the shutdown only lets the seed end. The seed is in `seeds_failing` and in `seeds_stalled`, and its result is `SimulationError::Stall`.

- **No progress.** More than three consecutive loop passes with an empty event queue and no workload finished trigger a shutdown request. The same count again after the request declares a deadlock.
- **Same-time loop.** 100,000 consecutive events at one logical time, such as a re-armed zero-duration sleep, trigger a shutdown request, then a deadlock.
- **Run-time budget.** Simulated time past `run_time_budget` (one simulated hour by default) with workloads still running triggers a shutdown request. Another full budget past that declares a deadlock. This catches a detached task that re-arms a timer every tick while the workload waits on it, which the first guard cannot see. Setup and check phases use the same guard.
- **Settle timeout.** The run phase ends at the step where the last workload returns; no later event runs before the processes stop. Then the processes are aborted and the orchestrator drains the queue without yielding. It first drops the pending process events (scheduled restarts, grace-period kills), because no process is left for them. It stops when only partition heals with no bytes held remain. One million settle steps with events still pending fails the seed with `SimulationError::SettleTimeout`, which surfaces leaked timers and unclosed connections. The limit counts events, not simulated time, so a far restart or heal does not fail a healthy seed.

A deadlocked seed loses its workload tasks. When every workload comes from a factory (`workload_factory`, `workloads`), the next seed builds new ones, so the campaign goes on and the deadlocked seed counts as failed. When a workload was given as an instance (`workload`), the instance is lost and the deadlocked seed stops the whole campaign. In both cases the report carries everything the seeds gathered, with the deadlocked seed in `seeds_failing` and `convergence_timeout` left false.

The same rule applies to a workload task that panics or is cancelled before it returns its `Box<dyn Workload>`: with instance workloads it stops the run, because reusing the survivors would hand one workload another's identity. An ordinary `Err` from a workload keeps the instance and fails only that seed. A process that panics fails its seed as well.

## Checking Determinism

`check_determinism()` runs every seed twice and compares a fingerprint after every draw on the simulation stream. The fingerprint mixes in the logical clock and a hash of the processed events, the executor picks and the captured trace events. The replay is a full run, judged like one. Any uncontrolled difference, a `HashMap` iterated in random order, a wall-clock read, a static that survives a run, fails the seed with the always-assertion `"determinism canary: replay matched the recorded draw sequence"` and names the first diverging draw. It doubles the cost and needs factory workloads. Turn it on when a seed stops reproducing, and [Reproducing with FixedCount](./21-reproducing.md#when-the-bug-disappears) shows how to bisect from there.

## Exit Codes

`campaign::main` returns 0 when every run passed, 1 when one did not, and 2 for a wrong command line or a refused configuration.

A `main` of your own that calls `run()` ends with `report.eprint()` and `std::process::exit(report.exit_code())`. The code is 1 on a failing seed, a violation, a dropped assertion slot, a coverage gap or an unsaturated sweep. Gating on `seeds_failing` alone lets a run with partial assertion accounting pass, and a sweep that ran out of seeds before saturation.

## The Feedback Loop

Write a workload, run it, find a bug, fix the bug, add an assertion so it stays fixed, run again. The assertion table is the scoreboard. Every row ✓ with high counts means the test is thorough and the system is correct. A ○ means a path the chaos is not reaching. A ✗ means a real bug.

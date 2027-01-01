# Moonpool

Deterministic simulation testing for distributed systems in Rust.

We write the system once against provider traits. In tests, the simulator
runs it on logical time, one seeded random stream and a simulated network
and disk, and injects faults. In production, the same code runs on Tokio.
One seed gives one exact execution, so every failure replays bit for bit.

Moonpool follows [FoundationDB's simulation testing](https://apple.github.io/foundationdb/testing.html),
with assertion and exploration ideas from [Antithesis](https://antithesis.com/).

> **Note:** Moonpool is under active development. It is used to find real bugs in distributed systems, and its API still changes between releases.

## Same code in production and simulation

Shipped code is never wrapped in a simulation variant. There is no `SimDisk`,
no `SimMachine` and no test-only hook in the product.

- Code depends on provider traits, usually through one `Providers` bundle:
  `TokioProviders` in production, `SimProviders` in tests.
- Code names interesting moments with `hint!("label").await`. In production
  it is a no-op. In simulation the simulator decides whether to strike there,
  for example by rebooting the process.
- Code forces its own rare branches with `buggify!`, `buggify_with_prob!`
  and `buggify_named!`. They are inert outside a simulation.

## Quick start

A server process accepts connections. A client workload connects to it
under swarm network chaos. Ten seeds run in milliseconds of wall time. The
same code is the crate-level doc test of `moonpool`, so it compiles against
the current API. moonpool needs Rust 1.98 or later. Add the dependencies to
`Cargo.toml` and save the code as `tests/server.rs`.

```toml
[dev-dependencies]
moonpool = "0.9"
async-trait = "0.1"
```

```rust
use std::time::Duration;

use async_trait::async_trait;
use moonpool::prelude::*;
use moonpool::{Chaos, ChaosMode, SimulationResult, assert_always, assert_sometimes};

/// The system under test. A fresh instance boots on every (re)start.
struct Server;

#[async_trait]
impl Process for Server {
    fn name(&self) -> &str {
        "server"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let listener = ctx.network().bind(ctx.my_ip()).await?;
        loop {
            // The deterministic select!: the branch order comes from the seed.
            moonpool::select! {
                accepted = listener.accept() => drop(accepted),
                () = ctx.shutdown().cancelled() => return Ok(()),
            }
        }
    }
}

/// The test driver. It survives server reboots and judges the run.
struct Client;

#[async_trait]
impl Workload for Client {
    fn name(&self) -> &str {
        "client"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let servers = ctx.topology().all_process_ips().to_vec();
        assert_always!(servers.len() == 1, "one server process per seed");
        for _ in 0..20 {
            // Bound every step with simulated time, so no fault wedges the client.
            let attempt = ctx
                .time()
                .timeout(Duration::from_millis(500), ctx.network().connect(&servers[0]))
                .await;
            assert_sometimes!(matches!(attempt, Ok(Ok(_))), "client connects");
            let _ = ctx.time().sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }
}

#[test]
fn server_accepts_under_chaos() -> Result<(), moonpool::SimulationError> {
    let report = SimulationBuilder::new()
        .processes(1, || Box::new(Server))
        .workload(Client)
        .enable_chaos([Chaos::Network(ChaosMode::Swarm)])
        .set_iterations(10)
        .run()?;
    assert_eq!(report.failed_runs, 0);
    Ok(())
}
```

[`crates/moonpool/examples/retrying_worker.rs`](crates/moonpool/examples/retrying_worker.rs)
shows the other half: one function that runs on `TokioProviders` in `main`
and under the simulator in its own `#[test]`.

## Feature tour

### Providers (`moonpool-core`)

- Six provider traits: `TimeProvider`, `TaskProvider`, `NetworkProvider`,
  `RandomProvider`, `StorageProvider` and `SystemProvider`, bundled by
  `Providers`.
- `TokioProviders` for production, behind the `tokio-providers` feature.
  `SimProviders` for simulation. `SimulationBuilder::with_providers` swaps
  in your own providers.
- Local (non-`Send`) forms of the traits for thread-per-core runtimes:
  `LocalStorageProvider`, `LocalNetworkProvider`,
  `LocalDatagramProvider`, `LocalUnixSocketProvider`,
  `LocalTimeProvider`, `LocalTaskProvider`, the `LocalProviders` bundle, and `ThreadProviders`
  (a local bundle with a local task slot). Tokio and the simulator
  implement them too, so local code runs under simulation.
- A compio backend (features `compio-*`, off by default): io_uring storage
  (direct I/O and atomic appends on Linux; a direct write runs on a thread, so
  that a killed process keeps its locks until it ends) and networking for thread-per-core
  code, bundled by `CompioProviders`.
- `Resolver` for `host:port` lookups, outside the bundle: `TokioResolver` or
  `CompioResolver` in production, `ScriptedResolver` in simulation.
- `SystemProvider` reads cumulative CPU and disk counters (`getrusage`,
  `/proc/stat`, `/proc/diskstats`) and the memory of the process and the
  machine. The simulator keeps deterministic disk counters per process.
- `select!`: tokio's macro in production, and a seeded branch offset in
  simulation (`moonpool_sim::select!`).
- `Health` (`moonpool-health`, `moonpool::health`): a shared tree where each part of a system says if it is `Settled`,
  `Working` or `Stuck`. One report gives the worst state and each open item, for
  an operator or for a test that waits. The runner does not read it yet.

### Simulation runner (`moonpool-sim`)

- Deterministic single-threaded executor. Task order, `select!` offsets and
  every fault coin are draws on one seeded stream.
- `Process` (the system under test, rebooted with fresh memory) and
  `Workload` (the test driver, with `setup`, `run` and `check`).
- `SimulationBuilder`: `processes` with fixed or random counts, `cluster`
  with datacenter, zone and machine locality, `tags`, `workload`,
  `workload_factory` and `workloads`; `seed_plan`, one hook per seed that
  sets a group's count, its attrition budget and its outages together.
- `ctx.deployment()`: a workload changes the deployment mid-run. `spawn`,
  `spawn_in` and `spawn_group` boot new processes, `retire` stops one for
  good, and topology queries and chaos victim pools follow the live
  membership. An operator is an ordinary workload (`max_spawns` caps it).
  `spawnable_group` declares a group spawned later, so a gray failure or an
  outage can name it.
- Iteration control: `set_iterations`, `until_coverage_stable`,
  `set_debug_seeds`, `run_time_budget`, `replay_timeline`,
  `wall_clock_budget` (stop a campaign after a wall-clock time),
  `corpus_file` (replay a seed corpus first, keep the seeds that grew
  coverage).
- `campaign::run` gives the seeds of a campaign to every core and returns one
  report, the same as on one thread.
- `campaign::main` is the `main` of a simulation binary: flags for the run, the
  seed, the seed count, the threads and the determinism canary, a JSON report,
  and the command that replays each failing seed.
- `check_determinism` runs each seed twice and fails it when the draw
  sequences differ.
- `SimulationReport` with failing seeds, assertion and coverage violations,
  exploration results and application metrics. `report.reached(msg)` and
  `report.stats(msg)` find one assertion site by its full message, and
  `report.reach` counts the seeds that reached each site.

### Chaos and faults

- `enable_chaos` takes `Chaos` surfaces, each sampled per seed by
  `ChaosMode::Random` or `ChaosMode::Swarm`.
- `Chaos::Network`: latency, clogs, partitions, black holes, bit flips,
  random closes, connect failures, clock drift, per-pair latency, and
  datagrams that are lost, doubled or out of order. `link_latency` sets
  latency by locality.
- `Chaos::Storage`: corruption, EIO, misdirected and phantom writes, sync
  failures, short transfers, lost directory entries, crash damage,
  degradation, disk failure, and sectors that read wrong for some boots
  and then right again. The crash model is bounded by sync barriers,
  with an oracle for lost synced writes. Each disk has a queue, a sync pays
  for the bytes it flushes, and `open`, `rename`, `delete` and `sync_dir`
  are delayed disk operations, so a crash can land between a `rename` and
  its `sync_dir`.
- `Chaos::Attrition`: graceful, crash and wipe reboots, scoped per
  process, machine, zone or datacenter.
- `Chaos::Outage`: a correlated outage of whole process groups, with an
  optional straggler.
- One fault engine, FoundationDB's `canKillProcesses`, judges every
  reboot, hold-down, wipe and storage fault with one rule: every shard
  keeps the copies its `Keep` needs. Each process group says who gives its
  rule with `.faults(GroupFaults::Random | Static(keep) | Dynamic)`, and
  `.only(&[Kind::Reboot])` limits the fault kinds it takes. Attrition
  draws its victims from what the rule allows, with more weight on a
  machine already faulted, a shard in a move and (on a share of rounds
  each seed draws) a fault that leaves a shard no room; some rounds take a
  quorum down by reboots. A refused scripted wipe becomes a crash, a
  refused crash keeps the page cache, and a refused storage fault does not
  land. Network faults are not judged. The engine also checks the run:
  no shard goes below its rule without a cause, and every shard is back
  within its rule after the faults stop; the report shows each shard's
  time at room 0, 1 and 2+.
- A failing seed tells its fault story in the report: the first violated
  assertion and its time, the chaos regimes the seed ran under, the count
  of each fault kind that struck, and the last faults before the violation.
  Every campaign counts the faults that struck, per kind, and flags a
  fault family that was on and never struck. A workload reads the faults
  of its run typed with `ctx.faults()`: wipes, disk failures, boots, who
  is down.
- `Chaos::Cpu` and `Chaos::GrayFailure`: a CPU model per process and slow
  but alive machines. Workloads read `SimContext::slowness`.
- `Chaos::Pause`: a process freezes for 10 ms to 10 s, keeps its memory
  and disk, and wakes up with a stale view of the world.
- `Chaos::Clocks`: each process boot has its own `now()`, which starts
  near zero, and each machine's clock runs fast or slow, sleeps included.
  Each machine's `wall_clock()` (UNIX time) is off by its own offset and
  steps forward and back during the chaos window.
  `SimContext::clock_error` gives a judge the largest clock error of its
  seed, with the limits of a measured duration in world time.
- `Chaos::BuggifyKnobs` moves network and storage knobs to extremes.
- `SimContext::crash_self` and `SelfCrash`: a process crashes itself, as a
  power loss would.
- Aimed storage faults: owner-scoped, byte-range targeting, and
  `FaultFocus` to weigh the random families toward byte ranges. Damage
  on a machine costs every shard copy it holds, so the fault engine keeps
  each shard's `Keep` rule. `record!` names the record a write holds:
  every record may then rot, each on a different machine. `stands` names
  the other records that one holds (a snapshot).
- Full disks: `set_disk_capacity` gives a disk a size (optionally
  amplified), so growth past it fails with `ENOSPC` and a delete or a
  truncate frees space. On a machine that holds shard copies, the fault
  engine judges `ENOSPC` like a failed write: refused, the growth fits.
  `SystemSample::space` reports the free bytes (`statvfs` in production).
- Custom faults: `fault_factory` with a `FaultInjector` and its
  `FaultContext`. `chaos_duration` closes the chaos window and opens a
  quiet recovery tail; `chaos_until_run_ends` keeps chaos on for the whole
  run phase and runs `check()` on the live processes after it;
  `chaos_rounds` runs several windows per run with quiet gaps between them,
  and the fault engine judges the shards at the end of each gap.

### `hint!`, buggify and swarm testing (`moonpool-buggify`)

- `hint!("label").await` names a moment. The simulator may reboot the
  caller there, under the seed's attrition regime, as the fault engine
  allows.
- `shard!(name, keep = Keep::Majority, members = a)` names the machines
  that hold a whole copy of a piece of data and what it must keep;
  `members = a, next = b` declares a move, `sets = [a, b, c]` any number
  of sets, and `gone` removes it. The last call wins, unless its `epoch`
  is below the highest the shard saw. `run::with` keeps the code's own
  memory for one run. Inert outside a simulation.
- `buggify!`, `buggify_with_prob!`, `buggify_fault_with_prob!`,
  `buggify_pick!` and `buggify_range!`: two-phase activation, once per run
  and then per call (`SimulationBuilder::buggify_activation(0.0)` for a run
  that a person watches). `buggify_knob!` (in `moonpool-sim`) for tunables.
- `buggify_named!` with `set_activation` for per-seed scenarios. A `hint!`
  is keyed by its label too, so `set_activation` forces it for a seed.
- `cpu_charge` reports CPU work to the CPU model, inert elsewhere.
- Swarm testing: each seed enables a random subset of fault families and
  workload operations (`ChaosMode::Swarm`, `network_fault_mask`,
  `storage_fault_mask`, `swarm_operations` with `swarm_op_enabled`). We
  prefer one workload with swarm testing over many separate workloads.

### A random walk over sans-I/O state machines (`moonpool-walk`)

- `Model` holds pure state machines, their disks and the oracles. `Walk`
  draws a schedule from a seed with no executor, no network and no clock:
  deliver, drop, duplicate, reorder, crash, restart, or a move of the model.
- A chaos phase, a quiet tail and a convergence check for each seed.
  Safety is `check()` after every delivery. Liveness is `converged()`.
- A failing seed prints its log and replays alone
  (`MOONPOOL_WALK_SEED=17`). `Harness` scripts a schedule by hand.
- `sometimes!` coverage over the campaign, seeded `buggify!`, swarm
  testing, and `try_run` to prove that a mutant is caught.
- `Walk::explore`: coverage-driven exploration. A run that passes a site
  for the first time, or covers new code edges (`edge_coverage`), is
  branched, and each child replays it up to that step before it draws a
  new schedule. A branched run is a `Timeline` and replays alone
  (`MOONPOOL_WALK_TIMELINE=17@120:ff`).
- `Cx::record` and `Run::events` give the trace of a run to a checker.

### Roles as state machines (`moonpool-machine`)

- `Machine` is a role with no I/O: `boot` from its disk, one `step` for each
  input. A step returns writes and messages, and the messages stay private
  until the writes are durable.
- `Driver` is the loop that persists, then sends. Production and the walk run
  the same one.
- `System` of `moonpool-walk` runs a set of roles: messages in any order, a
  disk for each node, crashes inside a step, clients, safety and liveness.
- With `moonpool-quint`, a Quint model takes each step of the roles beside the
  walk, a campaign must reach the hard states that the model names, and a
  trace of the model checker runs on the code.

### Assertions and invariants (`moonpool-assertions`)

- Nine Antithesis-style macros. Boolean: `assert_always!`,
  `assert_always_or_unreachable!`, `assert_sometimes!`, `assert_reachable!`,
  `assert_unreachable!`. Numeric: `assert_always_less_than_or_equal_to!` and
  `assert_sometimes_greater_than!`. Compound: `assert_sometimes_all!` and
  `assert_sometimes_each!`.
- They record and never panic. Always-failures are bugs. Sometimes-sites
  that never fire are coverage gaps.
- `reachable!` and `sometimes!` probes for shipped code.
- Events and invariants through plain `tracing`: `SimulationLayer` captures
  the timeline, `TraceQuery` reads it, and `invariant` / `invariant_fn` check
  it after every simulation step. Simulator faults appear in the same
  timeline as `SimFaultEvent`s.

### Exploration (`moonpool-explorer`)

- `enable_exploration` with `ExplorationConfig`: when an assertion
  discovers something new, the explorer keeps a replayable recipe and
  schedules bounded continuations from it.
- A fixed pool of forked workers (`workers: 0` runs in process), a frontier
  queue, the best known way to each semantic state, and `BugRecipe` replay.
- Optional code-coverage guidance through sancov instrumentation, enabled
  by `cargo xtask`.

### Networking and RPC

- Raw TCP over `NetworkProvider`: test your own protocol byte for byte.
- UDP sockets over `DatagramProvider`, for a program whose contract starts at
  a datagram (DNS, QUIC, a UDP proxy). The simulator loses datagrams on the
  link, in a partition and in a full receive queue, and delivers some twice
  or out of order.
- Unix sockets over `UnixSocketProvider`, for a program that takes its orders
  on its own host. The file of a socket is on the simulated disk and outlives
  its process, so a server that forgets to delete it stays down there too.
- `StreamReadiness`: a loop over many sockets asks which one can make
  progress before it moves a byte, as a reactor does over `epoll`.
- `moonpool-rpc`: typed dynamic endpoints, delivery modes, reply streams,
  per-endpoint admission queues, buggify points inside the runtime,
  `#[service]` derive and TLS (mutual TLS included, simulated by
  `sim-rpc-tls`).
  `moonpool-rpc-sim` holds its simulation campaigns.
- An axum service over hyper, as an example in `moonpool-sim-examples`. hyper
  is not deterministic, so moonpool publishes no hyper integration.

### Storage and the journal

- `StorageProvider` and `StorageFile`: positioned I/O, `sync_all` and
  `sync_data`, a durable positioned write (`write_at_durable`, one
  `pwritev2(RWF_DSYNC)` on Linux), `sync_dir`, and `OpenOptions::direct_io` with `IoConstraints`
  and `AlignedBuf`. Zero-copy positioned I/O: the `*_aligned` methods move an
  owned `AlignedBuf` to the kernel and back, where the borrowed form copies
  through a bounce buffer. `BlockFile` adds block addressing, and `FileCursor`
  adds sequential reads and writes: a file has no stream I/O of its own.
- `moonpool-journal`: a CLSTORE journal laid out like bitcask (data and
  hint file pairs, a keydir in memory) that tells a crash from corruption
  and names the damaged entry. Keyed by `u64` positions or by bytes (a
  key-value store, keys up to 4 KiB), with a caller-given `u64` stamp on
  every write (a time, a logical clock, a versionstamp). Keys in any order, a
  batch whole or absent after a crash, two durable writes per commit
  (entries, then hint records), `Journal::peek_meta`, two faults on a
  witnessed batch or a metainfo that lost an update refused as evidence,
  layout regions for aimed faults, and `hint!` points inside each commit.
  It is written against the local provider traits, so it runs on compio as
  well as Tokio and the simulator, and stays `Send` over a `Send` provider.
  Batches, headers and metainfo are encoded in place in aligned buffers and
  written with no copy. A full disk refuses a batch (`CommitError::NoSpace`)
  and leaves the journal usable: a floor raise and an open need no room.
  `merge` copies the live entries of the oldest pairs
  forward and deletes them (bitcask's merge), and `needs_merge` says when it is worth it; `scrub` reads the journal
  back from the device and repairs a damaged copy from its twin before a
  second fault. Measured numbers (syncs and bytes per commit, merge write
  amplification, open time, keydir bytes per key) are in
  `docs/benchmarks/journal-numbers.md`.

### Metrics (`moonpool-prometheus`)

- `metrics_factory` gives each node a `MetricsSource`. `PrometheusSource`
  records every change on the simulated clock.
- The report folds every node's counters, gauges and histograms across
  the successful seeds, and keeps each seed's exact series.

### WebAssembly

- `moonpool-sim` with `--no-default-features` compiles for
  `wasm32-unknown-unknown`. `moonpool-wasm-demo` runs a transfer of
  money in the browser, the same run as natively: it is the engine of the
  live runs of the website.

### Tooling

- `cargo xtask sim list | run <filter> | run-all` runs the simulation
  binaries (`moonpool-sim-examples`, explorer scenarios, RPC campaigns).

## Crates

### The simulator

Most code depends only on `moonpool`, the facade.

| Crate | Purpose | Published |
|-------|---------|-----------|
| `moonpool` | Facade: features `sim`, `tokio`, `prometheus`, `rpc`, `rpc-derive`, `rpc-tls`, `rpc-tls-pki` | yes |
| `moonpool-core` | Provider traits, `TokioProviders`, storage and metrics types | yes |
| `moonpool-sim` | Simulator, runner, chaos, assertion macros | yes |
| `moonpool-buggify` | `buggify!`, `hint!`, `shard!`, `cpu_charge`; zero dependencies | yes |
| `moonpool-assertions` | Assertion accounting; zero dependencies, wasm-clean | yes |
| `moonpool-explorer` | Frontier exploration with forked workers (Linux, macOS) | yes |
| `moonpool-sim-examples` | Example simulations (maze, dungeon, axum, journal) | no |
| `moonpool-wasm-demo` | Website run engine (wasm) | no |
| `xtask` | Simulation binary runner | no |

### Extras

These crates are not the simulator. They are libraries and adapters built
on the providers or beside them. `moonpool-sim` uses `moonpool-tla` to write
a run as a TLA+ trace; you need TLC only when you check a run against a
specification.

| Crate | Purpose | Published |
|-------|---------|-----------|
| `moonpool-tla` | Check a run's trace against a TLA+ spec with TLC, after the run or live in chunks, or write it as an NDJSON file, one line per event; zero dependencies | yes |
| `moonpool-prometheus` | Prometheus registry in the simulation report | yes |
| `moonpool-rpc` | Typed dynamic-endpoint RPC | yes |
| `moonpool-rpc-derive` | `#[service]` interface generation | yes |
| `moonpool-rpc-sim` | RPC simulation campaigns and oracles | no |
| `moonpool-journal` | CLSTORE journal and key-value store: crash vs. corruption | yes |
| `moonpool-health` | `Health`: each part of a system says if it is settled, working or stuck, for an operator and for a test; zero dependencies | yes |
| `moonpool-machine` | The shape of a role with no I/O: writes before messages, one driver loop for production and tests; zero dependencies | yes |
| `moonpool-walk` | Seeded random walk over sans-I/O state machines; no simulator | yes |
| `moonpool-quint` | A Quint model that follows a test step by step in the same process | no |

## Using in production

Keep the simulator and the explorer out of the release binary:

```toml
[dependencies]
moonpool = { version = "0.9", default-features = false, features = ["tokio"] }
```

This pulls the provider traits and `TokioProviders` with real TCP and
filesystem implementations, without `moonpool-sim`, `moonpool-explorer` or
the fork machinery. Add `prometheus` or `rpc` when the application
uses them. A crate that only marks fault sites can depend on
`moonpool-buggify` alone.

## Development

```bash
nix develop                          # pinned toolchain and tools
nix develop --command cargo nextest run
nix develop --command cargo xtask sim run-all
```

## Documentation

- [**The site**](https://pierrez.github.io/moonpool/): what simulation is, in
  five short pages, from [the idea](https://pierrez.github.io/moonpool/simulation/)
  to [the search for rare bugs](https://pierrez.github.io/moonpool/search/), and
  [every fault](https://pierrez.github.io/moonpool/faults/) that moonpool injects.
- [**Docs**](https://pierrez.github.io/moonpool/docs/): the
  [quick start](https://pierrez.github.io/moonpool/docs/quick-start/) and The Sim
  Book, the user guide from philosophy to fault reference.
- API documentation on docs.rs: [`moonpool`](https://docs.rs/moonpool),
  [`moonpool-core`](https://docs.rs/moonpool-core),
  [`moonpool-sim`](https://docs.rs/moonpool-sim),
  [`moonpool-buggify`](https://docs.rs/moonpool-buggify),
  [`moonpool-assertions`](https://docs.rs/moonpool-assertions),
  [`moonpool-health`](https://docs.rs/moonpool-health),
  [`moonpool-machine`](https://docs.rs/moonpool-machine),
  [`moonpool-walk`](https://docs.rs/moonpool-walk).
- [Repository](https://github.com/PierreZ/moonpool)

## License

Apache 2.0

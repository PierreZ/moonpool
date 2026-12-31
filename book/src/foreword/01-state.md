# State of Moonpool

<!-- toc -->

Moonpool is under active development. It is used to find real bugs in distributed systems, and its API is not stable. There is no backward-compatibility policy: when an API changes, the old one is deleted, not deprecated. The workspace is at version `0.9.0`. This book documents the framework as it exists today and marks what is new.

## The crates

The workspace holds nineteen crates. Fourteen are published to crates.io. Five are tools and examples that stay in the repository. The [Crate Map](../appendix/02-crate-map.md) has the dependency graph.

| Crate | What it is | Status |
|---|---|---|
| `moonpool` | The facade. Features `sim` and `tokio` are on by default. `prometheus`, `rpc`, `rpc-derive`, `rpc-tls` and `rpc-tls-pki` are opt-in. A lean production build uses `default-features = false, features = ["tokio"]`. | Stable |
| `moonpool-core` | The six provider traits (`TimeProvider`, `TaskProvider`, `NetworkProvider`, `RandomProvider`, `StorageProvider`, `SystemProvider`), `TokioProviders`, `select!`, storage types. Granular `tokio-*` features keep it wasm-clean. | Stable. `SystemProvider` is new. |
| `moonpool-sim` | The simulation engine: `SimWorld`, the deterministic executor, `SimulationBuilder`, chaos, the 9 assertion macros, events and invariants. Compiles to `wasm32-unknown-unknown` with `--no-default-features`. | Stable core. See the new features below. |
| `moonpool-buggify` | `buggify!`, `buggify_with_prob!`, `buggify_named!`, `hint!` and `cpu_charge`. Pure std, zero dependencies, inert outside a simulation. | Stable. `hint!`, `buggify_named!`, `set_activation` and `cpu_charge` are new. |
| `moonpool-assertions` | Antithesis-style assertion accounting: 8192 slots, 256 buckets, the heap table the explorer overlays with shared memory. Pure std, wasm-able. | Stable |
| `moonpool-explorer` | Fork-based frontier exploration: recipes, the frontier controller, bounded workers, sancov edge coverage. Linux and macOS only. | Stable. Multi-process parallel exploration is still on the list. |
| `moonpool-rpc` | Typed dynamic-endpoint RPC in the style of FoundationDB's `fdbrpc`: interfaces as data, delivery modes, streams, per-endpoint admission queues, buggify points inside the runtime. Features `prost`, `derive`, `tls`, `tls-pki`. | New |
| `moonpool-rpc-derive` | The `#[moonpool_rpc::service]` attribute. | New |
| `moonpool-prometheus` | `PrometheusSource`: the metrics your code already keeps, reported per node and across seeds. | Stable |
| `moonpool-journal` | A CLSTORE journal: positions in any order, crash told apart from corruption, damage identified for repair from peers. | New. Rewritten this cycle. |
| `moonpool-health` | `Health`: each part of a system says if it is settled, working or stuck. One report for an operator and for a test. No dependency. | New |
| `moonpool-machine` | The shape of a role with no I/O: `boot` from the disk, one `step` for each input, writes before messages, and a label and a view for a model. One driver loop for production and for the walk. No dependency. | New |
| `moonpool-walk` | A seeded random walk over sans-I/O state machines: deliver, drop, duplicate, reorder, crash and restart with no executor, no network and no clock. `System` runs roles of `moonpool-machine` with a disk for each and crashes inside a step. | New |
| `moonpool-quint` | A Quint model that follows a test in the same process: each step of the code must be a step of the model, with the same state after it. Not published. | New |
| `moonpool-rpc-sim` | The simulation harness, oracles and six CI campaigns for `moonpool-rpc`. Not published. | New |
| `moonpool-sim-examples` | Runnable simulations found by `xtask`: maze, dungeon, axum (hyper is not deterministic: example only), journal, topology, metrics. Not published. | Stable |
| `moonpool-wasm-demo` | The browser demo embedded in [Simulation in the Browser](../part4-integration/07-wasm.md). Not published. | Stable |
| `xtask` | `cargo xtask sim list | run | run-all`, with sancov instrumentation for the explorer. Not published. | Stable |

## What is stable

The **simulation engine** is the oldest and most exercised part. One OS thread, one seeded random stream, logical time that jumps when every task is blocked. The same seed gives the same execution, and `SimulationBuilder::check_determinism` runs every seed twice to check that claim. The engine runs the example simulations and the RPC campaigns in CI on every commit, and the canary checks the journal and helix examples, disks and shards included.

**Chaos** covers the network (partitions, latency, close, corruption, partial writes), storage (corruption, torn writes, misdirection, sync failures, stalls, the barrier-bounded crash model) and process attrition (graceful reboots and crashes). `ChaosMode::Swarm` enables a random subset of fault families per seed. `buggify_knob!` pushes configuration knobs to extremes.

The **assertion suite** has 9 macros from the Antithesis taxonomy: always, sometimes, reachable, unreachable, always-or-unreachable, two numeric forms, `assert_sometimes_all!` and `assert_sometimes_each!`. The explorer forks a child at every discovery and keeps the accounting in shared memory.

**Events and invariants** are plain `tracing` events. `SimulationLayer` captures them, and invariants read them through `TraceQuery` after every step.

**Integration** runs an axum service in an example (hyper is not deterministic, so moonpool publishes no hyper integration), and the simulator runs in the browser through wasm.

## What is new

These landed in the last cycle. Each has a chapter.

- **`hint!`**: shipped code names a moment, and the simulator decides what goes wrong there. The fault engine judges each hinted reboot like any other. See [hint!: Naming Fault Sites](../part3-building/29-hints.md).
- **`buggify_named!` and `set_activation`**: per-seed scenarios driven by named sites. See [Buggify](../part3-building/08-buggify.md).
- **`Chaos::Outage`**: a correlated outage takes a whole process group down at one instant, and a victim whose crash the fault engine refuses keeps its page cache. **`SimContext::crash_self`** and `SelfCrash` let a workload crash its own process. A `.cluster()` group may draw zero processes. See [Correlated Outages and Self-Crashes](../part3-building/30-outages.md).
- **CPU time and gray failures**: `Chaos::Cpu`, `Chaos::GrayFailure`, `Chaos::Pause`, `cpu_charge` and `SimContext::slowness`. A machine stays alive but slow. `SystemProvider` exposes CPU and disk counters to the code under test. See [CPU Time and Gray Failures](../part3-building/26-cpu-and-gray-failure.md).
- **The fault engine and `shard!`**: one rule decides every reboot, hold-down, wipe and storage fault. Each group sets `.faults(GroupFaults::Random | Static(keep) | Dynamic)` and `.only(&[Kind])`, and the code declares its data with `shard!(name, keep = Keep::Majority, members = ..)`. It replaces the per-regime dead budgets, the wipe budget, the harness vetoes and the exempt paths. See [Shards and the Fault Engine](../part3-building/33-aimed-faults.md).
- **Aimed storage faults**: `storage_fault_mask`, owner-scoped and byte-range targeted injection, `FaultFocus` and `FaultContext::durable_bytes`, all judged by the fault engine. See [Shards and the Fault Engine](../part3-building/33-aimed-faults.md).
- **`moonpool-journal` v2**: a position-keyed CLSTORE journal with `Batch::fits` and `fits_another`, `Journal::peek_meta`, an `Ambiguous` tail and hints inside a commit. See [A Crash-Aware Journal](../part5-building-on-top/08-journal.md).
- **`moonpool-rpc`**: admission queues per endpoint, the `derive` and `tls` features, and the `moonpool-rpc-sim` campaigns. See [Typed RPC with moonpool-rpc](../part4-networking/02-rpc.md).
- **`moonpool-health`**: with `Health`, each part of a system says if it is settled, working or stuck, in production too. The runner does not read it yet. See [Health: Is the System Settled?](../part3-building/38-health.md).

## What is missing

Multi-process parallel exploration across CPU cores is not implemented. The explorer runs one controller and a bounded pool of short-lived forked workers. There is no deterministic hypervisor: code that bypasses the providers is not simulated.

## The site

This book is part of the [moonpool site](https://pierrez.github.io/moonpool/): the site explains simulation in five short pages and lists [every fault](https://pierrez.github.io/moonpool/faults/), and the book is its [Docs](https://pierrez.github.io/moonpool/docs/).

## How to read this book

Part I is motivation. You can read it without touching code, and the ideas apply to any simulation framework. Parts II through VI follow the current API. Every example is adapted from a test or an example in the repository. Part VI describes the most novel piece, fork-based exploration. If you are evaluating whether exploration matters for your system, start there.

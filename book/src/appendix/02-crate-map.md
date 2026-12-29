# Crate Map

<!-- toc -->

The workspace has 18 members at version 0.9.0. Application code depends on `moonpool` (the facade) or directly on the crate it needs.

## Dependency Graph

```text
moonpool (facade)
 |- moonpool-core                    provider traits, core types
 |- moonpool-sim (feature sim)       simulation runtime
 |   |- moonpool-core [deterministic-select]
 |   |- moonpool-assertions
 |   |- moonpool-buggify
 |   |- moonpool-tla                 TLA+ trace checking (zero dependencies)
 |   `- moonpool-explorer (feature exploration)
 |        `- moonpool-assertions
 |- moonpool-prometheus (feature prometheus) -> moonpool-core
 `- moonpool-rpc (feature rpc)            -> moonpool-core, moonpool-buggify
      `- moonpool-rpc-derive (feature rpc-derive)

moonpool-journal   -> moonpool-core, moonpool-assertions, moonpool-buggify   (not in the facade)
moonpool-versioned -> moonpool-core, moonpool-assertions, moonpool-buggify   (unpublished prototype)
moonpool-machine   -> no moonpool crate   (zero dependencies; not in the facade)
moonpool-walk      -> moonpool-machine, moonpool-assertions, moonpool-buggify   (not in the facade)
moonpool-quint     -> moonpool-machine   (unpublished; tests only)
moonpool-rpc-sim   -> moonpool-rpc, moonpool-sim, moonpool-core (unpublished campaigns)
moonpool-sim-examples -> moonpool-sim, moonpool-prometheus, moonpool-journal, moonpool-versioned
moonpool-wasm-demo -> moonpool-sim (no default features)
xtask              -> no moonpool crate
```

Production builds keep the simulation out: `moonpool = { default-features = false, features = ["tokio"] }`. `moonpool-sim` is never a dependency of `moonpool-rpc`, `moonpool-journal` or `moonpool-prometheus` (only a dev-dependency).

## Library Crates

| Crate | Role | Key public items | Features |
|-------|------|------------------|----------|
| `moonpool` | Facade. Re-exports `moonpool_core::*` and, with `sim`, `moonpool_sim::*`. Modules `prometheus`, `rpc` behind features. `prelude` with `Process`, `SimContext`, `SimulationBuilder`, `Workload`. | everything below | `default = ["sim", "tokio"]`, `sim`, `tokio`, `prometheus`, `rpc`, `rpc-derive`, `rpc-tls`, `rpc-tls-pki` |
| `moonpool-core` | Provider traits and core types. wasm-clean with all features off. | `TimeProvider`, `TaskProvider`, `NetworkProvider`, `TcpListenerTrait`, `UnixSocketProvider`, `UnixListenerTrait`, `DatagramProvider`, `DatagramSocket`, their local forms (`Local*`), `RandomProvider`, `StorageProvider`, `StorageFile`, `SystemProvider`, `Providers`, `Resolver`, `Detach`, `JoinError`, `OpenOptions`, `DirectIo`, `IoConstraints`, `AlignedBuf`, `BlockFile`, `FileCursor`, `SystemSample`, `DiskCounters`, `SimulationError`, `SimulationResult`, `MetricsSource`, `MetricSample`, `MetricValue`, `select!`, `Tokio*` providers | `default = ["tokio-providers", "select"]`; `tokio-providers` (the Tokio backend); `compio-providers` (the compio backend); `select`; `deterministic-select` |
| `moonpool-sim` | Simulation runtime: executor, `SimWorld`, network and storage simulation, chaos, runner, assertions wiring, observability. | `SimulationBuilder`, `SimContext`, `Process`, `Workload`, `FaultInjector`, `FaultContext`, `Chaos`, `ChaosMode`, `IterationControl`, `SimulationReport`, `SimWorld`, `SimProviders`, `Invariant`, `TraceQuery`, assertion macros, `buggify_knob!`, `ExplorationConfig` | `default = ["tokio-providers", "exploration"]`; `compio-providers` (tests only) |
| `moonpool-tla` | Model-based trace checking. Pure std, zero dependencies. Writes a run's events as a TLA+ module and runs TLC on a trace spec. | `Trace`, `Value`, `TraceCheck`, `Verdict`, `Rejection`, `CheckError`, `LiveCheck`, `Live` | none |
| `moonpool-assertions` | Assertion accounting. Pure std, zero dependencies, wasm-able. Heap table by default, `MAP_SHARED` overlay under exploration. | `AssertKind`, `AssertCmp`, `DiscoveryKind`, `DiscoveryHooks`, `reachable!`, `sometimes!`, `MAX_ASSERTION_SLOTS`, `MAX_EACH_BUCKETS`, `MAX_EACH_KEYS` | none |
| `moonpool-buggify` | Fault-injection macros and state. Pure std, zero dependencies, wasm-able. Inert until a random source is installed. | `buggify!`, `buggify_with_prob!`, `buggify_fault_with_prob!`, `buggify_named!`, `buggify_pick!`, `buggify_range!`, `hint!`, `shard!` (with `Keep`), `cpu_charge`, `set_activation`, `buggify_init`, `buggify_reset`, `is_simulated` | none |
| `moonpool-explorer` | Frontier exploration controller: recipes, bounded worker pool, shared memory, sancov. `libc` only. Forks worker processes on Unix, and explores in the process itself on wasm. | `Explorer`, `ExplorationConfig`, `ExploreJob`, `Recipe`, `DiscoveryEvent`, `format_timeline`, `parse_timeline`, `set_rng_count_hook`, `sancov_is_available`, `sancov_edges_covered`, `explorer_is_child` | none |
| `moonpool-rpc` | Typed dynamic-endpoint RPC over the providers. | `RpcDriver`, `RpcHandle`, `ServiceClient`, `RequestStream`, `IncomingRequest`, `ReplyHandle`, `ServiceRef`, `InterfaceRef`, `ServiceGroup`, `RpcConfig`, `EndpointQueue`, `ResourceLimits`, `FailureMonitor`, `RpcError`, `ErrorReason`, `Wire`, `CodecId`, `Connector`, `Acceptor`, `Plaintext`, `#[moonpool_rpc::service]` | `default = ["prost"]`, `prost`, `derive`, `tls`, `tls-pki` |
| `moonpool-rpc-derive` | Proc macro behind `moonpool-rpc/derive`. | `service` attribute | none |
| `moonpool-prometheus` | Prometheus registry adapter: one `PrometheusSource` per node, scraped into the report. | `PrometheusSource`, `SimCounter`, `SimCounterVec`, `SimGauge`, `SimGaugeVec`, `SimHistogram`, `SimHistogramVec`, `SimTimer` | none |
| `moonpool-journal` | CLSTORE write-ahead journal over `StorageProvider`, laid out like bitcask (data and hint file pairs, a keydir). Positions in any order, a batch whole or absent, crash told apart from corruption, identified damage, two durable writes (`pwritev2(RWF_DSYNC)`) per commit, three `hint!` moments. | `Journal`, `Batch`, `JournalConfig`, `JournalId`, `Id`, `ID_SIZE`, `State`, `Recovery`, `Layout`, `Entry`, `CommitError`, `OpenError`, `ReadError`, `Durable`, `BLOCK`, `RECORD_SIZE`, `META_MAX`, `MAX_BATCH_RECORDS` | `compio-providers` (tests and an example only) |
| `moonpool-versioned` | Unpublished prototype. A multiversion B-tree on a copy-on-write pager over `BlockFile`: reads at any version from the horizon to the last one applied, checksums in the page map, two headers, damage reported and never repaired. See [A Versioned Store](../part5-building-on-top/11-versioned.md). | `VersionedStore`, `Batch`, `Config`, `StoreId`, `Version`, `Page`, `Recovery`, `Damage`, `ReadError`, `ApplyError`, `CommitError`, `OpenError`, `HorizonError`, `ConfigError`, `CheckError` | none |
| `moonpool-machine` | The shape of a role with no I/O, for production and for tests. Pure std, zero dependencies, wasm-able. See [Write a Role as a State Machine](../part5-building-on-top/10-machines.md). | `Machine`, `Step`, `Durable`, `WriteOf`, `Driver`, `Host`, `Stopped`, `Networked`, `NodeId`, `Modeled`, `Done`, `Follow`, `State`, `Label`, `View`, `Place`, `Value`, `label!`, `view!`, `record!` | none |
| `moonpool-walk` | Seeded random walk over sans-I/O state machines: no executor, no network, no clock. wasm-able. See [A Random Walk over Pure State Machines](../part5-building-on-top/09-walk.md). | `System`, `World`, `Stage`, `Weight`, `Nodes`, `SimDisk`, `CrashPoint`, `Happened`, `Envelope`, `Model`, `Cx`, `Walk`, `Harness`, `Run`, `Logged`, `Entry`, `Stats`, `Phase`, `Report`, `WalkError`, `SeedFailure`, `Site`, `Rng`, `Mailbox`, re-exports of `sometimes!`, `reachable!`, `buggify!`, `buggify_with_prob!` | none |
| `moonpool-quint` | A Quint model that follows a test step by step in the same process. Unpublished, because the evaluator of Quint is not on crates.io. Runs the program `quint` to compile the model. See [A Quint Model Beside the Code](../part3-building/37-quint-follower.md). | `Follower`, `Refusal`, `LoadError`, `ItfTrace`, `ItfState`, and the labels and views of `moonpool-machine` | none |

## Binary and Harness Crates

| Crate | Role | Binaries |
|-------|------|----------|
| `moonpool-sim-examples` | Runnable simulation workloads that xtask discovers. | `sim-maze-explore`, `sim-dungeon-explore`, `sim-axum-web`, `sim-metrics-service`, `sim-topology`, `sim-operator`, `sim-journal`, `sim-helix`, `sim-shards`, `sim-versioned` |
| `moonpool-explorer` | Also ships the explorer's own ladder scenario. | `sim-frontier-explore` |
| `moonpool-rpc-sim` | Simulation harness, oracles and campaigns for `moonpool-rpc`. Unpublished. | `sim-rpc-foundations`, `sim-rpc-delivery`, `sim-rpc-interfaces`, `sim-rpc-streams`, `sim-rpc-security`, `sim-rpc-tls`, `sim-rpc-qualification` |
| `moonpool-wasm-demo` | The run engine of the website: a transfer of money, run natively or in the browser. `run(config)`, `run_json(config)`, `RunConfig`, `Run`. | wasm library, bins `sim-transfer` and `site-run` |
| `xtask` | Cargo automation: the simulation binary runner. See [Running Simulation Binaries with xtask](./08-xtask.md). | `cargo xtask` |

The `moonpool` facade also carries the example `retrying_worker`. `moonpool-rpc` carries `recruitment` and `stream_saturation`.

## Choosing a Dependency

| You want | Depend on |
|----------|-----------|
| Write a service that runs in production and in simulation | `moonpool` with `default-features = false, features = ["tokio"]` in the library, `moonpool` (defaults) in dev-dependencies |
| Write a protocol core that a walk and a model can judge | `moonpool-machine` |
| Test a sans-I/O protocol core with no simulator | `moonpool-walk` (dev-dependency) |
| Judge each step of a protocol core with a Quint model | `moonpool-quint` (dev-dependency, by git) |
| Write a library with no simulation dependency, but with probes | `moonpool-core` (no default features), `moonpool-assertions`, `moonpool-buggify` |
| Run simulations from a test or binary | `moonpool-sim` or `moonpool` with `sim` |
| Typed RPC between processes | `moonpool-rpc` or `moonpool` with `rpc` (`rpc-derive` for the attribute) |
| Report your Prometheus metrics in the simulation report | `moonpool-prometheus` or `moonpool` with `prometheus` |
| A crash-aware log for a consensus node | `moonpool-journal` |
| Compile to `wasm32-unknown-unknown` | `moonpool-sim` with `default-features = false` |

## Validation Commands

| Command | Checks |
|---------|--------|
| `nix develop --command cargo fmt` | formatting |
| `nix develop --command cargo clippy` | pedantic lints, all crates |
| `nix develop --command cargo nextest run` | all tests |
| `nix develop --command cargo clippy -p moonpool-sim --no-default-features --all-targets -- -D warnings` | the feature-less sim |
| `nix develop --command cargo check --target wasm32-unknown-unknown -p moonpool-sim --no-default-features` | the wasm build |
| `nix develop --command cargo xtask sim run-all` | every simulation binary with sancov |
| `nix develop --command bash -c 'cd website/site && npm ci && npm run build'` | the site, with this book in it |

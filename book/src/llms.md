# Guide for AI Agents

<!-- toc -->

This page is a dense map of moonpool for a coding agent that adds deterministic simulation to a system. Every name on it exists in the current source. When this page and the code disagree, the code wins: read the source and update this page with the change. The narrative chapters explain each mechanism; this page shows how to combine them.

## The Rules

1. Production code is generic over `P: Providers`. It calls `time.sleep`, `task.spawn_task`, `network.connect`, `storage.open`, `random.random_range`, `system.sample`. Never `tokio::spawn`, `tokio::time`, `tokio::select!`, `std::fs`, `std::net`, `thread_rng`, `Instant::now`.
2. The same code runs in production over `TokioProviders` and in simulation over `SimProviders`. No `Sim*` wrapper in application code.
3. `Process` is the server, rebuilt by its factory on every reboot. `Workload` is the test driver and survives reboots. Never merge them.
4. Facts go out as `tracing` events. Cross-process safety goes in an `Invariant`. Local checks go in `assert_always!`. Rare paths get `assert_sometimes!`. Dangerous moments get `buggify!` or `hint!`.
5. Every random decision is a counted draw on one seeded stream. `BTreeMap`, not `HashMap`. Futures are `Send + 'static`. No `unwrap()`.
6. Replay before diagnosis: `set_debug_seeds(vec![seed]).set_iterations(1)` or `replay_timeline(seed, recipe)`.
7. Never delete an assertion that catches a bug. Fix the bug.
8. Validate with `nix develop --command cargo fmt`, `cargo clippy`, `cargo nextest run`, and the site build (`npm run build` in `website/site/`) when a public API changes.

## Crates and Features

Every crate needs Rust 1.98 or later (`rust-version`).

| Crate | Depend on it for | Features |
|-------|------------------|----------|
| `moonpool` | The facade. `moonpool_core::*`, `moonpool_sim::*` under `sim`, modules `prometheus`, `rpc`. | `default = ["sim", "tokio"]`, `prometheus`, `rpc`, `rpc-derive`, `rpc-tls`, `rpc-tls-pki` |
| `moonpool-core` | Provider traits and core types. | `default = ["tokio-providers", "select"]`, `compio-providers`, `deterministic-select` |
| `moonpool-sim` | The runtime, builder, chaos, assertions, observability. | `default = ["tokio-providers", "exploration"]` |
| `moonpool-assertions`, `moonpool-buggify` | Probes and fault sites for libraries. Zero dependencies. | none |
| `moonpool-tla` | Check a run's trace against a TLA+ spec with TLC (`Trace`, `TraceCheck`, `Verdict`); `TraceCheck::live` checks a long run in chunks while it runs (`Live`); `Trace::to_ndjson` / `NdjsonFormat` write the trace as an NDJSON file, one line per event. Zero dependencies. `moonpool_sim::observability::tla::trace_from_timeline` builds the trace from the timeline. | none |
| `moonpool-quint` | A Quint model that follows a test in the same process (`Follower`, `label!`, `view!`, `Refusal`, `ItfTrace`): `load(path)?`, `start(&label)?` for each seed, `follow(&label!("Promise", a = 1, b = 7))?` for each step of the code, `compare(&view! { prom[1] = 7 })?`, `holds("val")?`. Each choice of an action is a parameter: `nondet` and `any` are refused. Needs the program `quint`. Not on crates.io: a git dev-dependency. See [the chapter](./part3-building/37-quint-follower.md). | none |
| `moonpool-machine` | The shape of a role with no I/O, for production too. `Machine`: `boot(&config, &disk)`, `step(input) -> Step` (`Step::new().persist(write).send(output)`), `more()` for a core with batches. `Durable`: `apply(&write)`, `relaxed(&write)`. `Driver::boot(..)` and `driver.step(input, &mut host).await` persist, then send, over your `Host { persist, send }`; the outputs of a `Step` are private until `persisted()`. `Networked`: `receive`, `send`. `Modeled`: `labels(&done)`, `view()`, `crash(..)`. Zero dependencies. See [the chapter](./part5-building-on-top/10-machines.md). | none |
| `moonpool-walk` | A seeded random walk over sans-I/O state machines (`Model`, `Walk`, `Harness`), with coverage-driven exploration (`Walk::explore`, `Timeline`). No simulator. For roles of `moonpool-machine`, `System::<Msg, Ledger>::new().machines::<M>(ids, config).on(name, Weight, move).observe::<M>(..).always(name, judge).eventually(name, judge).model(follower, start).must_reach(names).walk()` owns the mailbox, a disk for each node and the crashes inside a step; `.replay(&states)` runs a trace of a model checker on the code, `.steer(&states)` starts each seed at its end, `.harness(seed)` is a script (`World::input`, `crash_at`, `crash_losing`). Several walks share one compiled model through `Rc<RefCell<Follower>>`. See [the chapter](./part5-building-on-top/09-walk.md). | none |
| `moonpool-explorer` | Multiverse exploration (`fork`, `mmap`). | none |
| `moonpool-rpc`, `moonpool-prometheus`, `moonpool-journal` | Typed RPC, metrics, a CLSTORE journal keyed by `u64` or bytes (`Journal<P, K = u64>`), with a caller-given `u64` stamp on every write (`put(key, stamp, id, payload)`, `clear(range, stamp)`). A commit that sets the metainfo (`Batch::set_meta`) reads both copies back before it answers, so one misdirected write never brings the old one back; a value from `peek_meta` is safe to act on only after an open. On a full disk a batch answers `CommitError::NoSpace` (absent, the journal goes on); a floor raise alone and an open need no room. `Journal::state` says `Empty`, `Live` (no fields: read the entry for its id, stamp and payload) or `Corrupt { id, stamp }`; `Journal::damaged()` lists the corrupt keys. `Journal::replay(range, limit)` reads up to `limit` bytes and gives `Replay { entries, next }`: go on from `next`. `DoubleFault { key }` in `ReadError` and `CommitError` (hint record and entry both damaged) means that the store is lost: rebuild it from peers. `Journal::needs_merge` is true when 60 % of the bytes of the batches are dead or padding (from `JournalConfig::merge_from` bytes on, default 8 MiB), when a journal with few live bytes collected many small pairs, or while it holds stale damage: call `merge(budget)` once after a commit then, with a budget of at least `MERGE_BATCH` and of the bytes of the commit; stop a loop on `Merge::damaged` or `NoSpace`. | see the [Crate Map](./appendix/02-crate-map.md) |

Production: `moonpool = { default-features = false, features = ["tokio"] }`. Simulation harness: `moonpool-sim` in dev-dependencies or a separate binary crate. wasm: `moonpool-sim` with `default-features = false`.

## Providers

| Trait | Methods | Simulation type |
|-------|---------|-----------------|
| `TimeProvider` | `sleep(d)`, `now() -> Duration`, `timer()` (drifted), `timeout(d, fut)` | `SimTimeProvider` |
| `TaskProvider` | `spawn_task(name, fut) -> JoinHandle`, `yield_now()`; `Detach` | `SimTaskProvider` |
| `NetworkProvider` | `bind(addr)`, `connect(addr)`; `TcpStream: AsyncRead + AsyncWrite` (`flush` before you wait for an answer); `TcpListenerTrait::{accept, local_addr}` | `SimNetworkProvider` |
| `DatagramProvider` (on the Tokio and the simulated network providers, outside `NetworkProvider`: ask with `where P::Network: DatagramProvider`; compio has the local form) | `bind_udp("ip:port") -> DatagramSocket { local_addr, connect(addr), send(buf), send_to(buf, addr), recv_from(buf), poll_send, poll_send_to, poll_recv_from }`, all `&self`. A datagram arrives whole or not at all, `Ok` from a send does not mean that it arrived, a short buffer cuts it, a full receive queue loses it. On a connected socket with nobody at the peer, the next call fails once with `ConnectionRefused` and does nothing else. A `poll_*` keeps the last waker of its direction only | `SimNetworkProvider`, `network::sim::SimUdpSocket` |
| `UnixSocketProvider` (on the Tokio and the simulated network providers, outside `NetworkProvider`: ask with `where P::Network: UnixSocketProvider`; compio has the local form) | `bind_unix(path)`, `connect_unix(path)`, `pair_unix()`; `UnixStream: AsyncRead + AsyncWrite`; `UnixListenerTrait::accept() -> stream`. The bind makes a file that outlives the listener and the process: `AddrInUse` until the program deletes it with `StorageProvider::delete`. Connect: `NotFound` with no file, `ConnectionRefused` with nobody behind it, `WouldBlock` with a full queue. In the sim the file is on the process's own disk and no network fault strikes the socket; a workload reaches the socket of a process with `ctx.network().with_disk_of(ip)` | `SimNetworkProvider`, `network::sim::{SimUnixStream, SimUnixListener}` |
| `RandomProvider` | `random::<T>()`, `random_range(r)`, `random_ratio()`, `random_bool(p)` | `SimRandomProvider` |
| `StorageProvider` | `open(path, OpenOptions)`, `exists`, `delete`, `rename`, `create_dir_all`, `list_dir`, `sync_dir` (in the sim, `open`, `delete`, `rename`, `create_dir_all` and `sync_dir` are delayed disk operations: `namespace_latency`, the disk queue, hung by a failed disk, failed by a crash before they complete; `exists` and `list_dir` are immediate) | `SimStorageProvider` |
| `StorageFile` | `read_at`, `write_at`, `write_at_durable` (durable on return, its range only), the zero-copy `read_at_aligned` / `write_at_aligned` / `write_at_durable_aligned` (an owned `AlignedBuf` moved in and handed back; Tokio moves it into the blocking task instead of copying through a bounce buffer; defaults to the borrowed form, which the sim keeps), `sync_all`, `sync_data` (cover what completed before the call: in the sim a write that completes while the sync runs stays volatile; same for the names of `sync_dir`), `size`, `set_len`, `allocate` (reserve the space: `fallocate(2)` on Linux; the sim counts it against disk capacity, while a `set_len` growth is a hole that uses none), `constraints()`, `is_direct_io()` | simulated file image |
| `SystemProvider` | `sample(data_dir) -> SystemSample { at, process_cpu, cores, machine_busy, machine_total, run_loop_busy, process_resident_bytes: Option<u64>, machine_memory: Option<MachineMemory { total_bytes, available_bytes }>, disk: Option<DiskCounters>, space: Option<DiskSpace> }` (memory: of the machine, not of the container; `None` off Linux and in the sim. `disk`: `None` unless one device is known to take the writes) | `SimSystemProvider` |
| `Providers` | `network()`, `time()`, `task()`, `random()`, `storage()`, `system()` | `SimProviders` |
| `Resolver` | `resolve(host_port)` | `ScriptedResolver` |
| `Local*` (non-`Send`) | `LocalStorageProvider`, `LocalStorageFile`, `LocalNetworkProvider`, `LocalTcpListener`, `LocalDatagramProvider`, `LocalDatagramSocket`, `LocalUnixSocketProvider`, `LocalUnixListener` (`CompioNetworkProvider` has TCP, UDP and Unix sockets), `LocalTimeProvider`, `LocalProviders` (no task slot): blanket impls from every `Send` trait. `LocalTaskProvider::spawn_local_task(name, fut)`: no blanket impl; `CompioTaskProvider`, `SimTaskProvider`. Compio backend (feature `compio-providers`): `CompioTaskProvider`, `CompioTimeProvider`, `CompioNetworkProvider`, `CompioStorageProvider` (direct I/O on Linux, same open policy as Tokio; a write of a direct file is a `pwrite` on the blocking pool, so a killed process keeps its locks until the write ends), `CompioSystemProvider`, bundle `CompioProviders: LocalProviders`, `CompioResolver`. `ThreadProviders: LocalProviders` adds a local task slot (`local_task()`): `CompioProviders`, `SimProviders` | the same sim types |

`OpenOptions::direct_io(DirectIo::{Disabled, Optional, Required})`, `BlockFile<F>` for block arithmetic over one open file (owned `*_blocks_aligned` forms for zero copy), `FileCursor<F>` for sequential `read` / `read_exact` / `read_to_end` / `write` / `write_all` / `seek` over one open file (a file has no stream traits and `OpenOptions` has no `append`), `AlignedBuf` (`zeroed`, `for_constraints`, `truncate`, `is_aligned_to`). `moonpool_sim::select!` replaces `tokio::select!` with the same grammar. `moonpool_sim::executor::spawn(name, fut)` is the sim-only raw spawn.

## Process, Workload, Context

```rust,ignore
#[async_trait]
impl Process for Node {
    fn name(&self) -> &str { "node" }
    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> { .. }
}

#[async_trait]
impl Workload for Driver {
    fn name(&self) -> &str { "driver" }
    async fn setup(&mut self, ctx: &SimContext) -> SimulationResult<()> { Ok(()) }  // default
    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> { .. }
    async fn check(&mut self, ctx: &SimContext) -> SimulationResult<()> { Ok(()) }  // default, after chaos
}
```

`SimContext` methods:

| Group | Methods |
|-------|---------|
| Providers | `providers() -> &P`; `network()`, `time()`, `random()`, `storage()` when `P: Providers`; `task()` is always the runner's `SimTaskProvider` |
| Custom bundle | `SimContext<P = SimProviders>`, `Process<P>`, `Workload<P>`, `Deployment<P>`. `SimulationBuilder::with_providers(\|env: &ProviderEnv\| P)` builds `P` per process boot and per workload. `P: ProviderBundle` (`Clone + Send + Sync + 'static`, `Providers` not required). Build it over the sim: `SimProviders::from_env(env)` (`SimProviders::new` is only for a hand-driven `SimWorld`: its task panics are not reported). Spawn only through `env.task()` (the boot scope a kill cancels) |
| Local code | `run_local(name, \|ctx\| fut)`: run a `!Send` future as a local task of the process, return its answer |
| Identity | `my_ip()`, `client_id()`, `client_count()`, `peer(name)`, `peers()` |
| Topology | `topology()` → `WorkloadTopology { groups, ips_in_group, group_for, my_group, peer_by_name, all_process_ips, ips_tagged, tags_for, my_tags, my_locality, locality_for, peers_on_my_machine, ips_in_domain }` |
| Lifecycle | `shutdown()` (a `CancellationToken`), `crash_self(kind, Option<Duration>)`, `self_crash() -> SelfCrash` |
| Deployment | `deployment() -> &Deployment { spawn(group), spawn_in(group, DomainSpec), spawn_group(name, count, factory), retire(ip), version() }`; refuses from a process; topology queries read the live `Membership` |
| Shared state | `state()` → `StateHandle { publish(key, v), get::<T>(key), contains(key) }` |
| Observation | `faults()` → `FaultHistory` (the seed's faults typed: `records() -> Vec<SimFaultRecord { time_ms, event, scripted }>`, `count(\|record\| ..)` (over a copy), `wipes(ip)` (`storage_wipe` records), `last_wipe_ms(until)`, `disk_failures(ip)`, `full_disk_writes(ip)` (`write_kind == WRITE_FULL`), `boots(ip) -> Vec<Boot { started_ms, ended: Option<BootEnd { at_ms, kill: Option<ProcessKillKind> }> }>` (a process started with the seed boots at 0; `kill: None` = its `run` returned, `process_exit`, or it was retired), `is_down(ip)` (a grace period counts as up), `down()`; reset per seed), `observability()` (a `TraceQuery`), `disk_counters(ip)`, `system_samples(ip)`, `slowness(ip)`, `tap_network(NetworkTap)` (every delivery of stream bytes, as `DeliveredBytes { connection, sender, from, to, bytes }`; runs under the world lock, must not call back) |
| Metrics | `metrics::<S>()`, `metrics_handle()` |

## SimulationBuilder

```rust,ignore
let report = SimulationBuilder::new()
    .processes(3, || Box::new(Node::default()))              // group 0 on 10.0.1.{1..3}
    .tags(&[("role", &["leader", "follower"])])?             // round-robin over the last group
    .workloads(WorkloadCount::Fixed(2), |i| Box::new(Driver::new(i)))
    .enable_chaos([
        Chaos::Network(ChaosMode::Swarm),
        Chaos::Storage(ChaosMode::Swarm),
        Chaos::Attrition { config: attrition, mode: ChaosMode::Swarm },
    ])
    .chaos_duration(Duration::from_secs(60))
    .invariant(NoSplitBrain::new())
    .run()?;
if report.is_failure() { report.eprint(); std::process::exit(1); }
```

| Method | Note |
|--------|------|
| `processes(count, factory)`, `cluster(LocalityConfig, factory)` | `count`: `usize` or `RangeInclusive<usize>`. One call per role. |
| `tags(&[(key, &[values])]) -> Result` | Over the last group. |
| `workload(w)`, `workload_factory(f)`, `workloads(WorkloadCount, f)` | At least one is required (else `InvalidConfiguration`). Exploration and `check_determinism` need a factory. |
| `enable_chaos([Chaos..])` | `Network(mode)`, `Storage(mode)`, `Attrition { config, mode }`, `Outage { config, mode }`, `BuggifyKnobs`, `Cpu(mode)`, `Clocks(mode)`, `GrayFailure { config, mode }`, `Pause { config, mode }`. |
| `chaos_duration(d)` | Required by `fault_factory`. Exactly at its end, also in a quiet run: recovery mode. |
| `chaos_until_run_ends()` | Chaos ends when the last `run()` returns (`chaos_duration` is the cap); `check()` runs on live processes after the cutoff. `chaos_ended_at()` gives the cutoff. |
| `chaos_rounds(rounds, quiet_gap)` | Several chaos windows per run, each `chaos_duration` long with fresh injectors; a quiet gap after each but the last. Per seed: the count in `rounds`, each gap in `quiet_gap` (drawn last, only with the option). A gap stops every fault source and keeps the configuration; at its end every shard must be back within its rule (the next window waits, at most one more gap, for the first records of a shard declared just before). `chaos_window()` gives the current window's index. Needs `chaos_duration`; refused with `chaos_until_run_ends`. |
| `fault_factory(\|\| Box<dyn FaultInjector>)` | Custom injector per run. |
| `network_fault_mask(m)`, `storage_fault_mask(m)` | Remove families after the draw. |
| `tune_network_chaos(\|c\| ..)`, `tune_storage_chaos(\|s\| ..)` | Edit the sampled profile of an enabled surface after the buggify knobs, before the masks, in call order; a tune must not draw randomness, and setting a rate overrides the swarm coin. Reaches what no profile samples (shorn writes, barrier violations at 0.0 in every profile). |
| `faults(GroupFaults)` | On the last group: who gives its rule. `Random` (default, nothing to protect), `Static(Keep::Majority)` (the harness, once: the group is one shard `group <name>`; a wiped copy stays lost for the run), `Dynamic` (the code, with `shard!`; each machine held with `Keep::All` until a declaration names it; also a machine the group spawns later unless a call named it first; a machine a later call leaves out of every shard is a spare; a declared member that names no address fails the run, `ShardCounts::unresolved`). |
| `only(&[Kind])` | On the last group: the kinds the fault engine may use (`moonpool_sim::engine::Kind::{Reboot, Stop, Wipe, Damage}`). Without `Damage` the group's disks take no storage fault of any family. `.only(&[])`: no engine fault. The network is not affected. |
| `swarm_operations()` | Per-seed operation subsets; test with `swarm_op_enabled(op_id)`. |
| `buggify_activation(chance)` | The chance that a buggify site (`buggify!`, `buggify_knob!`, `hint!`, and the simulator's own: short reads and writes, connect failures, `Chaos::BuggifyKnobs`) is active in a seed, default 0.5. `0.0` for a run that a person watches (`live()`): no site fires by itself, `set_activation` and the fault injectors still work, `is_simulated()` stays true. Not for a campaign. |
| `link_latency(cfg)`, `tcp_send_window_bytes(n)`, `accept_backlog_capacity(n)`, `udp_receive_buffer_bytes(n)` | Deployment shape. Defaults none, 64 KiB, 128, 212,992. |
| `max_spawns(n)` | Cap on processes workloads spawn per run through `ctx.deployment()`. Default 16. |
| `seed_plan(\|plan: &mut SeedPlan\| ..)` | Once per seed, before the groups resolve: `set_count(group, n)` replaces a `.processes()` group's draw, `calm(group)` drops its outages, `publish(key, u64)` lands in `ctx.state()`. |
| `spawnable_group(name)` | Declare a group a workload starts later with `spawn_group`, so a `GrayFailure` or `Outage` may name it (else refused as unregistered). A gray window on it picks its victim when it starts. Draws nothing. |
| `invariant(i)`, `invariant_fn(name, \|q, t\| ..)`, `trace_level(level)` | Invariants run after every step. |
| `metrics_factory(\|ip\| Arc<S>)` | App metrics in the report. |
| `set_iterations(n)`, `until_coverage_stable(10, 1000)` (default), `set_debug_seeds(seeds)`, `run_time_budget(d)` (1 h), `wall_clock_budget(d)` (stop between seeds; `report.wall_clock_budget_spent`), `corpus_file(path)` (replay seeds first, write the seeds that grew coverage, keep the corpus seeds not replayed; `report.corpus_seeds`) | Campaign control. |
| `enable_exploration(ExplorationConfig)`, `record_exploration_tree()`, `replay_timeline(seed, recipe)`, `check_determinism()` | Exploration, replay, canary. |

`campaign::run(jobs, || SimulationBuilder::new()..)` runs the campaign on `jobs` threads (`campaign::cores()` for the machine) and returns one report: same seeds, verdicts, counts and order as `run()` with the same `base_seed`; the closure runs once per thread. `InvalidConfiguration` for `jobs == 0` and, with more than one job, for `until_coverage_stable` (the default: call `set_iterations`), exploration, `corpus_file` and a `workload` instance (use `workload_factory`). `report.jobs` and `report.elapsed` give the thread count and the wall-clock time; the wall time in `metrics` adds up the threads.

`campaign::main([Run::new("name", || SimulationBuilder::new()..)]) -> ExitCode` is the `main` of a simulation binary. `Run`: `.must_reach([msgs])` (each must be `report.reached`), `.check(|report| -> Result<(), String>)` (an added judge), `.verdict(..)` (replaces `report.exit_code()`, for a planted bug), `.canary(n)` (n seeds run twice after the run). Flags: `--run NAME` and `--seed S` (both may be repeated), `--seeds N`, `--base-seed S`, `--jobs N` (default: every core, 1 for a campaign that needs one thread), `--canary N` (0 for none; with `--seed`, 1 checks determinism of the replay), `--budget SECONDS`, `--report-json PATH`, `--help`. A red run prints the replay command of each failing seed and does not stop the next run. Exit code 0 passed, 1 red, 2 wrong command line (an unknown run name too) or refused configuration. Coverage, `must_reach` and `check` do not judge a `--seed` replay.

No builder method accepts a `NetworkConfiguration` or `StorageConfiguration`. Without `Chaos::Network` the network has no faults (`NetworkConfiguration::without_chaos()`: default latencies, chaos disabled). Network failures follow TCP: a killed process's bytes on the wire still land and its RST follows them through latency and partitions; a host that lost power (`RebootKind::Crash`) sends nothing and answers the peer's next segment with an RST; a socket that its application closed answers later data with an RST, so the peer's next write fails: `BrokenPipe` when the FIN landed first (the unread reply and the EOF stay), else `ConnectionReset`; a hung connect fails with `TimedOut` after 127 s; a refused one is `ConnectionRefused` or `HostUnreachable`; a random close of the receive side reads as `ConnectionReset`, never EOF; the black-hole family also drops idle connections in simulated time (`idle_drop_rate`). UDP sockets use the same links, and nobody repairs a loss for a datagram: the datagram-loss family drops it (`datagrams.loss_probability`), a partition loses it (it only stalls a stream), a full receive queue loses it; two families of their own deliver it a second time (`datagrams.duplication_probability`) or out of order (`datagrams.reordering_probability`), late by a draw of `datagrams.lateness`; clogs, bit flips and latency apply as to a stream; a program that sends no datagram draws nothing for them. Random partitions pick victims by `PartitionStrategy` (one of nine per sampled seed): `Random`, `UniformSize`, `IsolateSingle`, `IsolateZone`, `IsolateDatacenter`, `AsymmetricSend`, `AsymmetricRecv`, and the partial ones `Bridge` (two sides cut, one bridge node reaches both) and `RandomPairs` (each pair cut with probability 1/2, drawn independently). Without `Chaos::Storage` storage has no faults.

## SimulationReport

| Field | Meaning |
|-------|---------|
| `iterations`, `successful_runs`, `failed_runs`, `seeds_used`, `seeds_failing`, `seeds_stalled`, `failure_causes`, `seed_violations` | Campaign outcome; `failure_causes` maps each failing seed to its errors, and `seed_violations` to the message of each always-assertion its own run violated (an exploration timeline's violations are only in `assertion_violations`). `is_failure()` is true when a seed failed, an always-assertion was violated, or assertion slots were dropped. `exit_code()` is 1 also on a coverage gap or a `convergence_timeout`; the default verdict of `campaign::main`. A stall guard that triggers shutdown fails the seed (`seeds_stalled`), also when its workload is lost. `failed_seeds: BTreeMap<u64, FailedSeedReport { first_violation: Option<FirstViolation { message, time_ms }>, regimes, fault_counts, last_faults }>`: each failing seed's fault story, printed under its cause line (the last 8 faults at or before the first violation). `fault_census: BTreeMap<String, FaultTally { seeds, total }>` over the root seeds (faults only: a restart, a healed partition or another repair is not counted), by census key (kind, or `storage_write_fault(eio)`-style with a sub-kind, `storage_crash_sectors(damage)` for lost/latent/shorn sectors, `(rollback)` for kept-old only, `scripted <key>` for a harness injection: its entry has `scripted = true` and it strikes no family); `families_never_struck: BTreeMap<String, u64>`: families (`network: x`, `storage: x`) on in some seed that never struck, with the seeds that had them on (shaping families `clock_drift`, `buggified_delay`, `pair_latency` never listed). Printed as the **Faults** section. |
| `assertion_results`, `assertion_details`, `bucket_summaries`, `assertion_violations`, `coverage_violations`, `dropped_assertion_allocations` | Assertion accounting. `report.reached(msg)`, `report.stats(msg)` and `report.site(msg)` find one site by the hash of its full message (a result name is cut at 63 bytes). With `.require_declared_sites(["my_crate"])` (and `.exempt_declared_sites([..])`) every literal-message assertion site of those modules gets a slot before seed 1, so a site no seed reaches is reported as "never reached". |
| `saturation: Option<SaturationReport { signal, edges_covered, edges_total, sometimes_hit, sometimes_total, plateau_seeds }>`, `convergence_timeout` | How `UntilCoverageStable` stopped. |
| `exploration: Option<ExplorationReport { total_timelines, expansions, edge_expansions, discoveries, bugs_found, bug_recipes, max_active_workers, sancov_edges_total, sancov_edges_covered, converged, per_seed_timelines, timelines }>` | Exploration. `timelines` is empty unless `record_exploration_tree()`: then each `ExploredTimeline { seed, recipe, failed, discoveries }` in run order. |
| `metrics`, `individual_metrics`, `app_metrics`, `run_id` | Timing and application metrics. |

`report.eprint()` prints it. `success_rate()`, `average_wall_time()`, `average_simulated_time()`.

## Assertions

| Macro | Role |
|-------|------|
| `assert_always!(cond, "msg" [, { "k" => v }])`, `assert_always_or_unreachable!` | Invariant. Violation fails the seed. |
| `assert_sometimes!(cond, "msg")`, `assert_reachable!("msg")`, `assert_unreachable!("msg")` | Coverage. First pass is a discovery. |
| `assert_always_{greater_than, greater_than_or_equal_to, less_than, less_than_or_equal_to}!(val, thresh, "msg")` | Bound. Watermark for reporting only. |
| `assert_sometimes_{..}!(val, thresh, "msg")` | Depth. Watermark improvements guide the explorer. |
| `assert_sometimes_all!("msg", [("a", a), ("b", b)])` | Facts that must coincide. Frontier advances guide. |
| `assert_sometimes_each!("msg", [("phase", p)], [("quality", q)])` | Per-identity coverage. At most 6 keys, 256 buckets. No contract. |
| `reachable!("msg")`, `sometimes!(cond, "msg")` | Probes from `moonpool-assertions` for libraries. |

Limits: 8192 sites, 256 buckets. Only sometimes-style assertions create discoveries. Full table: [Assertion Reference](./appendix/01-assertion-reference.md).

## Invariants and Traces

```rust,ignore
tracing::info!(target: "raft", term, leader = %my_ip, "leader_elected");   // emit, in process code

impl Invariant for NoSplitBrain {
    fn name(&self) -> &'static str { "no_split_brain" }
    fn observe(&self, q: &dyn TraceQuery, _sim_time_ms: u64) {
        for e in q.since("leader_elected", &self.cursor) {       // cursor: Cell<usize>
            let term = e.u64("term"); let leader = e.str("leader");
            assert_always!(.., "one leader per term");
        }
    }
    fn reset(&mut self) { .. }                                    // per seed
}
```

Capture rule: INFO and above, constant message, inside a process or workload task. `TraceEvent { seq, time_ms, source, target, level, name, fields }` with `u64`, `i64`, `f64`, `bool`, `str` accessors. `TraceQuery { len(name), since(name, &cursor), snapshot(name), names(), total() }` (`total()` counts every captured event: skip a step where it did not change). Sim faults appear as `"sim_fault"` events with a `kind` field (`disk_stall`, `disk_throttle`, `connect_failed`, `connect_hang`, `datagram_lost`, `datagram_duplicated`, `datagram_reordered`, `datagram_corrupted`, `slowness_changed`, `storage_short_transfer`, `storage_dir_entry_lost` and `storage_mutation_discarded` included; `storage_read_fault` has `read_kind`, `storage_write_fault` `write_kind`; `chaos_families` and `chaos_regimes` once per seed name what the seed has on; the datagram families come in a `chaos_families` of their own with the first datagram). `init_sim_tracing(Level)` in a binary's `main`.

## Buggify and Hints

| Macro | Effect |
|-------|--------|
| `buggify!()` | 25% at an active site (sites are active on half the seeds). |
| `buggify_with_prob!(p)`, `buggify_fault_with_prob!(p)` | `p` at an active site. The fault form is silent in recovery mode. |
| `buggify_named!("label", p)` + `set_activation("label", bool)` | Named sites a harness can mask. |
| `buggify_pick!(p, n)`, `buggify_range!(p, range)` | `Option<usize>`, `Option<u64>`. |
| `buggify_knob!(default, lo..hi)` | A knob value in range on some seeds (`moonpool-sim`). The first call of a site decides for the whole run. |
| `hint!("label")`, `hint!("label", p)` | A crash moment. The seed's first attrition regime draws the kind; the process takes the strongest kind from it down that the fault engine allows. Activation is keyed by the label, so `set_activation("label", true)` forces it for a seed. |
| `shard!(name, keep = Keep::Majority, members = a)`, `shard!(name, members = a, next = b)`, `shard!(name, sets = [a, b, c])`, `shard!(name, gone)`, each with an optional `epoch = e` last | The code declares which machines hold a whole copy of `name`. Each call is the whole truth: the last call wins, but a call whose `epoch` (`Into<u128>`) is below the highest the shard saw is dropped (`ShardCounts::stale`). With `sets` every set must keep its copies. `moonpool_buggify::run::with(\|s: &mut T\| ..)`: one value per type for the code's own memory, fresh each run, inert in production. The first call gives `keep` (`Keep::{Majority, AllBut(k), All, AtLeast(k)}`), later calls keep it. `next` is a move in progress: both sets must keep their copies. `members`: any iterator of `&str`, `String`, `IpAddr` or `SocketAddr`. Inert outside a simulation (arguments not evaluated). |
| `cpu_charge(Duration)` | Explicit CPU work under `Chaos::Cpu`. |

All are no-ops in production. `moonpool-journal` shows the pattern: a `hint!` between a commit's two durable writes (entries, then hint records), one before its metainfo, and one after a new file pair is written and before its directory is synced (the windows inside each durable write are named by the simulated `write_at_durable`, "storage: durable write landed, not synced").

## Chaos Configuration

| Type | Construction |
|------|--------------|
| `Attrition` | `{ prob_graceful, prob_crash, prob_wipe, recovery_delay_ms: None (1–10 s), grace_period_ms: None (2–5 s; a grace still running at the chaos end is cut short), interval_ms: None (1–5 s between rounds; Swarm scales it 25–200 %), scope: AttritionScope::PerProcess }`. All weights zero: never reboots. Each `Chaos::Attrition` entry is one injector over every live process; the fault engine decides who may go down. |
| `Outage` | `Outage::groups(["acceptors"])`: probability 1.0, start 0–10 s, down 1–10 s, no straggler. A victim whose crash the fault engine refuses goes down as a kill that keeps the page cache; only a victim the engine may not reboot at all stays up. A victim still shutting down gracefully loses power with the rest. |
| Fault engine | `moonpool_sim::engine::Engine`, one per run behind the shard book. A copy is lost when its machine is stopped (hold-down `FaultContext::crash`, self-crash with no delay, retired), has a wipe decided (an admitted wipe that a later `shard!` call needs the copy of is cancelled: `Engine::wipe_cancelled`, the kill lands as a crash), is empty (after a wipe, or added by a call to a shard whose records the code names with `record!`: until a record of the shard lands on its disk; for a shard with no record: until a `shard!` call adds it back after a call that dropped it, restating it refills nothing), is damaged on disk (a damaged byte no record names, a failed disk, a lost directory entry), or has a crash decided while dirty (unsynced bytes or directory entry). With no `record!`, a copy is the machine's whole disk: damage costs every shard the machine holds. `record!(shard, id, [(path, bytes), ..])` said before a write puts keys on its bytes; a damaged key costs one record (`Fault::Record(ip, shard, id)`), not the copy (rules: key lives with its bytes, and a key the code takes away (overwrite, truncate, delete, rename, a new declaration) retires its location, not damaged; no key costs the directory's shards or the machine; a location is bad when damaged, or never landed and not retired; a second bad location of a declaration costs the copy; last complete declaration per store is the copy, a retired location blocks older ones; a declaration again adopts the same record's keyed bytes it covers, and its owner's next write there keeps the key; `record::Location::kept(path, bytes)` in a declaration = bytes the code keeps and does not write again: it holds the record from then on (no crash abandons it), and a part there that never landed, or all of it, is damage of that record by an act of the code, until it is written again; a declaration whose process crashes, is wiped or exits before it lands, or that a crash tears, is abandoned (its keys count as no key, but damage in a directory with abandoned keys alone costs their shards, not the whole machine; a fault under a decided crash, or a lost directory entry, pays the worse of the keys now and the keys of the last sync); an end of a boot with no crash (kill that keeps the page cache, a grace's kill, restart in place) is judged for the declarations it abandons and does not happen when refused; never received counts as kept; unreadable costs its 4 KiB page). A crash is priced with the writes it cuts in flight, old or new: a dirty sector that held nothing durable (past the durable end, or durable zeros with no key) costs nothing when torn and keeps no key of the lost write, unless its run of dirty sectors, or a declaration keyed on it, also covers a sector that held something durable; a latent fault on such a fresh sector is judged apart when the crash lands (refused: the sector loses its bytes; `SectorResolution::held`), as the loss of the whole copy of each shard keyed in its directory as soon as one declaration of the machine is keyed on a fresh sector and another unsynced one (the crash can lose one and keep the other: a torn declaration); a write in flight is priced whole; damage past a truncation that no sync covered is priced, because the crash can bring the length back; a failed writeback keeps the file length; a write a failed writeback stranded in the cache counts lost (also in `record_damage`) until the code writes those bytes again; a fault while a crash of its machine is decided is priced with the crash; a fault mark past the durable end is priced as if a crash kept the unsynced length. Helical example `sim-helix`: every node holds a damaged record at once, each record damaged on one node at most. `moonpool-journal` declares each put (`Key::record_id` = identifier: the position, or a 64-bit FNV-1a hash of a byte key; hint record, key-area copy of a key over 56 bytes, entry) when `JournalConfig::shard` names its shard; its scrub also rewrites rotted padding of hint blocks (`Scrub::padding_repaired`), never a data block, and notes damage only a merge removes, rot in the padding after any entry included (`Scrub::stale`, `Journal::holds_stale_damage`: merge until false; the merge rolls the active pair when it holds it, and the deleted files are off the disk when it returns); an open rewrites each tail batch's hint region and declares each live record of it again, a record with a damaged entry too (a journal that only claims copies declares again just the damaged entries). Test accessors: `SimWorld::record_copies(ip)` (`RecordCopy`), `record_damage(ip)` (`RecordDamage::costs_copy_of`; `damaged` = the program may find it damaged, `reads_wrong` = a read surely shows it: judge a claim "my store is whole" against that one), `record_at(ip, path, offset)`; also on `SimStorageProvider` and `FaultContext::record_copies` / `record_damage`. A record damage is judged as if the rest of the copy were whole (the copy can come back). A copy on a machine that is down or going down is not lost, but counts for the next fault only when that fault is damage the shard repairs (`Fault::Damage` / `Fault::Record`, `repairs = true`); a wipe, a stop, a reboot and damage on a `repairs = false` shard count only copies that run, and a paid crash counts for nothing. Rule: every set of every shard keeps what its `Keep` needs, for whole copies and for each record. Faults on a lost copy cost nothing, except those that turn damage into a loss: a copy lost only to damage can heal, so a wipe (every shard of the machine), damage on an already damaged copy of the shard, and a reboot of a damaged copy that holds unsynced writes must leave each set with the copies that can heal (not stopped, not wiped, not ruined: `Copy::ruined`, the disk shows two bad locations of one declaration or a lost file of its keys, `RecordDamage::ruined`) that `Keep` needs, also when the set is already below its rule. `record::claim(shard, path)`: the file holds the machine's copy of a shard with no record yet (moonpool-journal claims its meta file, for `JournalConfig::shard` and each of `JournalConfig::claims`, shards it is a whole copy of; with no `shard` named, each entry is then a record with no shard, which counts for each claimed one); one file may be claimed for several shards (a store two shards count), each claim adds its shard; `record::claim_family(prefix, path)` claims the file for every shard whose name starts with `prefix`, also one declared later, on the machines that shard names (one per caller or per call; `JournalConfig::families`) (when the last shard of the family ends there, the damage and the lost names that the store shows then cost no other shard of the machine; a new fault on a store with no damage costs every shard there, as before the first shard of the family); damage with no key in the directory of a claimed file costs the claiming shards, not the machine, also while that directory holds no record; a wipe drops claims. `record::give_up(directory)`, said before the first delete of a store the code drops: no file there holds a copy any more (a crash that cuts the deletion leaves a lost copy, not a whole one; damage in the files left there that names no shard, and such a file whose name a crash took, alone or with the directory, costs no other store of the machine; a file created there later, or opened again with no damage, has its price), until the next claim or `record!` in that directory, or a rename of a file with a record into it; `moonpool_journal::destroy(&provider, dir)` says it and deletes the journal so that a cut deletion never opens as a shorter journal. A lost directory entry costs each shard keyed or claimed in its directory, or by a file lost there (a lost directory: by any file that was in it, at any depth, and every shard of the machine when a directory in it names none; a directory that held no file: nothing on a disk with a record or a claim, else until the first one there; it stands for every name lost in it and shares no owner with the entries lost beside it), at any time since the loss (a family claim: also a shard declared later; none so far: every shard of the machine); it stops once a file has the name again, once the code creates the directory again, or once the code deleted every keyed or claimed file the crash left there, the directory is empty and synced, and the disk holds no other key or claim of those shards (the copy is then empty). On a machine held for a `Dynamic` group (no declaration named it yet), damage to any record, of any shard, costs the hold its copy. Attrition chooses: per round a kind, then a live process among those the rule allows (`Engine::aim` -> `Aim { faulted, moving, cost: Free|Copy|Edge }`), each at its strongest allowed kind, weighted (takes the drawn kind x4, faulted, moving; edge rounds weigh `Cost`); per seed drawn: edge-round share 0/30/60/90 % (takes a wipe), quorum-round share 0/5/15/30 % (reboots all but needs-1 of a set, `Engine::quorums`), recovery-strike share 0/10/30/60 % of process rounds (the victim is struck again 0-500 ms after its restart). Refused (scripted, hints, storage): wipe becomes crash, crash becomes a kill that keeps the page cache, hold-down becomes a restart in place, `crash_for` and an outage victim become a kill that keeps the page cache (skipped only when no reboot is allowed), a storage fault does not land (its draw still happens). Graceful reboots, kills that keep the cache and restarts in place are judged only for the declarations they abandon and the records that a short write left half written (refused: no reboot); self-crashes are not judged (they are recorded); a failed write, sync, directory sync, writeback (reported at the next sync), a write or `allocate` that meets a full disk (`ENOSPC`; refused, on an immune machine or for a dropped future: the growth fits) or a random unreadable page is judged when drawn at the price of the crash it may cause, a crash over unsynced writes in every copy of the machine (`Engine::check_crash_error`: the code writes until the kill lands, and can repair or fill a lost copy by then, so each copy counts as whole; only a damaged copy of a `repairs = false` shard stays lost) (refused: it does not land, so a group without `Reboot` gets none; admitted: `Engine::crash_paid`, no other fault counts on the machine's copies until its crash lands, it restarts or the code records a fault there, it holds its room until then, and a self-reboot is then the engine's loss, not the code's, except in a shard whose `shard!` before the landing asked for more copies, so that its rule needs the machine again; a self-stop is the code's own; a copy a write makes dirty after a crash the code decided itself (not paid) is the code's own loss; targeted injections are not judged so). A misdirected read leaves the keyed bytes it asked for damaged until rewritten or until the boot ends, also on a machine that no shard names now (a record of a `repairs = false` shard that keeps its copy: only until the program reads it right; all asked bytes, for good, when it costs a `repairs = false` whole copy; in a file of no store, when they hold no record, only until the program reads them right, writes them, or ends its boot). Wrong reads for some boots (`corrupt_reads`, `StorageFault::WrongReads`) are priced as rot while they last; then the copy counts again, except a `repairs = false` copy that was lost when the program read them. A record that holds others (`record!(.., stands = Stands::For(ids))`, `Batch::put_for` in `moonpool-journal`: a snapshot of deleted slots) costs the machine each of them while it is damaged; `Stands::AsBefore` for a rewrite. Wrong bytes with no record cost a `repairs = false` copy nothing, except when a fault that is no crash damages a file of no store (the manifest of a machine: every shard there pays, until the code writes the bytes again and syncs them, or its directory is a store that no crash can take away), in two files that share a declaration (the data and hint files of a journal pair: damaged empty space in both looks like a lost batch), and beside a cut declaration (a journal's torn last batch: a boot ended before it was written, a crash or a failed writeback took its bytes back, the disk refused its write, its file closed halfway): there, in each other file that shares a declaration with its file (the header of the pair names both), until a record is durable in files created later in the directory. `record::unit(|| [(path, bytes), ..])`, said just before the first write of a batch that spans files, follows the batch where no key shows the cut (a tombstone; whole entries with no hint written): once a part is torn (some of its bytes there and others not, or garbage from a crash), wrong bytes with no record cost a `repairs = false` copy in the file beside it, from the start of the unit there to the end of the file; a whole part and a part with nothing there tear nothing; the end of a boot that can tear it pays for such damage already there, and beside a part torn before also for what it tears itself; same fence. Code that read one part whole and writes the other again (an open that puts hints back) says the unit again with `Location::kept(path, bytes)` for that part: it counts as whole, and the bytes of it past the end of the file are no part of the unit any more. The files of a unit stay linked: wrong bytes with no record in both cost the copy. `record::grow(|| [(path, zeros), (other, beside)])`, said just before a file grows with zeros for a later unit: garbage there (a crash, or a failed write whose length stays) costs the copy together with wrong bytes on `beside`, and zeros there in part cost nothing. Network faults are not judged. `ctx.shards()` / `FaultContext::shards()`: `get`, `names`, `events`, `counts` (`ShardCounts`), `slack(name)` (reads the disks first), `lost(name)` (the machines whose copy is lost now, disks read first), `reports()` -> `ShardReport { room: [Duration; 3], admitted, waited, declared_by, runs_declared_by_several }` (also `SimulationMetrics::shards`, printed summed). Checks (red): after each step no set below its rule once the copies the code lost itself (self-crash, retire, a copy listed empty or damaged, a declaration) count as kept. Each lost copy and record keeps who lost it until it is back: judged (an admitted fault, or an act of the code the rule had room for), the code (an act with no room left), nobody (damage a disk shows that no fault admitted: `corrupt_bytes_unjudged` and the world injections, which read the disks before and after). A declaration that takes a set into an unexplained breach turns the judged losses of that set into the code's, never those of nobody; the code's cause ends with its breach (`Engine::unexplained_breaches`; disks read every 100 ms, before each judgement, and at a `shard!` that changes a term, not at one that repeats the same terms); at the end of the quiet tail every shard back within its rule (before `check()`, or after every `check()` when `check()` runs on live processes with `chaos_until_run_ends`). `Keep::Majority.needs(0) == 0`; a retired process leaves its group's shard. `resolve_names(ScriptedResolver)`. Hand-driven: `sim.install_shard_book(&machines)`. |
| `GrayFailure` | `GrayFailure::new(max_slow)`, `.victims(GrayVictims::group("x"))` (or `Any`, `tagged(k, v)`): window 0.3–1.0 of the chaos window, cpu 10–1000, disk 5–100, network 2–20, `GrayKinds::ALL`. Overlapping windows on one machine: the largest factor of each kind holds. A disk that gets faster (window end, recovery) drains its queued operations at the new speed. |
| `Pause` | `Pause::new(max_paused)`, `.victims(GrayVictims::..)`: every `interval_ms` (500–5000) one process with a live task freezes, `short_ms` 10–1000 or, with `long_probability` 0.25, `long_ms` 1000–10000. No task of it runs; memory, disk, timers go on; woken tasks run at once at the end. Not judged by the fault engine. Kill and recovery end it. `FaultContext::pause(ip, d)`, `is_paused(ip)`; `SimWorld::pause_process`. Swarm: one coin. Fault kind `process_pause`. |
| `CpuModel` | Drawn per seed under `Chaos::Cpu`; `SimWorld::set_cpu_model` by hand. |
| `ClockModel` | Drawn per seed under `Chaos::Clocks`: per-boot `now()` from a random epoch, per-machine rate on `now`/`timer`/`sleep`/`timeout`, per-machine `wall_clock()` offset up to `max_wall_offset` (1 s), and with a chaos window wall-clock steps toward a target within ±5 s (`wall_clock_step` fault, `SimWorld::step_wall_clock`; recovery steps back to the offset). `TimeProvider::wall_clock()` is time since the UNIX epoch, from `WALL_EPOCH` (2026-01-01) in simulation, not monotonic. Workloads keep world time. `SimWorld::set_clock_model` by hand. |
| `NetworkFaultMask`, `StorageFaultMask` | `all()`, `none()`, `.with(f)`, `.without(f)`. `NetworkFault::{Clog, Partition, BitFlip, RandomClose, ConnectFailure, ClockDrift, BuggifiedDelay, PairLatency, BlackHole, DatagramLoss, DatagramDuplication, DatagramReordering}`. `StorageFault::{Corruption, ReadEio, WriteEio, Misdirect, PhantomWrite, SyncFailure, ShortTransfer, DirEntryLoss, CrashDamage, Degradation, DiskFailure, DroppedMutationDiscard, WritebackError, WrongReads}`. `ALL`, `name()` (snake_case); `NetworkFaultMask::of(&chaos)`, `StorageFaultMask::of(&config)`, `.names()`. The world records the seed's families as a `sim_fault` with `kind = "chaos_families"`. A dropped write, sync or `set_len` future still lands at its scheduled time (as on Tokio and io_uring) unless `dropped_mutation_discard_probability` discards it whole. A dropped read is cancelled. |
| `FaultFocus` | `FaultFocus::new().background(0.0).spot(path, bytes, 8.0)`; a journal names a key's bytes with `Journal::layout(key).await` (`Layout { id, record, key: Option<Region>, entry }`, each a `Region { path, bytes }`). |
| `LocalityConfig` | `LocalityConfig::new(datacenters, zones, machines, processes)` with `cluster(..)`. |
| `ExplorationConfig` | `{ workers: 0, max_runs_per_seed: 512, branching_factor: 4, max_frontier: 1024, max_recipe_len: 64 }`. |

Every default and range: [Configuration Reference](./appendix/03-configuration.md). Every fault: [Fault Reference](./appendix/04-fault-reference.md).

## FaultContext (custom injectors)

```rust,ignore
#[async_trait]
impl FaultInjector for Partitioner {
    fn name(&self) -> &str { "partitioner" }
    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        while !ctx.chaos_shutdown().is_cancelled() {
            if let Some(ip) = ctx.reboot_random(RebootKind::Crash)? { .. }
            // A sleep the end of the run cuts returns SimulationShutdown:
            // `?` stops the injector, and the seed does not fail.
            ctx.sleep(Duration::from_secs(5)).await?;
        }
        Ok(())
    }
}
```

| Group | Methods |
|-------|---------|
| Reboots | `reboot(ip, kind)`, `reboot_with_delays(..)`, `crash(ip)`, `crash_for(ip, down)`, `restart(ip)`, `reboot_random(kind)`, `reboot_tagged(..)`, `reboot_machine(..)`, `reboot_domain(..)`, `dead_count()`, `is_dead(ip)`. A kill with no grace lands one scheduler tick after its decision; a change to the disk that the process submits in that tick parks and never lands. |
| Network | `partition(a, b)`, `heal_partition(a, b)`, `is_partitioned(a, b)` |
| Storage | `durable_bytes(ip, path)`, `corrupt_bytes(..)`, `corrupt_reads(ip, path, bytes, boots)` (wrong until `boots` restarts or a write, then right again), `fail_file_with_eio(..)`, `clear_file_eio(..)`, `set_disk_capacity(ip, Option<DiskCapacity>)`, `disk_space(ip)` |
| Slowness | `set_slowness(ip, Slowness)`, `slowness(ip)`, `cpu_model()` |
| Topology | `process_ips()`, `group_registry()`, `ips_in_group(name)`, `machine_registry()` (live, owned copies), `membership()`, `membership_version()` |
| Misc | `state()`, `random()`, `time()`, `sleep(d)`, `chaos_shutdown()` |

Any `Err` from `inject()` other than `SimulationShutdown` fails the seed.

## Exploration

```rust,ignore
.workload_factory(|| Box::new(Driver::default()))
.enable_exploration(ExplorationConfig { workers: 0, max_runs_per_seed: 2400, branching_factor: 4, max_frontier: 512, max_recipe_len: 32 })
```

`workers: 0` is deterministic and fork-free: use it in tests. `workers > 0` only in a standalone binary run through `cargo xtask sim run <name>`. Bugs land in `report.exploration.bug_recipes` as `BugRecipe { seed, recipe }`; replay with `replay_timeline(seed, recipe)`. `format_timeline` / `parse_timeline` convert `"151@8837201 -> 80@1293847"`. Guidance comes from sometimes-style assertions only. See [Multiverse Exploration](./part5-building-on-top/01-exploration.md).

## Low-Level SimWorld

For provider tests without the runner: `SimWorld::new_with_seed(seed)`, `new_with_network_config(cfg)`, `set_storage_config`, `set_process_storage_config(ip, cfg)`, `storage_provider(ip)`, `network_provider(ip)`, `time_provider()`, `step()`, `has_pending_events()`, `run_until_empty()`, `take_faults()`, `partition_pair(from, to, d)`, `corrupt_file(path, sectors)`, `fail_file_with_eio(path, sectors, EioTarget)`, `simulate_crash_for_process(ip, close_files)`, `set_fault_focus`. Drive a future with `sim.block_on(seed, future)`. It runs the future on a new executor and steps the world on `Pending`. Inside a `block_on` you already have, use `sim.drive(future).await`. `sim.settle(pinned)` polls without an executor.

## Staged Adoption

1. **Boundary.** Make the code generic over `P: Providers`. Replace every forbidden call ([Sim Compatibility Checklist](./appendix/06-sim-compatibility.md)). Run one seed with no chaos. Add `check_determinism()` and keep it green.
2. **Driver and oracle.** Write the `Workload` with a small reference model (`BTreeMap` of expected state, not a copy of the server). Reconcile ambiguous results: a timed-out write may have committed.
3. **Facts and invariants.** Emit `tracing` events for every protocol decision. Write cursor-based invariants for agreement, validity, persistence, prefix, client semantics.
4. **Guidance.** Add `assert_sometimes!` on every retry, timeout and recovery path. Add watermarks for depth. Keep bucket vocabularies coarse.
5. **Chaos.** Enable `Chaos::Network(Swarm)`, then `Storage(Swarm)`, then `Attrition`, then `Outage`, `Cpu`, `Clocks`, `GrayFailure`, `Pause`. Add `hint!` moments in storage code. Add `buggify!` at dangerous choices. Mask what the harness cannot observe.
6. **Campaign.** Keep the default `UntilCoverageStable`. Register the binary in xtask ([Running Simulation Binaries with xtask](./appendix/08-xtask.md)). Add exploration when a bug needs a sequence of rare events.
7. **Debug.** Pin the seed with `set_debug_seeds`, `set_iterations(1)`, `trace_level(LevelFilter::DEBUG)` (never above `INFO`: an invariant reads `INFO` events, so a red seed turns green at `ERROR`). Read the event trace. Fix the root cause. Re-enable chaos.

## Code to Read First

| Topic | File |
|-------|------|
| Invariant from traces | `crates/moonpool-sim/tests/leader_election.rs` |
| Process groups, tags, topology | `crates/moonpool-sim/tests/process_groups.rs`, `crates/moonpool-sim-examples/src/topology.rs` |
| Spawn and retire mid-run | `crates/moonpool-sim/tests/deployment.rs`, `crates/moonpool-sim-examples/src/operator.rs` |
| Swarm operations | `crates/moonpool-sim/tests/swarm_op_alphabet.rs` |
| Custom injectors, targeted faults | `crates/moonpool-sim/tests/scripted_faults.rs`, `targeted_faults.rs` |
| Hints, outages, self crash | `crates/moonpool-sim/tests/hint.rs`, `outage.rs`, `crash_self.rs` |
| Storage faults and crash model | `crates/moonpool-sim/tests/storage.rs`, `crates/moonpool-sim-examples/src/journal.rs` |
| CPU and gray failure | `crates/moonpool-sim/tests/cpu.rs` |
| Exploration | `crates/moonpool-sim-examples/src/maze.rs`, `crates/moonpool-wasm-demo/src/dungeon.rs`, `crates/moonpool-sim/tests/exploration.rs` |
| Metrics | `crates/moonpool-prometheus/tests/simulation.rs`, `crates/moonpool-sim-examples/src/metrics_service.rs` |
| HTTP (hyper is not deterministic: example only) | `crates/moonpool-sim-examples/src/axum_web/` |
| Determinism | `crates/moonpool-sim/tests/determinism.rs`, `determinism_canary.rs` |
| RPC campaigns | `crates/moonpool-rpc-sim/src/` |

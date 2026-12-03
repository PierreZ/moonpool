# Moonpool: Deterministic Simulation Framework

## Who owns the code
This codebase is yours: how it's built is your call, and you'll keep building
on it. When you work in a file, leave it better: merge repeated code, fix the
problems you find next to your change, and delete what your change makes
obsolete, in the same PR. Name every change in the PR description, the small
ones too, because the reviewer reads the diff against it.

What moonpool is for is Pierre's call: a deterministic simulation framework in
the FoundationDB tradition, with the book (`book/src/`) as its documentation of
record and paros as its main consumer. A change to that scope, or a new public
direction, is a proposal: write it in the PR or in an issue.

## Finishing work
Do not stop while you still owe work that was asked for. Carry on with work
that does not depend on an open question. When you meet an ordinary obstacle
(an error, a timeout, a failing tool, an empty result), diagnose it, then work
through it: wait and retry, fix the request, or use another tool. Stop only
when the task needs Pierre's input, or when the blocker is deliberate (access
that was withheld, a rule in this file), and say plainly what you found.

These steps need no approval: retry a command or a network call that is safe
to repeat; open, update and rebase your own PR; merge your own PR once every CI
job is green. These steps need Pierre's go-ahead: merging a release PR, a merge
on red CI, and a force-push or a delete on a branch you did not create.

## Writing for the reader
A PR description, an issue, a commit body and a final report are read by
someone who has not seen your tool calls or the files you opened. Put the key
points first. Use plain words and full sentences, and do not use a term you
made up during the work. Say what changed, why, how you proved it, and what is
next. Subagents (`.claude/agents/`) each cost a fresh context: use one for a
large or parallel job, and do a check of a few tool calls yourself.

## Environment & Commands
**Nix shell required**: `nix develop --command <cargo-command>`

**Remote environments** (`CLAUDE_CODE_REMOTE=true`, e.g. Claude Code on the
web): nix is not preinstalled. Install it via the Ubuntu package — the
DeterminateSystems installer's CDN is blocked from these sandboxes:

```
sudo apt-get install -y nix-bin || { sudo apt-get update; sudo apt-get install -y nix-bin; }
mkdir -p ~/.config/nix && echo 'experimental-features = nix-command flakes' > ~/.config/nix/nix.conf
export NIX_SSL_CERT_FILE=/root/.ccr/ca-bundle.crt   # the sandbox's egress proxy CA
```

(`nix-bin` ships nix 2.18, which doesn't enable flakes by default — the
nix.conf line turns them on so `nix develop` works against this repo's
flake.) Without nix, `cargo nextest`, the cargo toolchain pinned by the
flake, and the simulation binaries are unavailable, and local results will
not match CI.

**Validation**: All must pass before completing work:
- `nix develop --command cargo fmt`
- `nix develop --command cargo clippy`
- `nix develop --command cargo nextest run`

**Clippy pedantic is enabled**, and the whole workspace passes it with no
lint allowed (Pierre, 2026-11-19): no `#[allow(clippy::...)]` and no
`allow` entry under `[workspace.lints.clippy]`. Fix the underlying issue
(refactor the function, split the type, rename the variable, give an
`assert!` a message, etc.). When a lint is wrong for one item, write
`#[expect(clippy::<lint>, reason = "...")]` on that item, never wider, and
name it in the PR description. Today the one exception is the generated
gRPC module in `moonpool-sim-examples/src/tonic_grpc.rs`.

**Simulation binaries**: Managed via xtask:
- `cargo xtask sim list` — list all simulation binaries
- `cargo xtask sim run maze` — run binaries matching filter
- `cargo xtask sim run-all` — run all simulation binaries

**Debug testing**:
- Default: `UntilCoverageStable { plateau_seeds: 10, max_iterations: 1000 }` — runs adaptively until every `assert_sometimes!`/`assert_reachable!` has fired AND code coverage plateaus (real sancov edges under `cargo xtask sim run`; assertion-coverage fallback otherwise)
- Debug faulty seeds: `FixedCount(1)` with specific seed and ERROR log level

## Commit Messages
Follow [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/):

Format: `<type>(<crate>): <description>`

Types: `fix` (bugfix), `feat` (new feature), `build`, `chore`, `ci`, `docs`, `style`, `refactor`, `perf`, `test`

## Core Constraints
- Single-thread execution via the moonpool deterministic executor
  (`moonpool_sim::executor::Executor`, seeded-random task scheduling), but traits
  are Send-bounded so customer code can use `Arc<RwLock<…>>`, `DashMap` (with a
  fixed hasher, or never iterated: `DashMap::new()` uses `RandomState`), and
  `Arc<AtomicBool>` naturally. There is NO tokio runtime inside a simulation:
  a bare `tokio::spawn` panics at runtime — spawn via `ctx.task().spawn_task()`
  or `moonpool_sim::executor::spawn()`
- No `unwrap()` - use `Result<T, E>` with `?`; for `RwLock` poison, use
  `.expect("RwLock poisoned: prior task panicked")` (poisoning means a prior panic)
- Document all public items
- Provider traits use native AFIT (`async fn` in trait) with `Send + Sync + 'static`
  supertraits; trait declarations use `-> impl Future<…> + Send` to propagate Send
- Dyn-stored traits (`Process`, `Workload`, `FaultInjector`)
  use `#[async_trait]` (no `?Send`) with `Send + Sync + 'static` supertraits
- Use traits, not concrete types
- KISS principle
- **No LocalSet, no `spawn_local`, no `build_local`**: the executor runs on a
  single OS thread, but futures must be `Send + 'static`. The one exception is
  code written against the local traits (`LocalProviders`,
  `LocalTaskProvider`, for thread-per-core runtimes): it spawns `!Send` tasks
  with `spawn_local_task`, which `SimTaskProvider` runs on the same executor
- **No direct tokio calls**: Use Provider traits
  - Forbidden: `tokio::time::sleep()`, `tokio::time::timeout()`, `tokio::spawn()`,
    `tokio::select!` (entropy branch offsets — use `moonpool_sim::select!`)
  - Required: `time.sleep()`, `time.timeout()`, `task_provider.spawn_task()`

## Crate Architecture
```
crates/
├── moonpool/              - Facade crate; features: sim/tokio/hyper/prometheus/rpc
│                            (rpc-derive/rpc-tls).
├── moonpool-core/         - Provider traits (Time, Task, Network, Random, Storage) + core types.
│                            One feature per backend: `tokio-providers` (default) and, for the
│                            local (non-Send) traits, `compio-providers` (off by default).
│                            wasm-clean with all off.
├── moonpool-assertions/   - Antithesis-style assertion accounting (pure std, ZERO deps, wasm-able).
│                            Heap table by default; explorer overlays MAP_SHARED + a discovery hook.
├── moonpool-buggify/      - Standalone buggify!/buggify_with_prob! macros + state (pure std, ZERO
│                            deps, wasm-able). Inert by default; moonpool-sim installs its seeded
│                            RNG per run and re-exports the macros. buggify_knob! stays in sim.
│                            hint!("moment"): the code names a moment, the sim's HintSink decides
│                            (reboot under the seed's attrition regime, process = task owner).
│                            shard!(name, current = r1[, next = r2]): the code declares its
│                            replication; the sim's shard book and gate keep faults survivable.
├── moonpool-tla/          - Model-based trace checking (pure std, ZERO deps, wasm-able): a run's
│                            events as a TLA+ module, TLC as the judge (Trace, TraceCheck,
│                            Verdict). moonpool-sim's observability::tla builds the trace
│                            from the timeline. Needs `tlc` (nixpkgs tlaplus, in the dev shell).
├── moonpool-sim/          - Simulation runtime, chaos testing, buggify, assertions wiring.
│                            feature `exploration` (default ON) gates moonpool-explorer; without it
│                            the sim compiles to wasm32-unknown-unknown (with it too: the explorer runs in process there).
├── moonpool-hyper/        - hyper 1.x integration: runtime adapters (HyperExecutor/HyperTimer),
│                            HyperIo, TowerToHyperService, ReconnectingChannel, H2Server. Generic
│                            over `P: Providers`; features `client`/`server` (both default on).
│                            Facade exposes it as `moonpool::hyper` behind feature `hyper`.
├── moonpool-explorer/     - Frontier exploration controller (libc/fork/mmap on unix; on wasm
│                            it runs every timeline in process, no worker pool).
│                            Recipes + bounded worker pool; depends on moonpool-assertions;
│                            optional dep of moonpool-sim.
├── moonpool-journal/      - A CLSTORE journal over the storage providers: positions in any
│                            order, crash vs. corruption, identified damage.
├── moonpool-walk/         - Seeded random walk over sans-I/O state machines (`Model`, `Walk`,
│                            `Harness`): deliver, drop, duplicate, reorder, crash, restart with
│                            no executor, network or clock. Depends on moonpool-assertions and
│                            moonpool-buggify only; wasm-able. Never depends on moonpool-sim.
├── moonpool-rpc/          - Typed dynamic-endpoint RPC over the provider traits
│                            (`moonpool-rpc-derive`: optional typed-interface generation).
├── moonpool-rpc-sim/      - Simulation harness, oracles and campaigns for moonpool-rpc
│                            (not published).
├── moonpool-prometheus/   - Prometheus registry adapter for simulation metrics.
├── moonpool-calibrate/    - Measures real storage and network latency and emits
│                            LatencyDistribution constants (not published).
├── moonpool-sim-examples/ - Runnable simulation workloads discovered by xtask.
├── moonpool-wasm-demo/    - Browser demo: the engine of the live runs of the site, and the
│                            dungeon that its explorer walks in process on wasm.
└── xtask/                 - Cargo xtask automation (simulation runner)
```

**Simulation internals** are split by ownership:
- `SimWorld` coordinates lifecycle and a global `Scheduler<Event>`. The scheduler
  alone owns monotonic logical time, same-time FIFO sequence allocation, and
  cancellation.
- `NetworkSimulation` owns network topology, connections, faults, pending
  operations, results, and network wakers. Bind, connect, and accept are real
  delayed operations.
- `StorageEngine` owns persistent files, independent open handles, disk configs
  and degradation episodes, exact pending/completed operations, faults, and
  storage wakers.
- Components return ordered scheduling/cancellation effects and `WakeBatch`es to
  the coordinator. Do not move component state or wakers back into `SimInner`,
  and never invoke a waker while holding the world lock.

**Dispatch**: providers stay **static-generic** (traits aren't object-safe: Clone supertrait,
generic `random<T>`, RPIT futures, associated types; sim is test-only so no runtime selection).
Where generics hurt, erase at an application boundary with a narrowly scoped trait.

**Production builds** keep sim/explorer out entirely:
`moonpool = { default-features = false, features = ["tokio"] }`.

**Portability checks** (must also pass when touching crate structure / features):
- `nix develop --command cargo clippy -p moonpool-sim --no-default-features --all-targets -- -D warnings`
- `nix develop --command cargo check --target wasm32-unknown-unknown -p moonpool-sim --no-default-features`

## Testing Philosophy
**Goal**: 100% sometimes assertion coverage via chaos testing + comprehensive invariant validation
**Target**: 100% success rate - no deadlocks/hangs acceptable

**Multi-seed testing**: Default `UntilCoverageStable` runs adaptively until all assert_sometimes! statements have triggered and code coverage plateaus (`.until_coverage_stable(plateau_seeds, max_iterations)` to tune)
**Failing seeds**: Debug with `SimulationBuilder::set_debug_seeds(vec![failing_seed])` → fix root cause → verify → re-enable chaos
**Infrastructure events**: `SimWorld::run_until_empty` (low-level tests only, not the runner) stops early when only partition heals and restarts remain, unless a partition holds bytes in flight
**Invariant checking**: Cross-workload properties validated after every simulation step
**Goal**: Find bugs, not regression testing
**NEVER remove assertions that catch bugs** — if an assertion fails, fix the underlying bug. Assertions exist to find real issues; deleting a failing assertion hides the bug.
**When an assertion catches a bug**: find the root cause before you change code. Reproduce the seed alone, read the relevant reference code, and trace the full data flow from the first violation back to the decision that caused it (`debug-a-seed` skill). A fix that only makes the assertion quiet is not a fix.
**A failing seed is fixed in the code under test, not in the harness.** A change to a workload, a process of an example, a fault mask or an oracle that makes a failing seed pass needs two things before it merges: an issue against the code under test that names the seed and the bug, and Pierre's go-ahead. This holds also when the new harness behaviour is what a careful user would do: the library must stay correct for the user who does not. (In October 2026 the journal simulation found that an open read a failed commit back from the page cache. The example node was changed to lose power on every I/O error, the seeds passed, and the journal kept the bug until a code review found it a month later.)
**An oracle that accepts a report must be able to refuse it.** When a check accepts "the system reported damage", some run must exist where no fault explains damage and the same report fails (the journal example's honest disk).

## Storage Layering
One provider, one file abstraction, one simulated file image. `StorageProvider`
owns the filesystem *namespace* (open, exists, delete, rename, `sync_dir`);
`StorageFile` owns already-open bytes (positioned `read_at` /
`write_at`, `sync_all` / `sync_data`, `size` / `set_len`, plus `constraints()`
and `is_direct_io()`). Database-shaped needs are **options on opening an
ordinary file** — `OpenOptions::direct_io(DirectIo::{Disabled,Optional,Required})`
— never a parallel provider stack: there is no `BlockProvider`, no
`DirectIoProvider`, and no region-addressed device. `BlockFile<F>` wraps exactly
one already-open file to add block arithmetic and whole-transfer loops; it never
takes, stores, or resolves a path. A file has **no stream I/O, no cursor and no
append flag**: `FileCursor<F>` is the one cursor, a wrapper over any open file,
so no backend implements `AsyncRead`/`AsyncWrite`/`AsyncSeek` for a file.

Keep these distinctions: direct I/O is not durability; the caller's block size
is not the file's I/O alignment and neither is a crash-atomicity unit; growing a
file is not preallocation; and file durability is not directory-entry
durability.

## Storage Testing Patterns
Storage read, write, sync, and set-length operations return `Poll::Pending` and
complete through scheduled `StorageEvent`s. Network bind, connect, and accept
are delayed too. Established stream I/O is buffer-driven and may complete on the
current poll when data or capacity is already available.

`SimulationBuilder::run()` drives the scheduler and executor for process and
workload tests. A low-level provider test drives its future and the `SimWorld`
together with the methods in `crates/moonpool-sim/src/sim/drive.rs`. Do not
write the poll-and-step loop again:

```rust
let provider = sim.storage_provider(ip);
sim.block_on(seed, async move {
    let file = provider.open("test.txt", OpenOptions::create_write()).await?;
    file.write_at(0, b"hello").await?;
    file.sync_all().await
})?;
```

- `sim.block_on(seed, future)` - run the future to completion on a new executor
- `sim.drive(future).await` - the same loop, inside a `block_on` you already have
- `sim.settle(pinned)` - poll without an executor; `Poll::Pending` means the
  future is parked on an empty world

**Key functions**:
- `sim.step()` - Process one simulation event
- `sim.has_pending_events()` - Check whether the scheduler can make progress
- `sim.storage_provider()` - Create storage provider for simulation
- `executor::until_stalled()` - Let all tasks woken by a step run in orchestrator loops

**Fault coverage** (TigerBeetle + FDB patterns):
- Read/write corruption, EIO on reads and writes (an error is not corrupt bytes)
- The barrier-bounded crash model: every sector written since the last sync
  resolves independently (kept old, kept new, lost to the fill pattern, latent
  fault, shorn), plus clean crashes and correlated rollback
- The lost-synced-write oracle: a sector a sync reported durable that changes
  across a crash fails the run, unless the barrier-violation family is armed
- Misdirected reads/writes, phantom writes, short transfers
- Sync failures, unsynced directory-entry loss, uninitialized reads
- IOPS/bandwidth timing simulation, disk stall/throttle episodes, disk failure

Fault coordinates are **file plus flat sector offset** — no region, no sub-file
namespace. Targeted injections live on `SimWorld` (`corrupt_file`,
`fail_file_with_eio`, `corrupt_durable_out_of_band`), gated by the
`(path, sector)` eligibility mask for the random families.

## Assertions & Buggify
**Always**: Guard invariants (never fail)
**Sometimes**: Test error paths (statistical coverage)
**Buggify**: Deterministic fault injection (25% probability when enabled)

Strategic placement: error handling, timeouts, retries, resource limits

## Compatibility
- Library is not in external use — prefer replacing code over maintaining backward compatibility
- No deprecation needed — delete old APIs when replacing them

## Documentation
**Keep the book and the README up to date**: When you add a feature, change a public API, or modify behavior in any moonpool crate, update the corresponding chapters in `book/src/` (and `book/src/llms.md`) and the root `README.md` (feature list, examples) in the same PR. A feature PR without its book and README changes is not done. Build the site, which holds the book, to verify: `nix develop --command bash -c 'cd website/site && npm ci && npm run build'` (`website/site/AGENTS.md`).

## API Design Principles
**Keep APIs familiar**: APIs should match what developers expect from tokio objects
- Maintain async patterns where developers expect them
- Use standard tokio types and conventions
- Avoid surprises in API behavior vs real networking

## References
**Read first**: `docs/analysis/foundationdb/layer-1-flow-runtime.md` (before any `actor.cpp` code)
**Available files in docs/references**:
- foundationdb/: Buggify.h, FlowTransport.cpp, FlowTransport.h, Net2.actor.cpp, Net2Packet.cpp, Net2Packet.h, Ping.actor.cpp, sim2.actor.cpp, and the fdbrpc layer (provenance per file in `docs/references/foundationdb/README.md`)
- tigerbeetle/: packet_simulator.zig

**Read FoundationDB first** before you change how the simulated world behaves (`crates/moonpool-sim/src/{sim,network,storage}`, a new fault): moonpool copies its model, and its knobs and probabilities are the defaults we cite. For simulated networking and connection behavior, check Net2 and `sim2.actor.cpp`. A change that does not touch the world's behaviour (docs, the book, the runner's report, a lint fix) does not need this pass.

**Code mapping**:
- SimWorld → sim2.actor.cpp:1051+
- Config → tigerbeetle/packet_simulator.zig:12-488
- Reliability → Net2Packet.h:30-111
- Ping → Ping.actor.cpp:29-38,147-169
- Queuing → Net2Packet.h:43-91
- Chaos → foundationdb/Buggify.h:79-88
- Process lifecycle → sim2.actor.cpp (reboot/kill mechanics)

**Focus**: TCP-level simulation (connection faults) not packet-level

## Process / Workload Separation
**Process** — system under test. Runs on server node. Factory creates fresh instance per boot.
**Workload** — test driver. Survives reboots. Drives requests and validates correctness.

**Builder API**:
- `.processes(count, factory)` — register one server-process group (IPs: `10.0.1.{1..N}`); call once per role — the *g*-th group lives on `10.0.{g+1}.x`, draws its own per-seed count, and is queried with `topology().ips_in_group(name)`
- `.tags(&[("key", &["val1", "val2"])])` — round-robin tag distribution over the last group
- `.enable_chaos([Chaos::Attrition { config, mode }])` — built-in chaos reboots (requires `.chaos_duration()`); one injector per entry, `config.victims` (`AttritionVictims::group(..)` / `::tagged(..)`) scopes both the draw and `max_dead` to one pool
- `.enable_chaos([Chaos::Network(mode) | Chaos::Storage(mode)])` — network/storage faults per seed (`ChaosMode::Random` all-on, `ChaosMode::Swarm` per-seed subset)
- `.fault_factory(|| Box::new(injector))` — fresh custom `FaultInjector` per root/explored timeline (exploration-compatible; `FaultContext` has split `crash`/`restart` primitives + workload `state()`)
- `.swarm_operations()` — per-seed swarm of each workload's operation alphabet

**Reboot lifecycle**: Graceful (signal token → grace period → force kill → restart) vs Crash (immediate abort → restart)
**Key types**: `Process`, `RebootKind`, `Attrition`, `ProcessTags`, `TagRegistry`
**FDB reference**: Process ≈ `fdbd`, Workload ≈ `tester.actor.cpp`

## Invariant System
**When to use invariants**: Cross-process properties, global system constraints, deterministic bug detection
**When to use assertions**: Per-process validation (`assert_always!` in process code)
**Performance**: Invariants run after every simulation step - design accordingly (cursor-based `since`, not `snapshot`)

**Architecture**: Correctness facts are plain `tracing` events — the same instrumentation production observability consumes. `SimulationLayer` captures them into a timeline; the orchestrator runs registered invariants after each `sim.step()`.

```rust
// Emit (in process / workload code) — plain production-style tracing
tracing::info!(target: "raft", term, leader = %my_ip, "leader_elected");

// Observe (in the invariant) — query by event name, extract fields by key
fn observe(&self, q: &dyn TraceQuery, _sim_time_ms: u64) {
    for e in q.since("leader_elected", &self.cursor) {
        let term = e.u64("term");
        let leader = e.str("leader");
        ...
    }
}
```

- **Capture rule**: INFO+ level, non-empty constant message (= the event name), emitted inside a process/workload task. No special fields, no derives.
- **Source attribution**: the orchestrator wraps each process/workload task in `info_span!("process"/"workload", ip = %ip)`; the layer resolves `TraceEvent::source` from the nearest enclosing span. Events outside actor spans are dropped.
- **Field tips**: use `%` for strings (`?` on a `String` keeps Debug quotes); bytes go hex-encoded into a string field.
- **Sim faults**: engine records `SimFaultEvent`s internally (`SimWorld::take_faults()`); the runner merges them into the timeline under `SIM_FAULT_EVENT_NAME` (`"sim_fault"`) with a `kind` field and `source = "sim"`.
- **Sim time** is stamped by the layer from its internal clock (the orchestrator pushes `obs.set_sim_time_ms(...)` after each `sim.step()`). Do NOT include a `time_ms` field on the emit.
- **Invariants** run from the runner loop (not tracing dispatch); use the assertion macros, not raw `panic!`, and treat `observe(...)` as read-only.
- **Production**: any tracing subscriber (fmt, OpenTelemetry) sees the same emissions as structured events; cross-validation in sim uses the very same traces.
- **Canonical example**: `crates/moonpool-sim/tests/leader_election.rs` (split-brain detection).

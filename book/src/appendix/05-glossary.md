# Glossary

<!-- toc -->

Terms are listed alphabetically. Cross-references are in **bold**. Type and macro names are the ones in the current source.

**Always assertion** -- An assertion that must hold on every evaluation (`assert_always!`, `assert_always_or_unreachable!`, the numeric `assert_always_less_than_or_equal_to!`). A violation is recorded, never a panic, and fails the **seed** in the report.

**Antithesis principle** -- Assertions never crash the program. Violations are recorded and reported, so the run continues and finds cascading failures. All 9 macros follow it.

**Attrition** -- The built-in reboot regime (`Attrition`, `Chaos::Attrition`). Picks a live victim by **scope**, chooses graceful, crash or crash-and-wipe reboots by weight, and asks the **fault engine** before each one. Also the regime that decides the kind of a **hint** reboot.

**Buggify** -- FoundationDB's `BUGGIFY` model in `moonpool-buggify`. A site is active on half the seeds (`SimulationBuilder::buggify_activation`); an active `buggify!()` fires 25% of the time. `buggify_named!` adds a label that `set_activation` controls. Decisions are seeded, so they replay.

**Buggify knob** -- `buggify_knob!(default, lo..hi)` in `moonpool-sim`: a configuration value that takes a random value in range on some seeds. `Chaos::BuggifyKnobs` applies the same idea to the network and storage profiles.

**Chaos surface** -- One entry of `SimulationBuilder::enable_chaos`: `Chaos::Network`, `Storage`, `Attrition`, `Outage`, `BuggifyKnobs`, `Cpu`, `Clocks`, `GrayFailure` or `Pause`. Each carries a **chaos mode**.

**Chaos mode** -- `ChaosMode::Random` (every family on, rates drawn per seed) or `ChaosMode::Swarm` (a per-seed subset of families). See **swarm testing**.

**Chaos window** -- The `chaos_duration` during which injectors generate faults. At its end the runner enters **recovery mode**. The consequences of earlier faults remain.

**Clock error** -- `ClockError { max_drift, max_rate_error_ppm }`, from `SimContext::clock_error()`: the largest clock drift and the largest rate error of this seed. `world(d)`, `measured(d)` and `timer_ahead()` turn them into the limits that a judge needs.

**Clock model** -- `ClockModel { max_epoch, max_rate_error_ppm, salt, max_wall_offset }`. Under `Chaos::Clocks` each process boot reads its own `now()`, from a random epoch, at its machine's rate, and each machine's `wall_clock()` is off by its own offset and stepped during the chaos window. Workloads keep world time.

**CPU model** -- `CpuModel { poll_cost, sent_byte_cost_ps, written_byte_cost_ps }`. Under `Chaos::Cpu` every poll, sent byte and written byte costs simulated time on the process's one core. `cpu_charge(Duration)` adds explicit work.

**Crash model** -- At a crash, every sector written since the last sync resolves independently to a `CrashOutcome`: `KeptOld`, `KeptNew`, `Lost`, `LatentFault` or `Shorn`. The barrier is the sync. See **lost-synced-write oracle**.

**Determinism** -- The same **seed** produces the same execution. Every draw goes through one counted RNG stream, and all I/O is simulated.

**Determinism canary** -- `SimulationBuilder::check_determinism()`. Each seed runs twice; a diverging draw, or diverging world activity (events, task picks, trace events), fails the seed with the `"determinism canary"` always-assertion and names the first diverging draw.

**Discovery** -- A globally new interesting state seen by the assertion accounting: a first pass, a new bucket, a watermark, frontier or quality improvement. Latched by compare-and-swap, so it is journaled once across every **timeline** and **seed**. The explorer anchors continuations at discoveries.

**Exemplar** -- A retained **recipe** plus the RNG call count of the discovery it reaches. The explorer keeps one per semantic state, the best way known to reach it.

**Explorer** -- The frontier controller in `moonpool-explorer`. Owns the **frontier**, exemplars, statistics and the bounded **worker** pool. Talks to the simulation only through the assertion discovery hook and an RNG call-count function.

**Fault engine** -- `moonpool_sim::engine::Engine`: the one rule that decides every reboot, hold-down, wipe and storage fault. Network faults are not judged. It knows the machines, the **shards** with their `Keep` rule (`Majority`, `AllBut(n)`, `All`, `AtLeast(n)`, applied to the current set and, during a move, to the next set), and the state of each copy: lost when its machine is stopped (down with no time to come back), has a wipe decided (a `shard!` call that needs the copy before the wipe lands cancels it: the kill lands as a crash), is empty after a wipe (until a `shard!` call adds it back: a call that lists it again, as the last call did, refills nothing), is damaged on disk (until the repair), or has a crash decided while it holds unsynced writes. A fault is allowed when every set still keeps what its rule needs. A fault on a copy that is already lost costs nothing. Attrition chooses its victims from what the rule allows (`Engine::aim`), weighted toward a machine already faulted, a shard in a move and, on edge rounds a seed draws, a fault that leaves a shard no room. A refused wipe becomes a crash, a refused crash a kill that keeps the page cache, a refused hold-down a restart in place, and a refused storage fault does not land. A fault the code causes itself is recorded, not judged. It draws no random number. The harness sets each group with **GroupFaults** and `.only(&[Kind])`. `tests/fault_engine.rs` checks it against an oracle that tries every case.

**Fault focus** -- `FaultFocus`: weights per byte range (`spot`) plus a background weight that steer the random storage families toward one structure. Installed with `SimWorld::set_fault_focus`.

**Fault injector** -- A custom chaos driver: `FaultInjector { name, inject(&FaultContext) }`, built fresh per run by `fault_factory`. `FaultContext` gives reboots, partitions, byte corruption, slowness and the shared **state handle**.

**Fault timeline** -- The `"sim_fault"` events (`SIM_FAULT_EVENT_NAME`) the runner merges into the **trace timeline**, with `source = "sim"` and a `kind` field.

**Frontier (assertion)** -- For `assert_sometimes_all!`: the largest number of named facts true at once. Advancing it is a discovery.

**Frontier (exploration)** -- The explorer's FIFO queue of jobs, bounded by `max_frontier`.

**Gray failure** -- A machine that stays alive and slow (`GrayFailure`, `Chaos::GrayFailure`). At most `max_slow` machines at once, each with CPU, disk and network multipliers for a window. Read with `SimContext::slowness(ip)`.

**GroupFaults** -- Set per process group with `.faults(..)`: who gives the group's rule to the **fault engine**. `Random` (default): nothing to protect. `Static(keep)`: the harness, once, as one shard named `group <name>`. `Dynamic`: the code, with `shard!`.

**Health** -- The shared object of `moonpool-health` where each part of a system says `Settled`, `Working` or `Stuck` (`Health`, `Report`). The runner does not read it. See [Health: Is the System Settled?](../part3-building/38-health.md).

**Hint** -- `hint!("label")`: library code names a moment where a crash is interesting (entries written, not synced). A no-op in production. In simulation the runner may reboot the process there under the seed's **attrition** regime, as the **fault engine** allows.

**Invariant** -- A cross-process property checked after every simulation step. Reads the **trace timeline** through `TraceQuery` (`since`, `snapshot`, `len`, `names`, `total`) and reports with `assert_always!`. Registered with `invariant` or `invariant_fn`.

**Iteration control** -- `IterationControl::FixedCount(n)` or `UntilCoverageStable { plateau_seeds, max_iterations }` (the default, 10 and 1000).

**Journal** -- `moonpool-journal`: a CLSTORE write-ahead log over `StorageProvider`. Positions in any order, a crash told apart from corruption, damage named by position and `Id`, and `Journal::layout` naming where a position's bytes live. With `JournalConfig::shard` it declares each put as a record of that shard (`record!`).

**Keep** -- `moonpool_sim::Keep`, the rule of a **shard**: how many copies each set must keep. `Majority` (`n / 2 + 1`), `AllBut(k)`, `All`, `AtLeast(k)` (capped at the set size).


**Locality** -- The datacenter, zone and machine of a process (`LocalityInfo`), sampled from `LocalityConfig` by `SimulationBuilder::cluster`. Drives `LinkLatencyConfig`, partition strategies and attrition scopes.

**Lost-synced-write oracle** -- A sector that a sync reported durable and that changes across a crash fails the run with `StorageFaultKind::LostSyncedWrite`, unless `barrier_violation_probability` arms that lie on purpose.

**Multiverse** -- The logical tree of all **timelines** explored from one root **seed**. A data structure of recipes, never of live processes.

**Outage** -- `Outage`, `Chaos::Outage`: every process of the named groups loses power at one instant, each back after its own delay, with an optional straggler. The landed outage is published as `OutageLanded`.

**Process** -- The system under test. A server node that boots, is killed and restarts through its factory with fresh memory. Its only persistence is simulated storage. Registered with `processes` or `cluster`. FoundationDB's `fdbd`.

**Process group** -- One `processes` or `cluster` registration. The g-th group lives on `10.0.{g+1}.x` and is queried with `ctx.topology().ips_in_group(name)`.

**Provider** -- A trait over a runtime service: `TimeProvider`, `TaskProvider`, `NetworkProvider`, `RandomProvider`, `StorageProvider`, `SystemProvider`, bundled by `Providers`. Tokio implementations run in production, `SimProviders` in simulation. Same code, two worlds.

**Recipe** -- The replay path to a **timeline**: `Vec<(rng_call_count, seed)>` breakpoints from the root seed. Printed as `151@8837201 -> 80@1293847`. Replayed with `replay_timeline`.

**Record** -- `record!(shard, id, [(path, bytes), ..])`: the bytes of the next writes hold one identifier of a shard. The simulator puts a key on those bytes, so a fault there costs that record on that machine, not the whole copy. A record that holds others (a snapshot) says which with `stands`, and a fault there costs each of them. See [Shards and the Fault Engine](../part3-building/33-aimed-faults.md).

**Recovery mode** -- The state after the **chaos window**: `SimWorld::enter_recovery_mode` turns every configuration-driven fault family off and heals held partitions. `buggify_fault_with_prob!` and hints fall silent. The system must recover on its own.


**Run time budget** -- `run_time_budget`, 1 simulated hour by default. A run past it is a stall.

**Scheduler** -- The global `Scheduler<Event>` that owns monotonic simulated time, same-time FIFO order and cancellation.

**Seed** -- A `u64` that determines a simulation's randomness. Pinned with `set_debug_seeds`.

**SelfCrash** -- `SimContext::self_crash()` and `crash_self(kind, delay)`: a process kills itself at an exact point of its own protocol, without a fault injector and without a draw.

**Shard** -- A named piece of data that a set of machines holds. The code declares it with `moonpool_buggify::shard!` (re-exported by `moonpool_sim`): `shard!(name, keep = Keep::Majority, members = a)` gives the rule, `shard!(name, members = a, next = b)` declares a move (both sets must keep their copies), `shard!(name, sets = [a, b, c])` gives any number of sets that each must keep their copies, `shard!(name, gone)` removes it. Each call is the whole truth for that name: the last call wins, unless it gives an `epoch` below the highest the shard saw, which the run drops. The shard remembers its rule. A call lists only machines that hold a whole copy. `members` takes `&str`, `String`, `IpAddr` or `SocketAddr`. The run's shard book (`ctx.shards()`, `FaultContext::shards()`) keeps every declaration and verdict: `get`, `names`, `events`, `counts`, `slack`. Inert in production, like `hint!`.

**Process pause** -- A process that freezes for a while and keeps its memory and disk (`Pause`, `Chaos::Pause`, `FaultContext::pause`). No task of it runs until the pause ends; then every woken task runs at once. Not judged by the fault engine.

**Slowness** -- `Slowness { cpu, disk, network }` multipliers on one process, `HEALTHY` when all are 1. Set by **gray failure** or `FaultContext::set_slowness`.

**Sometimes assertion** -- An assertion that must be true at least once across the campaign (`assert_sometimes!`, `assert_reachable!`, `assert_sometimes_*` numeric, `assert_sometimes_all!`). A miss is a coverage violation. Its passes are discoveries.

**State handle** -- `StateHandle` from `ctx.state()`: a per-run shared map where workloads publish their state and injectors read it. The run's shard book lives there too.

**Storage fault mask** / **Network fault mask** -- `StorageFaultMask`, `NetworkFaultMask`: allow-masks applied after the per-seed draw, consuming no randomness. Used to remove a family a harness cannot observe (a sync lie, a silent disk failure).

**Swarm testing** -- Per-seed subsets: `ChaosMode::Swarm` masks fault families, `swarm_operations` masks each workload's operation alphabet, `buggify_named!` plus `set_activation` masks named sites. One workload, many behaviours.

**Timeline** -- One complete simulation run: a root **seed** plus a **recipe**. The root timeline has an empty recipe.

**Topology** -- `WorkloadTopology` from `ctx.topology()`: groups, IPs, tags, localities, `peer_by_name`, `ips_tagged`, `ips_in_domain`.

**Trace timeline** -- The events `SimulationLayer` captures: INFO and above, constant message, emitted inside a process or workload span. Each `TraceEvent` has `seq`, `time_ms`, `source`, `target`, `level`, `name` and typed fields.

**Watermark** -- For numeric assertions, the best value seen. For `assert_sometimes_greater_than!` the maximum, for `less_than` the minimum. An improvement on a sometimes watermark is a discovery.

**Worker** -- A forked process that runs exactly one exploration job and exits. Writes its discovery journal into a `MAP_SHARED` slot. Live processes are bounded by `1 + workers`; `workers: 0` runs in-process.

**Workload** -- The test driver. Survives process reboots, drives operations, keeps a reference model, checks results in `check()`. Registered with `workload_factory` or `workloads`. FoundationDB's `tester.actor.cpp`.

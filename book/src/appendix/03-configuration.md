# Configuration Reference

<!-- toc -->

Every value on this page is read from the current source. The code wins when the two disagree. Builder-level options come from `SimulationBuilder`. World-level options (network and storage profiles) are drawn per seed by the runner or set on `SimWorld` directly in low-level tests.

## SimulationBuilder

| Method | Default | Purpose |
|--------|---------|---------|
| `new()` | | Start a builder whose actors get `SimProviders`. |
| `with_providers(\|env: &ProviderEnv\| P)` | | Start a builder whose actors get the bundle `P` the factory builds, once per process boot and per workload. Processes and workloads then implement `Process<P>` and `Workload<P>`. |
| `processes(count, factory)` | | Register one server group. `count` is `usize` or `RangeInclusive<usize>` (`ProcessCount`). The g-th group lives on `10.0.{g+1}.x`. Duplicate group names panic. |
| `cluster(LocalityConfig, factory)` | | Register a group whose count comes from a sampled topology. The group may draw zero processes. |
| `tags(&[(key, &[values])]) -> Result<Self>` | | Round-robin tag dimensions over the last registered group. |
| `workload(instance)` | | One test driver instance. Not valid with exploration or `check_determinism`. |
| `workload_factory(\|\| Box<dyn Workload>)` | | A fresh driver per run. |
| `workloads(WorkloadCount, \|i\| Box<dyn Workload>)` | | `Fixed(n)` or `Random(range)` drivers per run. |
| `enable_chaos([Chaos, ..])` | no chaos | Enable chaos surfaces (table below). |
| `chaos_duration(Duration)` | none | The fault-generation window. Required by `fault_factory`. After it, `enter_recovery_mode` turns off every configuration-driven family and heals held partitions. |
| `chaos_until_run_ends()` | off | Chaos ends when the last workload's `run()` returns, `chaos_duration` its cap. An early `run()` stops no sibling, and `check()` runs on the live processes after the cutoff. |
| `chaos_rounds(rounds, quiet_gap)` | off | Several chaos windows per run, each `chaos_duration` long with fresh injectors, a quiet gap after each but the last; the seed draws the count and the gaps. At the end of each gap every shard must be back within its rule. Needs `chaos_duration`; refused with `chaos_until_run_ends`. |
| `fault_factory(\|\| Box<dyn FaultInjector>)` | | A custom injector per run. `run()` returns `InvalidConfiguration` without `chaos_duration`. |
| `network_fault_mask(NetworkFaultMask)` | `all()` | Remove network fault families after the per-seed draw. |
| `storage_fault_mask(StorageFaultMask)` | `all()` | Remove storage fault families after the per-seed draw. |
| `tune_network_chaos(\|chaos\| ..)`, `tune_storage_chaos(\|storage\| ..)` | none | Edit each sampled profile of an enabled surface, after the buggify knobs and before the masks, in call order. A tune must not draw randomness. |
| `faults(GroupFaults)` | `Random` | Who gives the last group's rule: `Random`, `Unprotected`, `Static(Keep)` or `Dynamic` (the code, with `shard!`). Panics with no group before it. |
| `only(&[Kind])` | every kind | The fault kinds (`Reboot`, `Stop`, `Wipe`, `Damage`) the fault engine may use on the last group. Without `Damage`, no storage fault of any family. Panics with no group before it. |
| `swarm_operations()` | off | Draw a per-seed subset of each workload's operation alphabet. |
| `buggify_activation(f64)` | `DEFAULT_BUGGIFY_ACTIVATION` (0.5) | The chance that a buggify site (`buggify!`, `buggify_knob!`, `hint!`) is active in a seed. `0.0`: no site fires by itself, for a run that a person watches. |
| `link_latency(LinkLatencyConfig)` | none | Locality-aware link latency. |
| `tcp_send_window_bytes(usize)` | sized for each link | Byte window per stream direction. |
| `accept_backlog_capacity(usize)` | 128 | Unaccepted connections per listener, TCP or Unix. Must be above 0. |
| `udp_receive_buffer_bytes(usize)` | 212,992 | Receive queue of each UDP socket. A datagram takes its length plus 832 bytes. Must be above 0. |
| `invariant(impl Invariant)` | | Run a cursor-based check after every step. |
| `invariant_fn(name, \|q, time_ms\| ..)` | | Closure form of `invariant`. |
| `trace_level(LevelFilter)` | `INFO` | Capture level for the timeline. |
| `metrics_factory(..)` | | One `MetricsSource` per node. |
| `set_iterations(n)` | | `IterationControl::FixedCount(n)`. |
| `until_coverage_stable(plateau_seeds, max_iterations)` | `10, 1000` | `IterationControl::UntilCoverageStable`. This is the default. |
| `set_debug_seeds(Vec<u64>)` | | Pin seeds. They run first. |
| `run_time_budget(Duration)` | 1 simulated hour | A run past this budget is a stall. The runner shuts the seed down, and the seed fails and is listed in `report.seeds_stalled`. |
| `wall_clock_budget(Duration)` | none | Stop the campaign between seeds once it has run this long in wall-clock time. Sets `report.wall_clock_budget_spent`, which is not a `convergence_timeout`. |
| `corpus_file(path)` | none | Run the seeds listed in the file first; after the run, write the seeds that grew coverage (`report.corpus_seeds`) back to it, and keep the corpus seeds the run did not reach. |
| `base_seed(u64)` | wall clock | The base seed that each drawn seed derives from (SplitMix64, the same on every toolchain). The report prints it, so a whole run can be replayed. |
| `replay_timeline(seed, recipe)` | | One seed, one iteration, the recipe installed as RNG breakpoints. |
| `enable_exploration(ExplorationConfig)` | off | Multiverse exploration. Needs factory workloads. Panics on a zero bound. |
| `check_determinism()` | off | Run every seed twice and fail on a diverging draw. Needs factory workloads. |
| `run() -> SimulationResult<SimulationReport>` | | Run the campaign on the calling thread. |

`campaign::run(jobs, || builder)` runs a `FixedCount` campaign on several threads and returns the same report. See [Seeds on Every Core](../part3-building/05-running.md#seeds-on-every-core).

There is no builder method that takes a `NetworkConfiguration` or `StorageConfiguration`. The runner draws both per seed. Low-level tests set them on `SimWorld` with `new_with_network_config`, `set_network_config`, `set_storage_config` and `set_process_storage_config`.

### Enums

| Enum | Variants |
|------|----------|
| `IterationControl` | `FixedCount(usize)`, `UntilCoverageStable { plateau_seeds, max_iterations }` |
| `ProcessCount` | `Fixed(usize)`, `Range(RangeInclusive<usize>)` |
| `WorkloadCount` | `Fixed(usize)`, `Random(Range<usize>)` |
| `ChaosMode` | `Random` (every family on, rates drawn per seed), `Swarm` (a per-seed subset of families) |
| `Chaos` | `Network(ChaosMode)`, `Storage(ChaosMode)`, `Attrition { config, mode }`, `Outage { config, mode }`, `BuggifyKnobs`, `Cpu(ChaosMode)`, `Clocks(ChaosMode)`, `GrayFailure { config, mode }`, `Pause { config, mode }` |

Without `Chaos::Network`, the network has no fault. It uses `NetworkConfiguration::without_chaos()`: the default latencies with every fault family off. FoundationDB's always-on rates (random closes, clock drift, buggified delays and probabilistic connect failures) belong to `NetworkConfiguration::default()`, whose `ChaosConfiguration::default()` keeps them on. Without `Chaos::Storage`, storage uses `StorageConfiguration::default()`, where every fault probability is 0.

### Draw Order

Every random decision is a counted draw on the one simulation stream. The runner draws in this order per seed:

1. Network profile and storage profile, **before** the reset that starts the RNG count. A replay breakpoint can never land on them.
2. The world reset.
3. Swarm operation masks (when enabled).
4. Attrition, outage, CPU model, gray-failure, clock and pause regimes.
5. The run itself.

Adding a draw anywhere shifts every later seed. That is intended. The same seed must still replay identically.

## Attrition

`Attrition` has no `Default`. Set every field:

| Field | Type | Default when `None` | Meaning |
|-------|------|---------------------|---------|
| `prob_graceful` | `f64` | | Weight for `RebootKind::Graceful`. |
| `prob_crash` | `f64` | | Weight for `RebootKind::Crash`. |
| `prob_wipe` | `f64` | | Weight for `RebootKind::CrashAndWipe`. |
| `recovery_delay_ms` | `Option<Range<usize>>` | `1000..10000` | Restart delay after a kill. |
| `grace_period_ms` | `Option<Range<usize>>` | `2000..5000` | Time between token cancel and force kill. |
| `scope` | `AttritionScope` | `PerProcess` | `PerProcess`, `PerMachine`, `PerZone`, `PerDatacenter`. |

The weights are relative, and all three at zero never reboots. Each `Chaos::Attrition` entry is one injector over every live process. The fault engine decides who may go down (see [Fault Engine](#fault-engine)). `Attrition::swarm_for_seed()` (used by `ChaosMode::Swarm`) draws 6 times: every weight becomes 0 with probability 0.5, each weight is masked with probability 0.5, the recovery delay is scaled between 50% and 200%, and the scope is drawn among the scopes the topology supports.

## Outage

`Outage::groups(["acceptors", ..])` builds the default regime:

| Field | Default | Meaning |
|-------|---------|---------|
| `groups` | as given | Process groups that lose power together. |
| `probability` | 1.0 | Chance a seed has the outage at all. |
| `start` | `0s..10s` | When it strikes, from the start of the chaos window. A draw past the window means no outage. |
| `down` | `1s..10s` | How long each victim stays down. |
| `straggler` | `None` | One victim that stays down longer. Must start at or after `down`'s end. |

At most one outage per run. Under `Swarm` the outage is dropped on half the seeds and its straggler on half the rest. A victim whose crash the fault engine refuses goes down as a kill that keeps the page cache; only a victim the engine may not reboot at all stays up. The landed outage is published as `OutageLanded { at, victims, down, straggler }` under `OUTAGE_STATE_KEY` (`"moonpool.outage"`).

## Gray Failure

`GrayFailure::new(max_slow)`:

| Field | Default | Meaning |
|-------|---------|---------|
| `victims` | `GrayVictims::Any` | Which processes may be slowed: `Any`, `GrayVictims::group(name)`, `GrayVictims::tagged(key, value)`. Set with `.victims(..)`. |
| `max_slow` | as given | Machines slow at the same time. Use the tolerated loss `f`. |
| `window` | `0.3..=1.0` | Slow window as a fraction of the chaos window. |
| `cpu` | `10..=1000` | CPU slowdown factor range. |
| `disk` | `5..=100` | Disk latency factor range. |
| `network` | `2..=20` | Network latency factor range. |
| `kinds` | `GrayKinds::ALL` | `cpu`, `disk`, `network` flags. `Swarm` masks each per seed. |

`SimContext::slowness(ip)` and `FaultContext::slowness(ip)` return the current `Slowness { cpu, disk, network }`. `Slowness::HEALTHY` is all ones. When a disk factor goes down, the operations already queued on that disk drain at the new factor from that moment.

## Pause

`Pause::new(max_paused)`:

| Field | Default | Meaning |
|-------|---------|---------|
| `victims` | `GrayVictims::Any` | Which processes may be paused. Set with `.victims(..)`. |
| `max_paused` | as given | Processes paused at the same time. 0 is refused. |
| `interval_ms` | `500..5000` | Wait between two strikes. |
| `short_ms` | `10..1000` | Length of a short pause. |
| `long_ms` | `1000..10_000` | Length of a long pause. |
| `long_probability` | `0.25` | Chance that a pause is long. |

`Swarm` draws one coin per seed: no pause on half the seeds. The pause coin draws last, after the clock model. Each strike draws the interval, the victim, then two draws for the length. A strike skipped for the budget or an empty pool draws only the interval.

## CPU Model

`Chaos::Cpu(mode)` installs a `CpuModel` per seed:

| Field | Drawn from | Meaning |
|-------|-----------|---------|
| `poll_cost` | `POLL_COST_NS` = `500..5001` ns | Cost of one poll of one task. |
| `sent_byte_cost_ps` | `BYTE_COST_PS` = `500..5001` ps | Cost per byte sent. |
| `written_byte_cost_ps` | `BYTE_COST_PS` = `500..5001` ps | Cost per byte written to disk. |

`CpuModel::random_for_seed()` draws 3 times. `CpuModel::swarm_for_seed() -> Option<CpuModel>` draws one coin (0.5) and then the three costs. `cpu_charge(Duration)` adds explicit CPU time from application code. `SimWorld::set_cpu_model` installs a model by hand.

## Clock Model

`Chaos::Clocks(mode)` installs a `ClockModel` per seed. Each process boot then reads its own clock: `now = epoch + (world_now - boot_instant) * rate`. Workloads keep world time.

| Field | `random_for_seed()` | Meaning |
|-------|-----------|---------|
| `max_epoch` | `MAX_EPOCH` = 1 s | Each boot starts its clock at a value in `0..max_epoch`. |
| `max_rate_error_ppm` | `MAX_RATE_ERROR_PPM` = 50 000 | Each machine's rate is in `1 ± max_rate_error_ppm / 10⁶`. It applies to `now()`, `timer()`, `sleep` and `timeout`. |
| `salt` | one draw | The epochs and rates are a hash of the salt, the address and the boot number. They make no other draw. |
| `max_wall_offset` | `MAX_WALL_OFFSET` = 1 s | Each machine's `wall_clock()` is off from the world's by a value in `± max_wall_offset`, hashed like the rate. `ClockModel::wall_offset(d)` changes it. |

`ClockModel::swarm_for_seed() -> Option<ClockModel>` draws one coin (0.5) and then the salt. The clock model draws last, after the CPU model and the gray failures. `SimWorld::set_clock_model` installs a model by hand, `SimWorld::boot_process_clock(ip)` starts a new boot clock, and `SimWorld::process_clock(ip)` returns it. `SimTimeProvider::for_ip(sim, ip)` reads that clock. `SimWorld::wall_clock(Some(ip))` is a machine's wall clock (`WALL_EPOCH` + world time + offset + steps) and `SimWorld::step_wall_clock(ip, delta_ms)` steps it. With a chaos window the runner's clock-step injector steps one live machine's wall clock every 2 s to 20 s: it draws a target within ±5 s of the machine's offset and steps to it (a step under 200 ms is skipped), so a machine's steps never sum to more than 5 s. When the window ends, recovery steps every machine back to its offset, as NTP would.

`SimContext::clock_error()` and `SimWorld::clock_error()` return the `ClockError` of the seed: `max_drift` is `clock_drift_max`, or zero with `clock_drift_enabled` off, and `max_rate_error_ppm` is the one of the clock model, or zero with the model off.

| Method | Limits |
|-------|---------|
| `world(measured)` | The shortest and the longest world time while a machine clock measures `measured`. |
| `measured(world)` | The least and the most that a machine clock measures while `world` passes. For both methods the world time is the one of the readings, see [TimeProvider](../part2-foundations/07-provider-traits.md#timeprovider). |
| `timer_ahead()` | The most that `timer()` runs ahead of `now()` on one machine, in the time of that machine. |

## Locality

`LocalityConfig::new(datacenters, zones_per_datacenter, machines_per_zone, processes_per_machine)`. Each argument is a `usize` or a `RangeInclusive<usize>` sampled per seed. `DomainLevel` is `Datacenter`, `Zone` or `Machine`. `LinkClass` is `SameMachine`, `SameZone`, `SameDatacenter` or `CrossDatacenter`.

`LinkLatencyConfig::default()`:

| Link class | Latency |
|------------|---------|
| `same_machine` | 10 µs to 50 µs |
| `same_zone` | 100 µs to 500 µs |
| `same_datacenter` | 500 µs to 2 ms |
| `cross_datacenter` | 20 ms to 80 ms |

## NetworkConfiguration

| Field | Default | `fast_local()` |
|-------|---------|----------------|
| `bind_latency` | Uniform 50 µs to 150 µs | 1 µs to 10 µs |
| `accept_latency` | Uniform 1 ms to 6 ms | 1 µs to 10 µs |
| `connect_latency` | Uniform 1 ms to 11 ms | 1 µs to 10 µs |
| `write_latency` | Uniform 100 µs to 600 µs | 1 µs to 10 µs |
| `link_latency` | `None` | `None` |
| `tcp_send_window_bytes` | `None`: a draw up to 5 MB, and 25 MB/s or more over the latency of the link | `Some(65536)` (`SLOW_LINK_WINDOW_BYTES`) |
| `accept_backlog_capacity` | 128 (`DEFAULT_ACCEPT_BACKLOG_CAPACITY`) | same |
| `udp_receive_buffer_bytes` | 212992 (`DEFAULT_UDP_RECEIVE_BUFFER_BYTES`) | same |
| `chaos` | `ChaosConfiguration::default()` | `ChaosConfiguration::disabled()` |

`NetworkConfiguration::random_for_seed()` and `swarm_for_seed()` draw the chaos block (below). `disable_fault_injection()` is what recovery mode calls.

`LatencyDistribution` variants: `Uniform { start, end }`, `Exponential { min, mean }`, `Bimodal { fast_range, slow_range, slow_probability }`. `sample_latency` and `sample_duration` draw from them.

## ChaosConfiguration (network)

| Field | `default()` | `random_for_seed()` range |
|-------|-------------|---------------------------|
| `clog_rate` | 0.0 | 0.05 to 1 clogs per simulated second |
| `clog_duration` | 100 ms to 300 ms | start 50 to 300 ms, plus 50 to 300 ms |
| `partition_rate` | 0.0 | 0.05 to 0.5 partitions per simulated second |
| `partition_duration` | 200 ms to 2 s | start 100 ms to 1 s, plus 100 ms to 2 s; on one seed in four, start 5 to 15 s, plus up to 15 s |
| `bit_flip_probability` | 0.0 | 0.00001 to 0.0002 |
| `bit_flip_min_bits` | 1 | 1 |
| `bit_flip_max_bits` | 32 | 32 |
| `bit_flip_cooldown` | 0 | 0 to 100 ms |
| `partial_write_max_bytes` | 1000 | 100 to 2000 |
| `partial_read_max_bytes` | 1000 | 100 to 2000 |
| `random_close_probability` | 0.00001 | 0.000001 to 0.0001 |
| `random_close_cooldown` | 5 s | 1 s to 10 s |
| `random_close_explicit_ratio` | 0.3 | 0.20 to 0.40 |
| `black_hole_probability` | 0.0 | 0.000001 to 0.0001 |
| `black_hole_cooldown` | 5 s | 1 s to 10 s |
| `idle_drop_rate` | 0.05 | 0.05 idle connections per simulated second |
| `clock_drift_enabled` | true | true |
| `clock_drift_max` | 100 ms | 50 ms to 150 ms |
| `buggified_delay_enabled` | true | true |
| `buggified_delay_max` | 100 ms | 50 ms to 150 ms |
| `buggified_delay_probability` | 0.25 | 0.20 to 0.30 |
| `connect_failure_mode` | `Probabilistic` | one of `Disabled`, `AlwaysFail`, `Probabilistic` |
| `connect_failure_probability` | 0.5 | 0.40 to 0.60 |
| `max_pair_latency` | 0 to 0 (off) | 0 to 0..100 ms |
| `slow_link_probability` | 0.01, inert while `max_pair_latency` is off | 0.01 |
| `partition_strategy` | `Random` | one of the 9 strategies |
| `datagrams.loss_probability` | 0.000005 | 0.001 to 0.02; on one seed in four, 0.05 to 0.30 (drawn by the builder, see below) |
| `datagrams.duplication_probability` | 0.0 | as the loss, with draws of its own |
| `datagrams.reordering_probability` | 0.0 | as the loss, with draws of its own |
| `datagrams.lateness` | 1 ms to 10 ms | from 0.1..5 ms, 1..500 ms wide |

`disabled()` zeroes every probability and turns every flag off. `swarm_for_seed()` draws `random_for_seed()` then 9 coins (0.5 each) that keep or drop clog, partition, bit flip, random close, connect failure, clock drift, buggified delay, pair latency and black hole. Both leave `datagrams` off: the builder draws it last, with `DatagramChaos::random_for_seed()` or `swarm_for_seed()` (three more coins, one per family), so it moves no other draw of the seed. `apply_buggify_knobs()` (under `Chaos::BuggifyKnobs`) spikes clog to 2..5 per second, partition to 0.5..2 per second, random close to 0.01..0.1, black hole to 0.01..0.1, and bit flip to 0.001..0.01. It spikes a family only when it was already above 0, so a family the swarm turned off stays off.

`PartitionStrategy`: `Random`, `UniformSize`, `IsolateSingle`, `IsolateZone`, `IsolateDatacenter`, `AsymmetricSend`, `AsymmetricRecv`, `Bridge`, `RandomPairs`. `ConnectFailureMode`: `Disabled`, `AlwaysFail`, `Probabilistic`.

## StorageConfiguration

| Field | `default()` | `random_for_seed()` range | `fast_local()` |
|-------|-------------|---------------------------|----------------|
| `iops` | 25 000 | 10 000 to 100 000 | 1 000 000 |
| `bandwidth` (bytes/s) | 150 000 000 | 50 MB/s to 500 MB/s | 1 GB/s |
| `read_latency` | 50 µs to 200 µs | | 1 µs |
| `write_latency` | 100 µs to 500 µs | | 1 µs |
| `sync_latency` | 1 ms to 5 ms | | 1 µs |
| `namespace_latency` | 0.2 ms to 1.2 ms | 0.1..0.5 ms to 0.5..3 ms | 1 µs |
| `read_corruption_probability` | 0.0 | 0 to 0.001 | 0 |
| `write_corruption_probability` | 0.0 | 0 to 0.001 | 0 |
| `read_eio_probability` | 0.0 | 0 to 0.001 | 0 |
| `write_eio_probability` | 0.0 | 0 to 0.001 | 0 |
| `clean_crash_probability` | 0.1 | | |
| `correlated_rollback_probability` | 0.25 | | |
| `correlated_rollback_max_run` | 8 | | |
| `crash_lost_probability` | 0.0 | 0 to 0.1 | 0 |
| `crash_latent_fault_probability` | 0.0 | 0 to 0.05 | 0 |
| `shorn_write_probability` | 0.0 | | 0 |
| `length_survives_crash_probability` | 0.5 | | |
| `garbage_fill_probability` | 1.0 | 0.5 | |
| `barrier_violation_probability` | 0.0 | | 0 |
| `misdirect_write_probability` | 0.0 | 0 to 0.0001 | 0 |
| `misdirect_read_probability` | 0.0 | 0 to 0.0001 | 0 |
| `phantom_write_probability` | 0.0 | 0 to 0.0002 | 0 |
| `sync_failure_probability` | 0.0 | 0 to 0.0005 | 0 |
| `wrong_read_probability` | 0.0 | 0 to 0.001 | 0 |
| `direct_io_alignment` | 4096 | | |
| `direct_io_supported` | true | | |
| `unsynced_dir_entry_loss_probability` | 0.0 | 0.3 to 0.7 | 0 |
| `short_transfer_probability` | 0.0 | 0 to 0.002 | 0 |
| `disk_stall_probability` | 0.0 | 0 to 0.001 | 0 |
| `disk_stall_duration` | 0 | 50 ms to 500 ms | |
| `disk_throttle_probability` | 0.0 | 0 to 0.001 | 0 |
| `disk_throttle_duration` | 0 | 500 ms to 5 s | |
| `disk_throttle_iops_multiplier` | 1.0 | 2 to 20 | |
| `disk_throttle_bandwidth_multiplier` | 1.0 | 2 to 20 | |
| `disk_failure_probability` | 0.0 | 0 to 0.0001 | 0 |
| `dropped_mutation_discard_probability` | 0.0 | 0 to 0.49 | 0 |

`swarm_for_seed()` draws `random_for_seed()` then 17 coins over the families. `apply_buggify_knobs()` spikes iops to 100..5000, bandwidth to 1 MB/s..20 MB/s, sync failure to 0.05..0.2, writeback error to 0.01..0.05 (only when it is already above 0), disk stall to 0.1..0.5 with 100 ms to 500 ms episodes, throttle to 0.1..0.5 with 1 s to 5 s episodes, and disk failure to 0.001..0.01. `disable_fault_injection()` zeroes every family, including barrier violation. Sectors are `SECTOR_SIZE` = 512 bytes. An injected I/O error is `EIO` with its OS code (`raw_os_error() == Some(5)`), and a full disk is `ENOSPC` (`Some(28)`), as a real failure is. An operation that a crash cuts fails with `BrokenPipe`, not `Interrupted`, so a retry helper does not take it for `EINTR`. A crash can bring an unsynced growth back at its old length, its new length, or a sector boundary between the two.

## Fault Engine

| Item | API |
|------|-----|
| `GroupFaults` | `Random` (default), `Unprotected` (the engine does not judge the shards that the code declares there), `Static(Keep)` (one shard named `group <name>` over the group's machines), `Dynamic` (the code declares with `shard!`; each machine held with `Keep::All` until a declaration names it). |
| `Kind` | `moonpool_sim::engine::Kind::{Reboot, Stop, Wipe, Damage}`, for `.only(..)`. |
| `Keep` | `moonpool_sim::Keep`: `Majority` (`n / 2 + 1`), `AllBut(k)` (`n - k`), `All` (`n`), `AtLeast(k)` (capped at `n`). |
| `shard!` | `shard!(name, keep = k, members = a)`, `shard!(name, members = a, next = b)`, `shard!(name, sets = [a, b, c])`, `shard!(name, gone)`; `repairs = false` and `epoch = e` come last. The last call wins, unless its epoch is below the highest the shard saw. `members` and `next`: iterators of `&str`, `String`, `IpAddr` or `SocketAddr`. |
| `Shards` | `ctx.shards()`, `FaultContext::shards()`: `get(name) -> Option<ShardState>`, `names()`, `events() -> Vec<ShardEvent>`, `counts() -> ShardCounts`, `slack(name) -> Option<usize>`, `lost(name) -> BTreeSet<IpAddr>`, `below_rule() -> Vec<BelowRule>`, `reports()`, `resolve_names(ScriptedResolver)`. |
| `ShardCounts` | `declarations`, `moves_started`, `moves_done`, `stale` (calls dropped below the shard's highest epoch), `no_rule`, `unresolved`, `allowed` and `refused` (per `Kind`), `recorded`; `refused_total()`, `allowed_of(kind)`, `refused_of(kind)`. |
| `ShardState`, `ShardEvent` | `ShardState { keep, sets }` with `members()` (the first set), `is_moving()` (more than one set), `replicas()`. `ShardEvent { at, name, process, site, keep, sets, epoch, stale }`. A refusal names the set that would break: `Refusal::Rule { set, .. }`, 0 for the members. |
| `SimWorld::install_shard_book(&[IpAddr])` | A shard book for a hand-driven world. Returns `Shards`. |

## Aiming Storage Faults

| Type | API |
|------|-----|
| `FaultFocus` | `FaultFocus::new().background(w).spot(path, bytes, w)`. `weight(path, sector)` is the heaviest spot or the background. `SimWorld::set_fault_focus`, `clear_fault_focus`, `SimStorageProvider::focus_faults`. |

## ExplorationConfig

| Field | Default | Meaning |
|-------|---------|---------|
| `workers` | 0 | Forked workers. 0 runs in-process and deterministic. |
| `max_runs_per_seed` | 512 | Ceiling on timelines per root seed. |
| `branching_factor` | 4 | Children per productive run. |
| `max_frontier` | 1024 | Queued jobs. |
| `max_recipe_len` | 64 | Depth in replay segments. |

`validate()` rejects a zero in any bound except `workers`. The worker wall-clock ceiling is `DEFAULT_WORKER_TIMEOUT` = 5 minutes (`Explorer::set_worker_timeout`).

## Buggify

| Item | Value |
|------|-------|
| `buggify_init(activation_prob)` | The runner calls it per run with `SimulationBuilder::buggify_activation`, 0.5 by default: each site is active on half the seeds. |
| `buggify!()` | Fires with probability 0.25 at an active site. |
| `buggify_with_prob!(p)` | Fires with probability `p` at an active site. |
| `buggify_fault_with_prob!(p)` | Same, but silent in recovery mode. |
| `buggify_named!("label", p)` | Same, under a label that `set_activation(label, bool)` controls. |
| `buggify_pick!(p, n) -> Option<usize>` | An index below `n`, or `None`. |
| `buggify_range!(p, range) -> Option<u64>` | A value in `range`, or `None`. |
| `buggify_knob!(default, lo..hi)` | `moonpool-sim` only. The value in `lo..hi` with probability 0.25 at an active site, else `default`. |
| `hint!("label")`, `hint!("label", p)` | A fault moment. Default point probability 0.05. A no-op in production. |

See [Fault Reference](./04-fault-reference.md) for what each fault does.

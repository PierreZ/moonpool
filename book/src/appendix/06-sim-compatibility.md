# Sim Compatibility Checklist

<!-- toc -->

Use this list when you bring an existing crate into a moonpool simulation. Determinism is the contract: every source of wall-clock time, real I/O, untracked concurrency or platform entropy goes through a **provider** or is replaced by a deterministic alternative. Each table pairs the calls that break replay with the moonpool equivalents. The [axum example](https://github.com/PierreZ/moonpool/tree/main/crates/moonpool-sim-examples/src/axum_web) shows the whole pattern end to end.

## 1. Time

| Forbidden | Use instead |
|-----------|-------------|
| `tokio::time::sleep`, `tokio::time::timeout`, `tokio::time::Instant` | `time.sleep(d)`, `time.timeout(d, fut)`, `time.now()` |
| `std::time::Instant::now` | `time.now()` for canonical time, `time.timer()` for the node's drifted clock |
| `std::time::SystemTime::now` | `time.wall_clock()`: time since the UNIX epoch, skewed per machine and stepped in simulation |

`TimeProvider` is the one seam. In simulation `sleep` advances logical time. In production it falls through to tokio. Never measure elapsed time against a real clock.

## 2. Tasks and Concurrency

| Forbidden | Use instead |
|-----------|-------------|
| `std::thread::spawn`, OS threads | `task.spawn_task(name, fut)` |
| `tokio::task::spawn_local`, `tokio::task::LocalSet` | `task.spawn_task(name, fut)` (Send-bounded), or `LocalTaskProvider::spawn_local_task(name, fut)` for `!Send` code (`CompioTaskProvider` in production, `SimTaskProvider` in simulation) |
| `tokio::spawn` | `task.spawn_task(name, fut)`, or `moonpool_sim::executor::spawn(name, fut)` in sim-only code |
| `tokio::select!` | `moonpool_sim::select!` or `moonpool::select!` (same grammar) |

There is no tokio runtime inside a simulation. Everything runs on the [deterministic executor](../part2-foundations/11-executor.md), so a bare `tokio::spawn` panics. Bare `tokio::select!` draws its branch offset from OS entropy. Moonpool's `select!` keeps the grammar and draws the offset from the seed. Write guard-style selects (work versus shutdown) as `select! { biased; .. }` with the work branch first. Leave peer races in the default form so the seed explores both orders.

## 3. Network

| Forbidden | Use instead |
|-----------|-------------|
| `tokio::net::{TcpStream, TcpListener}` | `network.connect(addr)`, `network.bind(addr)` |
| `tokio::net::UdpSocket` | `network.bind_udp(addr)` (`DatagramProvider`) |
| `tokio::net::{UnixStream, UnixListener}` | `network.connect_unix(path)`, `network.bind_unix(path)`, `network.pair_unix()` (`UnixSocketProvider`) |
| `stream.readable()`, `stream.writable()`, `mio`, `epoll` | `stream.poll_read_ready(cx)`, `stream.poll_write_ready(cx)` (`StreamReadiness`) |
| `std::net::*`, `std::os::unix::net::*` for live I/O | `NetworkProvider`, `UnixSocketProvider` |
| `tokio::net::lookup_host`, `ToSocketAddrs` | a `Resolver`: `TokioResolver` in production, `moonpool_sim::ScriptedResolver` in simulation |
| `tokio_util::compat` | nothing: provider streams are already `futures::io` |

`NetworkProvider::TcpStream` implements `futures::io::AsyncRead + AsyncWrite`. hyper needs its own IO traits: the axum example has a small `HyperIo` adapter that you can copy ([Wiring a Web Service](../part4-integration/03-wiring-a-web-service.md)). hyper is not deterministic, so moonpool publishes no hyper integration, and a seed of a hyper run may not replay exactly.

## 4. Filesystem and Storage

| Forbidden | Use instead |
|-----------|-------------|
| `tokio::fs::*`, `std::fs::*` | `storage.open(path, OpenOptions)`, `exists`, `delete`, `rename`, `create_dir_all`, `list_dir`, `sync_dir` |
| Direct file handles, `O_DIRECT` by hand | `StorageFile` (`read_at`, `write_at`, `write_at_durable`, their zero-copy `*_aligned` forms over `AlignedBuf`, `sync_all`, `sync_data`, `size`, `set_len`, `allocate`), `OpenOptions::direct_io(DirectIo::..)`, `BlockFile<F>` |

Storage operations return `Poll::Pending` and complete through scheduled events. A low-level test must step `SimWorld` while it polls (`SimWorld::drive`). File durability is not directory-entry durability: `sync_dir` after a create or rename.

## 5. System Metrics

| Forbidden | Use instead |
|-----------|-------------|
| `getrusage`, `/proc/stat`, `/proc/meminfo`, `/proc/self/statm`, `/proc/diskstats`, `sysconf` | `system.sample(data_dir) -> SystemSample` |

`SystemProvider::sample` returns process CPU, core count, machine busy and total time, run-loop busy time, optional memory of the process and of the machine, optional `DiskCounters` and optional `DiskSpace` (`statvfs`). In simulation the memory is `None`, and it reports the CPU model's charges and the simulated disk, so an admission controller that watches its own load sees the chaos.

## 6. Randomness

| Forbidden | Use instead |
|-----------|-------------|
| `rand::rng()`, `rand::random`, random UUIDs | `random.random::<T>()`, `random.random_range(r)`, `random.random_bool(p)`, `random.random_ratio()` |
| `OsRng`, `getrandom`, `/dev/urandom` | `RandomProvider` |

One ungoverned `rand::rng()` call makes a seed unreproducible.

## 7. Collections and Iteration

| Forbidden | Use instead |
|-----------|-------------|
| `HashMap`, `HashSet` | `BTreeMap`, `BTreeSet` |
| Iterating an unordered collection from a dependency | Copy into a `Vec` and sort before acting |

`HashMap` randomizes iteration order per process. That is fatal under replay and forked exploration. The workspace `clippy.toml` disallows both types.

## 8. Fault Sites and Probes

| In library code | Purpose |
|-----------------|---------|
| `hint!("entries written, not synced")` | Name a crash moment. A no-op in production. The simulator may reboot the process there. |
| `buggify!()`, `buggify_with_prob!(p)`, `buggify_fault_with_prob!(p)`, `buggify_named!("label", p)` | Fire a rare path on seeded coins. Inert in production. |
| `cpu_charge(Duration)` | Account CPU work the poll model cannot see (a checksum, a compaction). |
| `reachable!("msg")`, `sometimes!(cond, "msg")` | Coverage probes from `moonpool-assertions`, without a `moonpool-sim` dependency. |

All of these come from `moonpool-buggify` and `moonpool-assertions`, which have zero dependencies, so a library can carry them without pulling in the simulator.

## 9. Type Bounds

- Futures that cross a trait are `Send + 'static`. The executor is single-threaded, but spawned futures are Send-bounded.
- Shared state: `Arc<RwLock<..>>`, `Arc<AtomicBool>`, `DashMap` (with a fixed hasher, such as `DashMap::with_hasher(BuildHasherDefault::<DefaultHasher>::default())`, or never iterated: the default `RandomState` changes the iteration order from run to run). `Rc<RefCell<..>>` only in code written against the local traits (`LocalProviders`, `LocalTaskProvider`) and spawned with `spawn_local_task`.
- `Process`, `Workload` and `FaultInjector` are dyn-stored: `#[async_trait]` with `Send + Sync + 'static`.
- Provider traits use native `async fn` with `-> impl Future<..> + Send`. No `#[async_trait]`.
- Never hold a `MutexGuard` or `RwLockGuard` across `.await`.
- No `unwrap()`. For lock poison use `.expect("RwLock poisoned: prior task panicked")`.

## 10. External Processes and Syscalls

| Forbidden | Use instead |
|-----------|-------------|
| `std::process::Command`, `tokio::process::Command` | A trait with an in-memory fake |
| Raw `mmap`, `socket`, direct `libc` calls | A provider or a trait you control |
| Native libraries that do their own I/O | Wrap them, or replace them with a deterministic fake |

When a dependency cannot be mediated, that call is the boundary of the simulation. Mock it at the highest level you control. See [Where to Draw the Line](../part4-integration/02-mock-boundaries.md).

## 11. Observability

| Forbidden | Use instead |
|-----------|-------------|
| `println!`, `eprintln!`, `dbg!` for facts an invariant needs | `tracing::info!(target: "raft", term, leader = %ip, "leader_elected")` |
| A custom log sink that bypasses `tracing` | A `tracing` layer; the runner installs `SimulationLayer` |

The layer captures INFO and above with a constant message, inside a process or workload task. Use `%` for strings. Do not add a `time_ms` field; the layer stamps simulated time.

## 12. Assertions

- Use `assert_always!`, `assert_sometimes!`, `assert_reachable!`, `assert_unreachable!` and the numeric and compound variants. Full table in the [Assertion Reference](./01-assertion-reference.md).
- Standard `assert!` and `assert_eq!` panic and abort the run. Prefer moonpool assertions for invariants that should be recorded and explored.
- Never delete an assertion that catches a bug. Fix the bug.

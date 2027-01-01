# The Six Providers

<!-- toc -->

Moonpool puts every interaction between your code and the outside world behind six provider traits: `TimeProvider`, `TaskProvider`, `NetworkProvider`, `RandomProvider`, `StorageProvider` and `SystemProvider`. Each covers one category of I/O. Together they form a complete boundary around your application. Three traits sit outside the bundle: `DatagramProvider`, for code that sends UDP datagrams, `UnixSocketProvider`, for code that talks to the programs of its own host, and `Resolver`, for code that resolves names. The `select!` macro completes the set.

Every provider trait is `Clone + Send + Sync + 'static`. The simulation runs on one thread, but the types are `Send`-bounded so your code stays ordinary: `Arc<RwLock<…>>`, `DashMap` and `Send` task spawning all work. The async methods use native async-fn-in-trait, declared as `-> impl Future<…> + Send` so the bound propagates. There is no `#[async_trait]` and no `?Send` in the provider layer.

## TimeProvider

Every timeout, backoff, heartbeat and lease check goes through `TimeProvider`.

```rust,ignore
pub trait TimeProvider: Clone + Send + Sync + 'static {
    fn sleep(&self, duration: Duration) -> impl Future<Output = Result<(), TimeError>> + Send;
    fn now(&self) -> Duration;
    fn timer(&self) -> Duration { self.now() }
    fn wall_clock(&self) -> Duration;
    fn timeout<F, T>(&self, duration: Duration, future: F)
        -> impl Future<Output = Result<T, TimeError>> + Send
    where F: Future<Output = T> + Send, T: Send;
}
```

The `now()` and `timer()` split comes from FoundationDB's `sim2`. `now()` is the exact clock. `timer()` is a default method that returns `now()`, which is what production keeps. The simulation overrides it: `timer()` can run up to `clock_drift_max` (default 100 ms) ahead of `now()`. Use `now()` for scheduling. Use `timer()` for lease expiry and heartbeat deadlines. This drift is one world-wide offset: it is not skew between processes.

By default every process reads one world clock, and that clock continues through each reboot. Production does not: `now()` is the time since the process started, and two machines cannot compare it. `Chaos::Clocks(mode)` gives each process boot its own clock. `now()` starts at a random epoch below 1 s at each boot, and each machine's clock runs up to 5 % fast or slow; `sleep` and `timeout` last their duration in that process time. A `now()` value that a process persisted can be larger than its `now()` after a reboot, and a lease that one machine measures can end early on another. Workloads keep world time, so a workload can judge the processes against one clock. `sleep` returns `TimeError::Shutdown` when the simulation is gone, and also when the runner's shutdown cuts it before its full duration elapsed: a cut sleep never reports `Ok`. `timeout` returns `TimeError::Elapsed` when the duration elapsed, and `TimeError::Shutdown` when the shutdown cut it.

How does a judge compare a time that a process measured with world time? The drift and the rates are drawn per seed, so a fixed tolerance is too wide on a seed with exact clocks. It can also be too small: a fast clock runs through the drift at its own rate. `SimContext::clock_error()` returns the `ClockError` of this run, and its methods do the arithmetic:

```rust
let error = ctx.clock_error().expect("the simulation runs");

// Two readings on a machine are `lease` apart. How much world time passed?
let world = error.world(lease);
assert_always!(held_for <= *world.end(), "a lease ends in time");

// The other direction: what can a machine measure while `elapsed` passes?
// The process read `uptime` (`now()` less its first `now()`) and sent it over
// the network. `elapsed` goes from before its boot to the arrival.
let measured = error.measured(elapsed);
assert_always!(uptime <= *measured.end(), "an uptime is never too long");

// How far can timer() run ahead of now() on the same machine?
let limit = lease + error.timer_ahead();
```

The limits hold for two readings, `now()` or `timer()`, in one boot of any machine of the run. They include the rounding of a reading to one nanosecond: on a seed with exact clocks, `world(d)` is `d..=d`. Only `timer()` drifts, so a judge of a duration between two `now()` readings gets tighter limits from `ClockError { max_drift: Duration::ZERO, ..error }`.

The world time must be the time of the two readings, and [the CPU model](../part3-building/26-cpu-and-gray-failure.md) makes this a trap. A process reads its clock after the work of its poll, so the reading is later than the scheduler's time by the CPU time of that poll so far. That time has no upper limit. A workload and the stamp of a trace event have the scheduler's time. A value that a process puts in `ctx.state()` or in a trace event can therefore look too large on a correct system. Two ways are safe:

- **Read both clocks in one poll.** The workload publishes `ctx.time().clone()` in `setup()`. A process that reads this clock beside its own gets the world time of the reading, and the limits hold on both sides.
- **Send the value over the network.** Its bytes leave after the reading, so the arrival time is an upper limit for the time of the reading. That is enough for the uptime above.

`timer_ahead()` compares two clocks of one machine and needs no world time.

Recovery mode stops the drift but never rewinds the timer, so the error stays the same to the end of the run. An `Invariant` has no context. A workload reads the error in `setup()` and gives it to the invariant.

`wall_clock()` is the third clock: the time since the UNIX epoch, as the machine's clock shows it. It is not monotonic: NTP or an operator can step it, and two machines disagree. Use it only to stamp a record or to compare with a deadline given in UTC (a certificate's expiry, a TTL a client sent), never to measure a duration. In production it is `SystemTime::now()`. In simulation it starts at 2026-01-01T00:00:00Z (`WALL_EPOCH`) and runs at world rate, like a clock that NTP disciplines, even when the machine's `now()` runs fast or slow. Under `Chaos::Clocks` each machine adds its own offset of up to 1 s either way, and during the chaos window the runner steps one machine's wall clock every 2 s to 20 s toward a target within ±5 s of its offset (a `wall_clock_step` fault). A step moves neither `now()` nor `timer()`, and it survives a reboot, since it is the machine's clock. When the window ends, recovery steps every machine back to its offset. `moonpool_rpc::security::ProviderUtc` turns a time provider's wall clock into the `UtcClock` that certificate and credential checks read.

**Production**: `TokioTimeProvider` delegates to `tokio::time::sleep` and `tokio::time::timeout`. `now()` is the elapsed time since the provider was created.

**Simulation**: `SimTimeProvider::sleep` schedules a timer in the `Scheduler<Event>`. When no task is runnable, the simulator pops the next event and jumps the clock to it. Hours of cluster time pass in seconds. `timeout` is a `select! { biased; … }` over the future and a timer, so the event order decides the winner and the race draws nothing.

## TaskProvider

```rust,ignore
pub trait TaskProvider: Clone + Send + Sync + 'static {
    type JoinHandle: Future<Output = Result<(), JoinError>> + Detach + Send + 'static;

    fn spawn_task<F>(&self, name: &str, future: F) -> Self::JoinHandle
    where F: Future<Output = ()> + Send + 'static;

    fn yield_now(&self) -> impl Future<Output = ()> + Send;
}
```

Spawned futures are `Send + 'static`, as `tokio::spawn` requires. The handle resolves with `Err(JoinError::Cancelled)` or `Err(JoinError::Panicked)` when the task did not complete normally. `Detach::detach()` is explicit fire-and-forget: dropping the handle does the same, but `detach()` states the intent and satisfies the `must_use` lint.

**Production**: `TokioTaskProvider` calls `tokio::spawn`. The name feeds two `tracing::trace!` events, at start and at completion, and nothing else.

**Simulation**: `SimTaskProvider` spawns onto the [deterministic executor](./11-executor.md), which stores the name and traces every poll under it. A process's provider carries the **scope** of its boot: when the process is killed, every task spawned through it, and every task those spawned, is dropped. A workload's provider has no scope, because a workload survives everything. A spawned task runs inside the span current at spawn time, so its tracing events keep their process or workload attribution.

## NetworkProvider

```rust,ignore
pub trait NetworkProvider: Clone + Send + Sync + 'static {
    type TcpStream: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    type TcpListener: TcpListenerTrait<TcpStream = Self::TcpStream> + 'static;

    fn bind(&self, addr: &str) -> impl Future<Output = io::Result<Self::TcpListener>> + Send;
    fn connect(&self, addr: &str) -> impl Future<Output = io::Result<Self::TcpStream>> + Send;
}

pub trait TcpListenerTrait: Send + Sync + 'static {
    type TcpStream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    fn accept(&self) -> impl Future<Output = io::Result<(Self::TcpStream, String)>> + Send;
    fn local_addr(&self) -> io::Result<String>;
}
```

The stream types are `futures::io::AsyncRead + AsyncWrite`, the runtime-agnostic traits, so one codec or framing layer works on both backends. `bind`, `connect` and `accept` behave like their tokio counterparts.

A `write` that returned may still wait in a buffer of the stream: call `flush` before you wait for the answer.

Code that runs its own loop over many sockets, as a reactor does over `epoll`, asks which stream can make progress before it moves a byte. The Tokio and the simulated streams, over TCP and over Unix sockets, also implement `StreamReadiness`, and generic code asks for it with `where N::TcpStream: StreamReadiness`:

```rust,ignore
pub trait StreamReadiness {
    fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
}
```

`Ready` means that a read or a write is worth a try. It may still answer `Pending`: a stream stays ready until a read or a write waits or comes back short, so one read to its last byte may still claim to be ready, and a new one may do so before anything arrived. After a write that found too little room for its bytes, the stream is ready again once a good part of the room is back, as on Linux: a third of the window over TCP, three quarters of the buffer over a Unix socket. Asking takes no byte and draws nothing from the seed. Reading ahead into a private buffer instead would give room back to the peer before the application has read anything. compio completes operations and has no readiness to report, so its streams do not implement the trait.

**Production**: `TokioNetworkProvider` wraps `tokio::net` through `tokio_util::compat`. Every connected and accepted stream has Nagle's algorithm disabled (`TCP_NODELAY`, best-effort), as FoundationDB's `Net2` does, because request-reply protocols write a small frame and wait for the answer.

**Simulation**: `NetworkSimulation` owns listeners, connections, topology, faults, pending results and wakers. `bind`, `connect` and `accept` park until their scheduled latency expires. Established streams use in-memory buffers with deterministic delivery delays, TCP half-close and fault injection: connection drops, partitions, corruption. Binding port zero on a numeric address assigns a distinct dynamic port, and `local_addr()` returns it. A bare process IP is also a valid address. Dropping a stream with unread bytes resets the peer, as TCP does. `AsyncWrite::close` shuts down the write half only. Each listener has a bounded accept backlog, 128 by default, set per run with `SimulationBuilder::accept_backlog_capacity`. [Network Faults](../part3-building/10-network-faults.md) lists the fault families.

## DatagramProvider

The contract of DNS, QUIC, statsd or a UDP proxy starts at a datagram, not at a byte stream. The Tokio and the simulated network providers also implement `DatagramProvider`. It is no part of `NetworkProvider`, so a network provider without datagrams stays valid, and generic code asks for it with `where P::Network: DatagramProvider`:

```rust,ignore
pub trait DatagramProvider: Clone + Send + Sync + 'static {
    type UdpSocket: DatagramSocket;

    fn bind_udp(&self, addr: &str) -> impl Future<Output = io::Result<Self::UdpSocket>> + Send;
}

pub trait DatagramSocket: Send + Sync + 'static {
    fn local_addr(&self) -> io::Result<SocketAddr>;
    fn connect(&self, peer: SocketAddr) -> impl Future<Output = io::Result<()>> + Send;
    fn send(&self, buf: &[u8]) -> impl Future<Output = io::Result<usize>> + Send;
    fn send_to(&self, buf: &[u8], to: SocketAddr) -> impl Future<Output = io::Result<usize>> + Send;
    fn recv_from(&self, buf: &mut [u8]) -> impl Future<Output = io::Result<(usize, SocketAddr)>> + Send;

    // The same calls for code that runs its own loop over many sockets.
    fn poll_send(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>>;
    fn poll_send_to(&self, cx: &mut Context<'_>, buf: &[u8], to: SocketAddr) -> Poll<io::Result<usize>>;
    fn poll_recv_from(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<(usize, SocketAddr)>>;
}
```

A datagram arrives whole or not at all. It can arrive twice, or after one that was sent later. A send that returned `Ok` does not mean that it arrived. Code that was written for streams breaks on three more rules:

- A datagram longer than the buffer of the reader is **cut**, and the rest of it is lost.
- The receive queue is **bounded**. A datagram that finds it full is lost, and nobody is told.
- A connected socket hears its peer only. When nobody is bound to the address of the peer, the next call fails **once** with `ConnectionRefused` and does nothing else: a send that reports the refusal did not send. The socket stays usable. A socket that is not connected never learns of a refusal.

Every method takes `&self`, so tasks can share one socket. Async calls wait side by side. The `poll_*` methods keep only the last waker of each direction, as Tokio's do. The trait has no multicast, no broadcast and no socket options.

**Production**: `TokioNetworkProvider` binds a `tokio::net::UdpSocket`. Its `poll_recv_from` also wakes its task for a refusal. Tokio's own wakes it for a datagram only. `CompioNetworkProvider` binds a UDP socket too, through [`LocalDatagramProvider`](#local-providers).

**Simulation**: a process has one address, and its sockets bind that address or the unspecified one. `bind_udp` takes the latency of a `bind`. Datagrams cross the links that streams cross, but nobody repairs a loss for them, drops a second copy or puts them back in order. The receive queue holds 212,992 bytes, the default of Linux. `SimulationBuilder::udp_receive_buffer_bytes` sets it per run. [Network Faults](../part3-building/10-network-faults.md#datagrams) tells what happens to a datagram on its way.

## UnixSocketProvider

Many servers take their orders on a Unix socket: a command line tool on the same host writes a request, and the server answers. The Tokio and the simulated network providers also implement `UnixSocketProvider`. It is no part of `NetworkProvider`, so a network provider without Unix sockets stays valid, and generic code asks for it with `where P::Network: UnixSocketProvider`:

```rust,ignore
pub trait UnixSocketProvider: Clone + Send + Sync + 'static {
    type UnixStream: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    type UnixListener: UnixListenerTrait<UnixStream = Self::UnixStream>;

    fn bind_unix(&self, path: &str) -> impl Future<Output = io::Result<Self::UnixListener>> + Send;
    fn connect_unix(&self, path: &str) -> impl Future<Output = io::Result<Self::UnixStream>> + Send;
    fn pair_unix(&self) -> io::Result<(Self::UnixStream, Self::UnixStream)>;
}

pub trait UnixListenerTrait: Send + Sync + 'static {
    type UnixStream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    fn accept(&self) -> impl Future<Output = io::Result<Self::UnixStream>> + Send;
}
```

The bytes are those of a stream. The address is a **file**, and that is what programs forget:

- `bind_unix` makes the file. Only the program deletes it, with `StorageProvider::delete`. The drop of the listener leaves it there, and so does the death of the process.
- While anything is at the path, a bind there fails with `AddrInUse`. A server that crashed has to delete its own stale file before it can listen again.
- A connect fails with `ConnectionRefused` when the file is there and nobody listens behind it. It fails with `NotFound` when there is no file. A server can tell a stale file from a live server that way.
- A connect does not wait for room in the queue of the listener. When the queue is full, it fails with `WouldBlock`.
- The peer learns of a close at once. Its next write fails with `BrokenPipe`, and its reads still return what was written before.

`pair_unix` makes two streams that are connected to each other, with no file, as `socketpair(2)` does. A path has 107 bytes at most, the limit of Linux. `check_unix_path` refuses a longer one on every backend. The trait has no datagram sockets, no names without a file, no credentials of the peer, and passes no file descriptors.

**Production**: `TokioNetworkProvider` binds and connects the Unix sockets of `tokio::net`, on Unix systems. `CompioNetworkProvider` does the same on compio, through [`LocalUnixSocketProvider`](#local-providers).

**Simulation**: the file is on the simulated disk of the process, and `StorageProvider` finds it there. `bind_unix` and `connect_unix` take the latencies of `bind` and `connect`. Each write takes one `write_latency` to land. A process sees its own disk only, so it never finds the socket of another one. A workload that plays the command line tool of a server asks for the disk of that server, with `ctx.network().with_disk_of(ip)`. [Network Faults](../part3-building/10-network-faults.md#unix-sockets) tells what can go wrong between the two.

## RandomProvider

```rust,ignore
pub trait RandomProvider: Clone + Send + Sync + 'static {
    fn random<T>(&self) -> T where StandardUniform: Distribution<T>;
    fn random_range<T>(&self, range: Range<T>) -> T where T: SampleUniform + PartialOrd;
    fn random_ratio(&self) -> f64 { self.random() }
    fn random_bool(&self, probability: f64) -> bool { self.random_ratio() < probability }
}
```

Only `random` and `random_range` are required. The trait is fully synchronous: random numbers never need to suspend.

**Production**: `TokioRandomProvider` uses `rand::rng()`, thread-local OS entropy.

**Simulation**: `SimRandomProvider` draws from the one seeded `ChaCha8Rng` stream. Every call is counted, so it is part of the replay and of exploration recipes.

## StorageProvider and StorageFile

```rust,ignore
pub trait StorageProvider: Clone + Send + Sync + 'static {
    type File: StorageFile + 'static;

    fn open(&self, path: &str, options: OpenOptions) -> impl Future<Output = io::Result<Self::File>> + Send;
    fn exists(&self, path: &str) -> impl Future<Output = io::Result<bool>> + Send;
    fn delete(&self, path: &str) -> impl Future<Output = io::Result<()>> + Send;
    fn rename(&self, from: &str, to: &str) -> impl Future<Output = io::Result<()>> + Send;
    fn create_dir_all(&self, path: &str) -> impl Future<Output = io::Result<()>> + Send;
    fn list_dir(&self, path: &str) -> impl Future<Output = io::Result<Vec<String>>> + Send;
    fn sync_dir(&self, path: &str) -> impl Future<Output = io::Result<()>> + Send;
}

pub trait StorageFile: Send + Sync + 'static {
    fn sync_all(&self) -> impl Future<Output = io::Result<()>> + Send;
    fn sync_data(&self) -> impl Future<Output = io::Result<()>> + Send;
    fn constraints(&self) -> IoConstraints;
    fn is_direct_io(&self) -> bool;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> impl Future<Output = io::Result<usize>> + Send;
    fn write_at(&self, offset: u64, buf: &[u8]) -> impl Future<Output = io::Result<usize>> + Send;
    fn write_at_durable(&self, offset: u64, buf: &[u8]) -> impl Future<Output = io::Result<usize>> + Send {
        // default: write_at, then sync_data
    }
    // The zero-copy forms: the buffer moves in and comes back with the count.
    fn read_at_aligned(&self, offset: u64, buf: AlignedBuf) -> impl Future<Output = io::Result<(usize, AlignedBuf)>> + Send {
        // default: read_at on the buffer's bytes
    }
    fn write_at_aligned(&self, offset: u64, buf: AlignedBuf) -> impl Future<Output = io::Result<(usize, AlignedBuf)>> + Send {
        // default: write_at on the buffer's bytes
    }
    fn write_at_durable_aligned(&self, offset: u64, buf: AlignedBuf) -> impl Future<Output = io::Result<(usize, AlignedBuf)>> + Send {
        // default: write_at_durable on the buffer's bytes
    }
    fn size(&self) -> impl Future<Output = io::Result<u64>> + Send;
    fn set_len(&self, size: u64) -> impl Future<Output = io::Result<()>> + Send;
    fn allocate(&self, len: u64) -> impl Future<Output = io::Result<()>> + Send;
}
```

The split is the rule. The **provider owns the namespace**: open, exists, delete, rename, directory creation, listing and `sync_dir`. The **file owns already-open bytes**. A `delete` or a `rename` over a name removes the name and nothing else. A file opened before it keeps reading and writing the same bytes, as on Unix, until the last name and the last handle are both gone. The namespace is **per process**: two processes that open `data.db` open two files on two disks.

Three distinctions the trait keeps apart, because production keeps them apart:

- A completed write is **visible**, not durable. Only `sync_all` or `sync_data` makes it survive a crash. `write_at_durable` is the one write that is durable on return, and only for its own bytes: on Linux the Tokio backend issues one `pwritev2(RWF_DSYNC)` (a FUA write on a direct-I/O file whose blocks are allocated), which flushes nothing outside its range. The default runs `write_at` then `sync_data`. The simulator runs `write_at` then a sync of that range only, as `RWF_DSYNC` does.
- File durability is not **directory-entry** durability. After `open(create)`, `write` and `sync_all`, a crash can still leave no name pointing at the file. `sync_dir` on the parent is the call that makes the name durable, as SQLite and PostgreSQL do after a create, delete or rename.
- `set_len` grows the readable range. It does not allocate, initialize or make the length durable. `allocate` is the call that reserves space: `fallocate(2)` mode 0 on Linux, growing the file to at least `len`. The range reads as zeros, a full disk fails there and not on a later write, and the length is still durable only after `sync_all`. The simulator follows Linux: a `set_len` growth is a hole that uses no disk space and cannot fail for space, a later write into the hole can fail with `ENOSPC`, and `allocate` reserves the space at once. An `allocate` of 0 bytes is `EINVAL` on both backends, and a simulated file holds at most 4 GiB: a larger one, such as a length read from a damaged header, fails with `EFBIG` (`ErrorKind::FileTooLarge`). In the simulator `allocate` is a metadata write, as `set_len` is: it needs a handle open for writing, it waits in the disk queue, and it parks on a failed disk.

`OpenOptions` mirrors `std::fs::OpenOptions` (`read`, `write`, `create`, `create_new`, `truncate`) and adds `direct_io(DirectIo::{Disabled, Optional, Required})`. Direct I/O is an option on opening an ordinary file, not a second provider: there is no `BlockProvider`. A direct-I/O file reports its alignment through `constraints()`. **A file has no cursor and no append flag**: `read_at` and `write_at` name their offset, take `&self`, and may transfer fewer bytes than asked. Code that reads or writes a file from start to end wraps it in a `FileCursor`, which keeps one offset and gives `read`, `read_exact`, `read_to_end`, `write`, `write_all` and `seek`. The cursor is one type over any file, so no backend implements stream I/O. Each positioned transfer also has an **owned** form over an `AlignedBuf` (`read_at_aligned`, `write_at_aligned`, `write_at_durable_aligned`): the same transfer and contract, with the buffer moved in and handed back beside the count (dropped on error). It exists for zero copy. A backend that runs I/O on another thread cannot move a borrowed slice there, so the borrowed form pays a copy into its own aligned buffer; the owned form moves the caller's buffer instead. A caller that already holds its bytes in an `AlignedBuf` uses it, any other caller keeps the borrowed form, and neither is a different kind of file. `BlockFile<F>` wraps one open file to add block arithmetic and the loops that turn partial transfers into whole ones. It holds no path and opens nothing. [Storage Faults](../part3-building/11-storage-faults.md) and [Aiming Storage Faults](../part3-building/33-aimed-faults.md) continue there.

**Production**: `TokioStorageProvider` opens the file with `tokio::fs`. Every transfer, sync and size query runs on the blocking pool, and `O_DIRECT` comes from `libc`. The owned transfers move the caller's `AlignedBuf` into the blocking task and back, so `pwrite`, `pwritev2` and `pread` reach the caller's own memory; the borrowed ones copy through a bounce buffer, as a slice cannot cross into a `'static` task.

**Simulation**: the owned transfers keep the trait's defaults, the borrowed transfer on the buffer's bytes, so every fault applies to them unchanged. `StorageEngine` keeps one in-memory image per file. A write through one handle is visible to a read through another, and a block write to both. Open handles have independent pending operations. Every operation returns `Pending` and completes through a scheduled event, with an exact result, so a crash or shutdown completes pending work with errors instead of silence. Each `SimStorageProvider` is scoped to a process IP, which selects that process's disk configuration and degradation episodes. The fault model follows TigerBeetle and FoundationDB: read and write corruption, EIO, the barrier-bounded crash model, misdirected I/O, short transfers, sync lies, unsynced directory-entry loss, and IOPS and bandwidth timing.

## SystemProvider

How busy is this process? FoundationDB reads cumulative counters every few seconds: CPU seconds from `getrusage`, machine CPU from `/proc/stat`, the disk's busy time from `/proc/diskstats`. Two readings and a division give `cpu.usage_cores` and `disk.busy`. `SystemProvider` is that reading:

```rust,ignore
pub trait SystemProvider: Clone + Send + Sync + 'static {
    // Cumulative counters now. `data_dir` selects the disk device.
    fn sample(&self, data_dir: &str) -> io::Result<SystemSample>;
}
```

A `SystemSample` carries the instant `at`, `process_cpu`, the usable `cores`, `machine_busy` and `machine_total`, the run loop's busy time, and the `DiskCounters` of the device that holds `data_dir`: `io_ticks` (time with at least one I/O in flight), `in_flight`, completed `reads` and `writes`, their bytes and their times. `space` is the `DiskSpace` of the filesystem that holds `data_dir` (`statvfs`: `total_bytes` and the `free_bytes` an unprivileged writer may use), or, in simulation, of a disk given a capacity. `process_resident_bytes` is the memory of the process that is in RAM, and `machine_memory` the total and the available memory of the machine. These are the numbers of the machine, also in a container, whose own limit can be far lower. The provider does no arithmetic. Memory and space say how much is used now. Every counter only grows, so a counter that goes back tells the caller the window is not valid.

**Production**: `TokioSystemProvider` reads `getrusage(RUSAGE_SELF)`, `/proc/stat` and the `/proc/diskstats` line whose major and minor numbers match `stat(data_dir)`. On btrfs and overlayfs no line matches, and the provider asks the kernel what is below: the device of a btrfs filesystem that has exactly one, or the device of the upper layer of an overlay, which takes the writes (from the first write in a directory of a lower layer). In every case of doubt `disk` is `None`, because the counters of another disk are worse than none: a btrfs filesystem on many devices, or the root of a container, which cannot see its own layers. Put the data of a container on a volume. Memory comes from `/proc/self/statm` and `/proc/meminfo`. The run loop's busy time is the busiest tokio worker's. Remember that `io_ticks` is iostat's `%util`: on flash and RAID it reaches 100% long before the device runs out of throughput.

**Simulation**: FoundationDB switches its system monitor off in simulation. Moonpool does the opposite. `StorageEngine` counts, per process, the time its disk has at least one operation in flight, parked operations on a failed disk included, so a stall or throttle episode makes `io_ticks` rise. `SimWorld::disk_counters(ip)` returns the same numbers, so a harness can check a process's report against ground truth. With the [CPU model](../part3-building/26-cpu-and-gray-failure.md) on, every poll of the process's tasks costs simulated time on its one core, and `process_cpu`, `machine_busy` and `run_loop_busy` are that core's busy time. With the model off they stay at zero. The world remembers the last 64 samples per process (`SYSTEM_SAMPLES_KEPT`), readable with `ctx.system_samples(ip)`. The simulation has no model of memory, so `process_resident_bytes` and `machine_memory` are `None`: the numbers of the host would change from one run of a seed to the next. A sample draws nothing from the seed.

## The Providers Bundle

```rust,ignore
pub trait Providers: Clone + Send + Sync + 'static {
    type Network: NetworkProvider;
    type Time: TimeProvider;
    type Task: TaskProvider;
    type Random: RandomProvider;
    type Storage: StorageProvider;
    type System: SystemProvider;

    fn network(&self) -> &Self::Network;
    fn time(&self) -> &Self::Time;
    fn task(&self) -> &Self::Task;
    fn random(&self) -> &Self::Random;
    fn storage(&self) -> &Self::Storage;
    fn system(&self) -> &Self::System;
}
```

`TokioProviders::new()` bundles the six production implementations. `SimProviders::new(sim, ip)` bundles the six simulation implementations, scoped to one process IP. Your application code sees `P: Providers` and nothing else.

## Local Providers

A thread-per-core runtime (compio, monoio) pins every task, file and socket to one thread. Its files hold an `Rc` to their descriptor and its futures hold the thread's proactor, so none of them is `Send`, and it cannot implement the traits above. Each `Send` trait has a **local** form: the same methods and the same contract, with no `Send` or `Sync` bound on the trait, its associated types or its futures.

| Local trait | `Send` trait | Blanket impl |
|-------------|--------------|--------------|
| `LocalStorageProvider`, `LocalStorageFile` | `StorageProvider`, `StorageFile` | yes |
| `LocalNetworkProvider`, `LocalTcpListener` | `NetworkProvider`, `TcpListenerTrait` | yes |
| `LocalDatagramProvider`, `LocalDatagramSocket` | `DatagramProvider`, `DatagramSocket` | yes |
| `LocalUnixSocketProvider`, `LocalUnixListener` | `UnixSocketProvider`, `UnixListenerTrait` | yes |
| `LocalTimeProvider` | `TimeProvider` | yes (`timeout` takes a `!Send` future) |
| `LocalTaskProvider` (`spawn_local_task`) | `TaskProvider` | no |
| `LocalProviders` (no task slot) | `Providers` | yes |

```rust,ignore
pub trait LocalStorageFile: 'static {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> impl Future<Output = io::Result<usize>>;
    // ... every StorageFile method, no `+ Send`
}
impl<F: StorageFile> LocalStorageFile for F { /* forwards every method */ }
```

Every `Send` backend implements the local traits through the blanket impls, so the Tokio and simulated providers get them for free. A thread-per-core backend implements only the local traits. Code written once against the local traits runs on every backend, and when the backend is `Send` the futures it builds are `Send` too: the auto traits of the concrete future leak through the generic code, so it can still go to `tokio::spawn`.

**Tasks** have no blanket impl in either direction. A `TaskProvider` cannot spawn a `!Send` future, and a local provider pins its tasks to one thread. A backend that can do both implements both. `CompioTaskProvider` is the production local one. `SimTaskProvider` implements both traits, because the executor runs every task on one thread anyway: a local task inherits the owner and the boot scope, dies with its process, reports its panics, and is scheduled by the same seeded executor. So **local code runs under simulation** unchanged, `Rc<RefCell<..>>` across awaits included. A `Process` or `Workload` future stays `Send`: it spawns the local code with `ctx.task().spawn_local_task(..)` and awaits or detaches the handle, which is `Send` (`crates/moonpool-sim/tests/local_workload.rs`). `ctx.run_local(name, |ctx| async move { .. })` does this for a body that returns an answer: it runs the body as a local task of the process, with its own clone of the context, and returns the answer over a channel.

`LocalProviders` leaves the task slot out so that it can be a blanket impl over `Providers`: every existing bundle is a `LocalProviders`. Code that spawns local tasks takes a `LocalTaskProvider` beside the bundle, or a `ThreadProviders` bundle: a `LocalProviders` with a local task slot (`local_task()`). `SimProviders` is one (through a blanket impl over every `Providers` whose task provider is also local) and `CompioProviders` is one. `TokioProviders` is not. Random and system keep their `Send` traits: their methods are synchronous, so a thread-per-core runtime backs them with the same types Tokio uses.

**The compio backend.** The `compio-providers` feature (off by default) adds a production backend on [compio](https://github.com/compio-rs/compio), a completion-based, thread-per-core runtime: io_uring on Linux (polling where the kernel refuses io_uring), polling on macOS, IOCP on Windows. CI runs its tests on Linux and on macOS. It implements only the local traits:

| Type | Notes |
|------|-------|
| `CompioTaskProvider` | `compio::runtime::spawn`; the handle detaches on drop, as Tokio's does |
| `CompioTimeProvider` | compio's timer; `timer()` equals `now()`; a ready future wins over a ready timeout |
| `CompioNetworkProvider` | compio TCP behind compio's `AsyncStream` adapter (`futures::io`), `TCP_NODELAY` set; a dropped `accept` loses no connection. UDP and Unix sockets are non-blocking ones that compio waits on. They need no adapter: the `poll_*` methods of a UDP socket work, and a write to a Unix socket learns at once that the peer closed |
| `CompioStorageProvider` | each positioned transfer, sync and size query is one driver operation, except the writes of a direct file, which are calls of a blocking thread (see below); the `*_aligned` forms hand the caller's `AlignedBuf` to the kernel |
| `CompioSystemProvider` | the Tokio provider's OS counters; `run_loop_busy` is the CPU time of the calling thread (sample from the runtime's thread) |
| `CompioProviders` | a `LocalProviders` and `ThreadProviders` bundle (random: the thread-local RNG) |

Every call needs a compio runtime on the current thread. Storage opens follow the Tokio backend's direct-I/O policy, from the same code: `DirectIo::Optional` upgrades to `O_DIRECT` where the filesystem allows it, `DirectIo::Required` fails rather than fall back and never creates a file, and a direct file advertises the alignment the kernel reports. The owned `*_aligned` transfers hand the caller's `AlignedBuf` straight to the kernel.

**A killed process and its last write.** A program often takes a lock on its directory, and relies on this: the next process that has the lock is alone on the files. The kernel frees the locks of a process when it ends the process, and it does not wait for a direct write that `io_uring` has in flight: the bytes land later, under the next process. So `CompioStorageProvider` writes a direct file with `pwrite` on a blocking thread. A thread in that call keeps the process, and its locks, until the write is over, as on Tokio. `scripts/check-late-write.sh` kills a writer on a frozen disk to check it. A program that sends its own writes to `io_uring` does not have this protection. compio waits on the runtime thread for a free thread of its pool (256 by default): a program with more direct writes in flight than that raises `ProactorBuilder::thread_pool_limit`.

**Libraries on the local traits.** `moonpool-journal` and `moonpool-rpc` are written against the local traits, so the same code runs on Tokio, on compio and under simulation. The journal takes a `LocalStorageProvider`. The RPC runtime takes an `RpcProviders` bundle: a `LocalProviders` whose values (not its futures or streams) are `Send + Sync`, which every bundle in moonpool is. Over a `Send` backend their futures stay `Send`, and `tests/send.rs` in each crate checks this. On compio, poll the RPC driver and its callers on one thread, for example with `compio::runtime::spawn(driver.run())`. Each crate has a `compio-providers` feature that runs its compio tests and its `backends` example, which compares the two backends (see `docs/benchmarks/`).

**io_uring in containers.** Docker's default seccomp profile blocks the `io_uring_setup`, `io_uring_enter` and `io_uring_register` syscalls, and some hosts turn io_uring off with the `kernel.io_uring_disabled` sysctl. There, compio falls back to its polling driver: the code still works, but without the batched submissions that make the backend worth it. To get io_uring in a container, run it with a seccomp profile that allows those three syscalls.

**Method-name ambiguity.** A concrete Tokio or sim type has both traits' methods under the same names. With both traits in scope, `file.read_at(..)` is ambiguous: import one trait per module, or call through the trait (`LocalStorageFile::read_at(&file, ..)`). Generic code bounded by one trait is not affected. The local traits are not in `prelude`. They have their own: `use moonpool_core::local_prelude::*;` imports every local trait (and `CompioProviders` with `compio-providers`) in one line.

## Resolver

Name resolution is not in the bundle. Most code never resolves a name, and code that does picks its resolver next to its providers.

```rust,ignore
pub trait Resolver: Clone + Send + Sync + 'static {
    fn resolve(&self, target: &str) -> impl Future<Output = io::Result<Vec<SocketAddr>>> + Send;
}
```

The target is the same `host:port` string `connect` takes. A numeric target resolves to itself. An `Ok` answer is never empty: a name with no address is a `NotFound` error, so a caller can tell a failed lookup from a failed connection. Caching and time-to-live belong to the caller.

**Production**: `TokioResolver` (feature `tokio-providers`) calls `tokio::net::lookup_host`. `CompioResolver` (feature `compio-providers`) runs the operating system's lookup on a helper thread and answers over a channel, so its future is `Send` and runs on any executor.

**Simulation**: `ScriptedResolver` answers from a shared table that a fault injector or workload edits while the run goes. Answers are immediate and draw no randomness.

## select!

`moonpool_core::select!`, re-exported as `moonpool_sim::select!` and `moonpool::select!`, is tokio's own `select!` macro with one change. tokio's fair mode polls branches starting at a random index drawn from its thread-local RNG, which is seeded from process entropy when there is no tokio runtime. That is a hole in the replay. Moonpool's macro calls tokio's internal expansion with the start offset drawn from `select_support::select_offset`, which moonpool-sim points at the seeded stream for each iteration. Grammar, limits, `if` preconditions and the 64-branch cap are tokio's, byte for byte.

`select! { biased; … }` forwards verbatim to tokio: source-order polling is already deterministic. Use `biased;` when branches have a natural priority, such as a shutdown or timeout guard. Use the default form when branches are peers racing for the same wake, so the seeds explore both winners.

Which macro you get is decided by cargo feature unification. With core's `select` feature alone, the re-export is tokio's macro verbatim. The moment moonpool-sim enters the build graph, even as a dev-dependency, its `deterministic-select` feature replaces it for every crate in that graph. [Same Code in Production and Simulation](./12-same-code.md) explains what that means for a crate's manifest.

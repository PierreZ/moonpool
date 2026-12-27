# Network Faults

<!-- toc -->

## Connections, Not Packets

Moonpool injects network faults at the **TCP connection level**. FoundationDB made the same choice. A distributed system does not see packets. It sees connections that drop, stall, or report success on one side and failure on the other. Those are the faults that reach application code: reconnection, retries, leader election on disconnect, and reconciliation after a partition.

TigerBeetle simulates packets, which is the right tool for testing a network stack. For an application on top of TCP, connection faults reach the code paths that fail in production.

Some programs do see a packet: a DNS resolver, a QUIC stack, a UDP proxy. Their contract starts at a datagram, and a datagram can go missing. The simulated links carry UDP sockets too: see [Datagrams](#datagrams).

## Turning Faults On

Every network fault lives in `NetworkConfiguration`, under its `chaos` field (a `ChaosConfiguration`). The builder picks a configuration per seed from the `Chaos::Network` entry:

```rust
SimulationBuilder::new()
    .processes(3, || Box::new(Node::new()))
    .workload(Client)
    // Each seed enables a random subset of the fault families.
    .enable_chaos([Chaos::Network(ChaosMode::Swarm), Chaos::BuggifyKnobs])
    .chaos_duration(Duration::from_secs(30))
```

| Entry | Configuration the seed gets |
|-------|-----------------------------|
| none | `NetworkConfiguration::without_chaos()`: the default latencies with every fault family off. Buggify sites in the code under test still fire. |
| `Chaos::Network(ChaosMode::Random)` | `NetworkConfiguration::random_for_seed()`: every family on, with per-seed probabilities, durations and a per-seed `PartitionStrategy`. |
| `Chaos::Network(ChaosMode::Swarm)` | `swarm_for_seed()`: the Random profile, then each family is switched off with 50% probability. The all-off subset is allowed. |

`Chaos::BuggifyKnobs` composes on top. For a seed where a `buggify_knob!` site fires, one knob jumps to an extreme: 2 to 5 clogs per second, 0.5 to 2 partitions per second, random closes and black holes at 1% to 10%. A knob only spikes a family the seed already has. It never turns on a family the swarm turned off. See [Swarm Testing](28-swarm-testing.md) for why "a little of everything" finds fewer bugs than "a lot of a few".

`NetworkConfiguration::fast_local()` is the no-chaos profile for unit tests, with microsecond latencies and `ChaosConfiguration::disabled()`.

## The Fault Families

Each family is one `NetworkFault` variant, one bit of the swarm mask, and a few knobs on `ChaosConfiguration`.

| `NetworkFault` | Knobs | What it finds |
|----------------|-------|---------------|
| `Clog` | `clog_rate` (clogs per simulated second), `clog_duration` (100 to 300 ms) | Code that assumes a write lands promptly. One IP's sends, receives or both stall on every connection and UDP socket, then resume in order (FoundationDB's `RandomClogging`). |
| `Partition` | `partition_rate` (partitions per simulated second), `partition_duration`, `partition_strategy` | Split brain, quorum loss, failure detectors. See below. |
| `BitFlip` | `bit_flip_probability`, `bit_flip_min_bits`/`max_bits` (1 to 32), `bit_flip_cooldown` | Missing checksums. The flip count follows a power law. |
| `RandomClose` | `random_close_probability`, `random_close_cooldown`, `random_close_explicit_ratio` (30%) | Reconnection and redelivery. 30% of closes return an error, 70% go silent, FoundationDB's ratio. A close that cuts the receive side discards the unread bytes, so the next read fails with `ConnectionReset`, never a clean EOF: a protocol that frames by EOF must not take a cut message as complete. A close that cuts the send side puts nothing on the wire; when the application then closes the stream, the close sends an RST, never a FIN, for the same reason, and a FIN that still waited behind the lost bytes does not go out. |
| `ConnectFailure` | `connect_failure_mode` (`Disabled`, `AlwaysFail`, `Probabilistic`), `connect_failure_probability` | Missing connect timeouts. In `Probabilistic` mode a buggified connect fails with `ConnectionRefused` (or, one time in five, `HostUnreachable`). A small share of the others (one in ten) hangs like an unanswered SYN: after 127 simulated seconds it fails with `TimedOut`, as Linux does. |
| `ClockDrift` | `clock_drift_enabled`, `clock_drift_max` (100 ms) | Leases, TTLs, anything that compares clocks across nodes. |
| `BuggifiedDelay` | `buggified_delay_enabled`, `buggified_delay_max`, `buggified_delay_probability` (25%) | Timeouts. `TimeProvider::sleep` stretches by a power-law delay, only inside the chaos window. |
| `PairLatency` | `max_pair_latency` (off at `ZERO..ZERO`) | A stably slow peer. Each ordered IP pair draws one extra latency at first contact and keeps it for the run (FoundationDB's `SimClogging`). One pair in a hundred (`slow_link_probability`) is a slow link too: it carries 64 KiB at a time, so 100 ms of latency leave it 640 KB each second. |
| `BlackHole` | `black_hole_probability`, `black_hole_cooldown`, `idle_drop_rate` | Requests without a deadline, and pooled connections without keep-alive. See below. |
| `DatagramLoss` | `datagrams.loss_probability` | A protocol over UDP that sends once and waits forever. It strikes datagrams only, never a stream. See [Datagrams](#datagrams). |
| `DatagramDuplication` | `datagrams.duplication_probability`, `datagrams.lateness` | A request that is applied two times. An old answer that is taken for the answer to a new question. |
| `DatagramReordering` | `datagrams.reordering_probability`, `datagrams.lateness` | Code that takes the last datagram to arrive for the last one sent. |

Bit flips are off in the default profile, because TCP delivers what was written: only a protocol that checksums its frames can tell a flip from data. FoundationDB flips bits only where `FlowTransport` verifies a packet checksum. If your protocol has no checksum (HTTP/2, gRPC), mask the family out.

Two shapes need no chaos surface and are not families. They are [buggify](./08-buggify.md) sites, each active on half the seeds: **short writes** and **short reads**. A write delivers a random prefix of up to `partial_write_max_bytes` (1000), and a read returns a random prefix of what is buffered, up to `partial_read_max_bytes`, always at least one byte, because a zero-byte read means EOF. Code that calls `read` once and expects a whole message breaks here first.

A fault coin is only rolled when an operation can make progress. A re-poll of a read with no data, or a write under backpressure, returns `Pending` and draws nothing, so runtime-specific spurious polls do not shift the seed.

## Partitions

A partition cuts one direction between two IPs. Random partitions arrive as a Poisson process in simulated time, at `partition_rate` per second. The count does not grow with traffic: a busy run and a quiet run see the same number. At most one random partition is in force at a time. The next one is drawn from the moment the current one heals, so every partition is followed by a healed gap (TigerBeetle's partition stability). A sampled profile draws partitions of 0.1 to 3 s, and on one seed in four partitions of 5 to 30 s: longer than the call timeouts of a typical system, so a stale leader keeps running with its memory and the bytes held in flight arrive late at heal. Clogs arrive the same way, at `clog_rate` per second for the whole network, and may overlap as in FoundationDB.

`partition_strategy` decides who is cut when a partition arrives:

| Strategy | Cut |
|----------|-----|
| `Random` | A random group: each node joins the cut side with probability one half |
| `UniformSize` | A random group of 1 to n-1 nodes from the rest |
| `IsolateSingle` | One node from everyone |
| `IsolateZone` | Every process of one zone from the rest |
| `IsolateDatacenter` | Every process of one datacenter from the rest |
| `AsymmetricSend` | One node's outgoing traffic only |
| `AsymmetricRecv` | One node's incoming traffic only |
| `Bridge` | Two sides cut from each other, and one bridge node that still reaches both |
| `RandomPairs` | Each pair of nodes cut with probability one half, both directions, drawn independently: usually a partial cut |

`IsolateZone` and `IsolateDatacenter` read the [`.cluster()`](27-process-groups.md) topology. Without one they fall back to `Random`, so every seed can draw them. The asymmetric pair finds the split brain where a node hears every heartbeat but nobody hears its answers. Each arm records its own fault event (`SendPartitionCreated`, `RecvPartitionCreated`) on the timeline. `Bridge` and `RandomPairs` are partial partitions: reachability is no longer transitive. Two nodes that cannot talk share a peer that talks to both, so a leader can hear a majority whose members do not hear each other (Jepsen's `bridge` nemesis). `Bridge` needs three nodes and isolates one node with fewer. Every strategy picks among the IPs with an open connection or a UDP socket, so a process with neither is cut from no one. A sampled profile draws each of the nine strategies on one seed in nine.

A partition **stalls** the bytes of a stream. It never drops them. (It does drop [datagrams](#datagrams).) A chunk queued or in flight on the cut direction freezes where it is and is re-timed by the length of the cut when the partition heals, with no new random draw. The peer reads the original bytes in order, or sees the connection fail. It never reads a later chunk in place of a missing one, which would corrupt the next frame of h2 on the same connection. A FIN is a chunk like any other, so the peer sees the last bytes, then EOF, never EOF first.

A partition also holds a **connect**. A TCP handshake crosses the link in both directions, so a cut of one direction is enough: `connect` waits, and it returns at the heal, with no new random draw. The answer comes from the server that listens at the heal: it refuses the connect when nothing listens there, and a server that restarted during the cut takes it. When the cut lasts, the connect fails with `TimedOut` 127 simulated seconds after the call, which is where Linux stops its SYN retries. A connect that already waits for room in a full accept backlog does not see the cut before the listener has room. Put a timeout around a connect, as in production.

A scripted injector cuts and heals by hand:

```rust
// Inside a FaultInjector: isolate the leader for two seconds.
ctx.partition(&leader, &follower)?;
if ctx.time().sleep(Duration::from_secs(2)).await.is_err() {
    return Ok(()); // the run is shutting down
}
ctx.heal_partition(&leader, &follower)?;
```

`FaultContext::partition` cuts both directions. `FaultContext::heal_partition` and `is_partitioned` complete the set. On `SimWorld`, `partition_pair(from, to, duration)` adds one directed entry, `restore_partition(from, to)` removes both, and `partition_send_from(ip, duration)` / `partition_recv_to(ip, duration)` are the one-way cuts. A new cut on a pair, a sender or a receiver that is already cut keeps the later of the two deadlines, as clogs do: a short random partition never shortens a long scripted one.

## Black Holes

A silent close ends in EOF. A black hole never ends. When the coin fires, one direction (this side's sends, the peer's, or both) starts delivering nothing. Bytes are accepted into the send window and vanish. The peer's reads stay `Pending` with no data and no EOF. Both ends look alive. Only the caller's own deadline can notice, which is the point: a request without a timeout hangs here forever.

```rust
let mut config = NetworkConfiguration::fast_local();
config.chaos.black_hole_probability = 0.0001; // per I/O, like random close
config.chaos.black_hole_cooldown = Duration::from_secs(5);
```

A black hole is permanent for its connection. The only way out is a new connection. A process kill still resets its connections, so a hung peer is never mistaken for a dead one. A closed socket behind the hole stays silent while its host lives: the hole swallows its FIN, and the RST that a late write would draw. `SimWorld::black_hole_connection(id, hole_send, hole_recv)` is the scripted form.

The coin above fires only on I/O, so it cannot reach a connection that carries no traffic. The **idle drop** can. While the family is on, a Poisson process in simulated time (`idle_drop_rate`, 0.05 per second by default) picks one idle connection (nothing queued, nothing in flight, nothing unread) and black-holes both of its directions, as a NAT or a load balancer forgets a pooled connection. The next request on it hangs until its deadline. With the family off, the idle drop draws nothing.

## The Time a Segment Takes

A chunk of data, a FIN and an RST cross the link the same way: one sample of `write_latency`, plus the fixed latency of the pair (`max_pair_latency` and `link_latency`), times the gray failure of the slower end. So a peer never learns of a close or a death sooner than the link could tell it. A `connect()` takes one sample of `connect_latency` plus the fixed latency there and back, times the same factor.

## Closing a Connection

Moonpool models three ways a connection ends, and your protocol must survive all three:

- **Graceful close**: the closer's FIN goes behind every queued byte. The peer reads everything, then EOF. Dropping a drained stream does this, and so does `SimWorld::close_connection`. The closed socket can no longer read: data that reaches it draws one RST, as in a kernel. So a peer that keeps writing after the close has its first write accepted, and its writes fail once the RST lands. A writer parked on a full window wakes to the same error. The error depends on what landed first, as on Linux. An RST behind the FIN gives `BrokenPipe`, and the reader loses nothing: the unread reply and the EOF stay. An RST with no FIN before it (the late bytes reached the closer while a partition still held its last reply and its FIN) gives `ConnectionReset`, and what the closer still had queued is gone.
- **Write shutdown**: `AsyncWrite::close` sends the FIN, further writes fail with `BrokenPipe`, and the read half stays open. The reply to an EOF-delimited request still arrives.
- **Abort**: no FIN, no drain. The aborting side is reset at once, and an RST goes on the wire behind the bytes it already sent. The RST takes the link latency and a partition holds it, so the peer gets the reset on its next read or write after the RST lands, never at the same instant. When a FIN landed first, the rule above holds: writes fail with `BrokenPipe`, and the reader keeps its bytes and the EOF. This is true for the RST of a dead process too. Dropping a stream with unread bytes does this, and so do `SimWorld::close_connection` with unread bytes and `SimWorld::close_connection_abort`.

A process death is not an instant reset of both ends. The dead side's bytes already on the wire still land, so the last reply that a process wrote before it died can still arrive. What it queued but did not send, and what it received but did not read, is gone. A stream the process had already closed is the exception when the host lives on: the kernel owns that socket, so its queued bytes and its FIN still go out. Then the peer learns of the death through the network:

- **The host lives on** (a kill, an expired grace period, a restart in place, `RebootKind::KillKeepCache`, a retired process): the host sends an RST behind those bytes. The RST takes the link latency, and a partition holds it until the heal.
- **The host lost power** (`RebootKind::Crash`, `RebootKind::CrashAndWipe`, an outage): nothing is sent. A peer that only reads waits until its own deadline. A peer that writes gets an RST back one round trip later.

So crashes exercise timeouts and failure detectors. `SimWorld::kill_connections_for_ip(ip, DeathNotice::Reset | DeathNotice::Silent)` is the scripted form. A connection that no application accepted yet lives only in a listener backlog, and it is still reset at once on both sides.

HTTP/1.1 chunked bodies and gRPC trailers both depend on reading after the peer's shutdown. A simulator with only aborts never finds those bugs.

## Datagrams

A UDP socket ([`DatagramProvider`](../part2-foundations/07-provider-traits.md#datagramprovider)) uses the links that streams use, with the same latency, the same slow pairs and the same gray failures. Each datagram takes one sample of the latency. Datagrams from one address to another arrive in the order they left, except those that a fault holds back.

What differs is that nobody repairs a loss. A datagram goes missing in three ways, and its sender is never told:

- **On the link.** While the `DatagramLoss` family is on, each datagram for another host rolls one coin as it leaves. A sampled profile loses 0.1 to 2% of them, and 5 to 30% on one seed in four.
- **In a partition.** A cut loses each datagram that leaves or lands while it lasts. A stream gets its bytes at the heal. A datagram is gone.
- **At a slow reader.** The receive queue of a socket holds 212,992 bytes, and each datagram takes its length plus 832 bytes of it, as on Linux. That is room for 256 empty datagrams. One that finds no room is lost. Set a small queue with `udp_receive_buffer_bytes`, and a short run reaches this case.

TCP also drops a second copy and restores the order. Nobody does that for a datagram, and two more families show it:

- **Twice.** While the `DatagramDuplication` family is on, some datagrams arrive a second time. The copy travels on its own and comes late.
- **Out of order.** While the `DatagramReordering` family is on, some datagrams come late, and those sent after them do not wait.

`datagrams.lateness` says how late: 1 to 10 ms by default, and up to half a second in a sampled profile. That is long enough for a copy to come after the answer to the first one, or after the next question. A sampled profile draws the probability of each family as it draws the loss.

The faults of the links strike datagrams as they strike streams. A clog holds them: a send waits, and a reader does not see what arrived until the clog ends. Bits flip in them, so a protocol with no checksum of its own takes damage for data. A host does not lose, double, hold back or clog what it sends to itself.

A datagram for a port that nobody holds sends a **refusal** back, as ICMP does. Only a socket connected to that address hears it, one link latency later: its next call fails once with `ConnectionRefused`. The refusal can be lost on its way too, so a client that waits for it to notice a dead server waits forever on some seeds. When a process dies, its sockets close and nobody is told. What it sent still lands, and a datagram that reaches its host later is refused.

A program that sends no datagram draws nothing for these faults, and its report does not list the three families.

## Unix Sockets

A Unix socket ([`UnixSocketProvider`](../part2-foundations/07-provider-traits.md#unixsocketprovider)) joins two programs of one host. No link is between them, so no fault family strikes it: nothing cuts it, clogs it or flips its bits, and no partition reaches it. Four things still go wrong, as they do on one machine:

- **The peer dies.** Its sockets close at that instant, whatever killed it. The other end reads what was written before. Then it gets the end of the stream, or `ConnectionReset` if the dead process left bytes unread.
- **The file stays.** The next run of a server finds the file of the last one, and its bind fails with `AddrInUse` until it deletes that file. [Attrition](09-attrition.md) asks this question at every reboot. A server that never deletes the file never comes back.
- **The queue is full.** `accept_backlog_capacity` bounds it, and the next connect fails with `WouldBlock`.
- **The reader is slow.** The send buffer holds 212,992 bytes, and Linux counts its own overhead in them: 278 writes of one byte fill it. A write that finds too little room is short. The next one waits until three quarters of the buffer are free.

## Deployment Shape

Four builder settings describe the network rather than break it. They apply on every seed and draw no randomness. The window has a draw as its default, and the method replaces it:

| Builder method | Default | Effect |
|----------------|---------|--------|
| `.link_latency(LinkLatencyConfig)` | none | Per-distance one-way latency: `same_machine` 10 to 50 µs, `same_zone` 100 to 500 µs, `same_datacenter` 0.5 to 2 ms, `cross_datacenter` 20 to 80 ms. Each IP pair samples once at first contact. Needs a `.cluster()` topology. |
| `.tcp_send_window_bytes(n)` | sized for each link | The end-to-end byte window per direction. By default each stream draws a window of up to 5 MB, and never less than 25 MB each second need over the latency of its link, as in FoundationDB. A value fixes the window of every link, the slow ones too. Credit returns only when the peer's application reads. A small window makes a slow reader back its writer up early. |
| `.accept_backlog_capacity(n)` | 128 | Unaccepted connections per listener. A full backlog parks `connect()` until an `accept()` returns. A full Unix listener fails the next `connect_unix()`. |
| `.udp_receive_buffer_bytes(n)` | 212,992 | Receive queue of each UDP socket. A small one makes a slow reader lose datagrams early. |

A writer parks only when the window is full. It wakes once the free window is half of what is still outstanding, a third of the window when it filled, the mark Linux uses for a blocked writer. If every byte a reader frees woke the writer, a stream that stays full would move one or two bytes per write and spend a few simulation events on every byte (**silly-window syndrome**). Flow control is entropy-neutral: a `Pending` on a full window and the wake after a read draw nothing. Congestion control and retransmission are out of scope. The model is a reliable ordered byte stream with a bounded number of bytes outstanding.

## Masks and Recovery

A `NetworkFaultMask` removes a family after the seed's profile is sampled. It draws nothing, so the seed's other values, its RNG call count and any exploration recipe stay the same:

```rust
SimulationBuilder::new()
    .enable_chaos([Chaos::Network(ChaosMode::Swarm)])
    // gRPC over h2 has no frame checksum: a flipped bit is just data.
    .network_fault_mask(NetworkFaultMask::all().without(NetworkFault::BitFlip))
```

A mask only removes. `NetworkFaultMask::all()` is the default and changes nothing.

At the `chaos_duration` cutoff the runner calls `SimWorld::enter_recovery_mode()`. It zeroes every fault probability, heals every partition and makes every machine healthy. It does not repair damage: flipped bytes stay flipped, a lost datagram stays lost, a closed connection stays closed, a black hole stays open, and a pair latency already sampled stays slow. The quiet tail is where the reconnect has to happen. The [Configuration Reference](../appendix/03-configuration.md) lists the full boundary contract, and the [Fault Reference](../appendix/04-fault-reference.md) lists every knob.

One FoundationDB result is worth keeping in mind when you write a [custom injector](31-custom-faults.md): **restoring connections in reverse order of disconnection finds more bugs than restoring them in order**. Will Wilson calls it swizzling, and nobody reasoned their way to it. The simulator tried both and the data decided.

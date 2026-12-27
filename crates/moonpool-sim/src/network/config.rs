//! # Network Chaos Configuration
//!
//! This module provides configuration for network chaos testing, following
//! FoundationDB's battle-tested simulation approach and TigerBeetle's deterministic
//! testing patterns.
//!
//! ## Connection Failure Modes
//!
//! | Failure | Config Field | Default | Real-World Scenario |
//! |---------|--------------|---------|---------------------|
//! | Random close | `random_close_probability` | 0.001% | Reconnection logic, message redelivery, connection pooling |
//! | Close error surfacing | `random_close_explicit_ratio` | 30% explicit | Immediate-error vs timeout-based detection |
//! | Black hole | `black_hole_probability` + `black_hole_cooldown` | 0% | Missing request timeouts, keep-alive / heartbeat detection, half-open connections |
//! | Idle drop | `idle_drop_rate` (black-hole family) | 0.05/s, while black holes are on | A pooled connection that a NAT or a load balancer forgot |
//! | Connect failure | `connect_failure_mode` | Probabilistic | Connection establishment retries, timeout handling |
//!
//! ## Network Latency & Congestion
//!
//! | Delay Type | Config Field | Default | Real-World Scenario |
//! |------------|--------------|---------|---------------------|
//! | Operation latency | `bind/accept/connect/write_latency` | Various ranges | Timeout settings, async operation ordering |
//! | Write clogging | `clog_rate` + `clog_duration` | 0/s, 100-300ms | Backpressure handling, flow control |
//! | Read clogging | Same as write | Same | Symmetric flow control |
//! | Clock drift | `clock_drift_enabled` + `clock_drift_max` | true, 100ms | Lease expiration, distributed consensus, TTL handling |
//! | Buggified delay | `buggified_delay_enabled` + `buggified_delay_max` | true, 100ms | Race conditions, timing-dependent bugs |
//!
//! ## Network Partitions
//!
//! | Partition Type | Config/Method | Default | Real-World Scenario |
//! |----------------|---------------|---------|---------------------|
//! | Random partition | `partition_rate` + `partition_duration` | 0/s, 200ms-2s (per seed: 0.1-3 s, or 5-30 s on one seed in four) | Split-brain, quorum loss, stale leader, leader election |
//! | Directed pair | `partition_pair()` | Manual | One-way loss between two nodes |
//! | Pair restore | `restore_partition()` | Manual | Heals both directed pair entries |
//! | Send-only block | `partition_send_from()` | Manual | Asymmetric network failures |
//! | Recv-only block | `partition_recv_to()` | Manual | Asymmetric network failures |
//! | Partition strategy | `partition_strategy` | Random | Different failure patterns (uniform, isolate) |
//! | Zone / datacenter cut | `partition_strategy = IsolateZone` / `IsolateDatacenter` | Random | Rack or region loss (needs a locality topology) |
//! | One-way cut | `partition_strategy = AsymmetricSend` / `AsymmetricRecv` | Random | Half-reachable node, failure detector confusion |
//! | Partial cut | `partition_strategy = Bridge` / `RandomPairs` | Random | Non-transitive reachability: a bridge node, or random cut pairs |
//!
//! ## Data Integrity Faults
//!
//! | Fault | Config Field | Default | Real-World Scenario |
//! |-------|--------------|---------|---------------------|
//! | Bit flip | `bit_flip_probability` + `bit_flip_min/max_bits` | 0 (off), 1-32 bits | CRC/checksum validation, data corruption detection |
//!
//! ## Datagrams
//!
//! The faults above strike datagrams too: a partition loses them, a clog holds
//! them, bits flip in them. [`DatagramChaos`] adds what a stream never sees.
//!
//! | Fault | Config Field | Default | Real-World Scenario |
//! |-------|--------------|---------|---------------------|
//! | Datagram loss | `datagrams.loss_probability` | 0.0005% | Retransmission, request timeouts, probes that get no answer |
//! | Datagram duplication | `datagrams.duplication_probability` | 0 (off) | Requests that must be idempotent, an answer that comes again later |
//! | Datagram reordering | `datagrams.reordering_probability` | 0 (off) | Sequence numbers, an answer that comes after the next question |
//! | Lateness | `datagrams.lateness` | 1-10 ms | How late the second copy and the datagram out of order are |
//!
//! ## Partial Write/Read Simulation
//!
//! | Feature | Config Field | Default | Real-World Scenario |
//! |---------|--------------|---------|---------------------|
//! | Short writes | `partial_write_max_bytes` | 1000 bytes | TCP fragmentation handling, message framing |
//! | Short reads | `partial_read_max_bytes` | 1000 bytes | TCP short reads, message reassembly / framing |
//!
//! ## Configuration Examples
//!
//! ### Fast Local Testing (No Chaos)
//! ```rust
//! use moonpool_sim::network::{NetworkConfiguration, ChaosConfiguration};
//!
//! let config = NetworkConfiguration::fast_local();
//! // All chaos disabled, minimal latencies
//! ```
//!
//! ### Full Chaos Testing
//! ```rust
//! use moonpool_sim::network::{NetworkConfiguration, ChaosConfiguration};
//!
//! let config = NetworkConfiguration::random_for_seed();
//! // Randomized chaos parameters for comprehensive testing
//! ```
//!
//! ### Custom Configuration
//! ```rust
//! use moonpool_sim::network::{NetworkConfiguration, PartitionStrategy};
//!
//! let mut config = NetworkConfiguration::default();
//! config.chaos.partition_strategy = PartitionStrategy::IsolateSingle;
//! config.chaos.partition_rate = 0.2; // one partition every 5 s on average
//! ```
//!
//! ## FDB/TigerBeetle References
//!
//! - Random close: FDB sim2.actor.cpp:580-605
//! - Partitions: FDB SimClogging, TigerBeetle partition modes
//! - Bit flips: FDB FlowTransport.cpp:1326 (`scanPackets`, `buggify(0.0001)`)
//! - Clock drift: FDB sim2.actor.cpp:1058-1064
//! - Connect failures: FDB sim2.actor.cpp:1243-1250
//! - Datagram loss: FDB sim2.actor.cpp:2714 (`UDPSimSocket`, `randomDropPacket`)
//! - Datagram duplication: `TigerBeetle` `packet_simulator.zig` (`packet_replay_probability`)
//! - Datagram reordering: FDB sim2.actor.cpp:2748 (each datagram takes a random delay of its own)

use crate::locality::LinkClass;
use crate::sim::rng::{
    sim_random_bool, sim_random_f64, sim_random_range, sim_random_range_or_default,
};
use std::ops::Range;
use std::time::Duration;

/// Network partition strategy for chaos testing.
///
/// Controls how nodes are selected for partitioning during chaos testing.
/// `TigerBeetle` ref: packet_simulator.zig:12-488
///
/// # Real-World Scenario
///
/// Different partition strategies test different failure modes:
/// - Random: General chaos, unpredictable failures
/// - `UniformSize`: Tests various quorum sizes and split scenarios
/// - `IsolateSingle`: Tests single-node isolation (common in production)
/// - `IsolateZone` / `IsolateDatacenter`: Tests correlated, topology-shaped cuts
///   (rack or region loss)
/// - `AsymmetricSend` / `AsymmetricRecv`: Tests one-way reachability, where a node
///   still hears the cluster but cannot answer (or the reverse)
/// - `Bridge` / `RandomPairs`: Tests non-transitive reachability, where two
///   nodes that cannot talk share a peer that talks to both
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PartitionStrategy {
    /// A random group: each node joins the cut side with probability one
    /// half, and the cut side loses every pair to the rest.
    #[default]
    Random,

    /// Uniform size partitions - randomly choose partition size from 1 to n-1 nodes.
    /// `TigerBeetle` pattern: creates partitions of varying sizes to test different
    /// quorum scenarios.
    UniformSize,

    /// Isolate single node - always partition exactly one node from the rest.
    /// Tests the common production scenario where a single node becomes unreachable.
    IsolateSingle,

    /// Isolate a whole zone - cut every process of one random zone from the rest.
    ///
    /// Models a rack or availability-zone loss, where collocated processes fail
    /// together. Requires a locality topology
    /// ([`SimWorld::set_localities`](crate::SimWorld::set_localities), installed by
    /// [`.cluster()`](crate::SimulationBuilder::cluster)); without one it degrades
    /// to [`Random`](Self::Random) selection.
    IsolateZone,

    /// Isolate a whole datacenter - cut every process of one random datacenter
    /// from the rest.
    ///
    /// Models a region-level network cut, the classic cross-datacenter replication
    /// test. Degrades to [`Random`](Self::Random) without a locality topology.
    IsolateDatacenter,

    /// Block all *outgoing* traffic from one random node (one-way cut).
    ///
    /// The node still receives, so it keeps seeing cluster traffic while its own
    /// replies vanish (the failure mode that breaks naive failure detectors).
    /// FDB models the same asymmetry with its send-side clogging.
    AsymmetricSend,

    /// Block all *incoming* traffic to one random node (one-way cut).
    ///
    /// The mirror of [`AsymmetricSend`](Self::AsymmetricSend): the node keeps
    /// sending, but hears nothing back.
    AsymmetricRecv,

    /// A bridge: the nodes split into two sides that cannot reach each
    /// other, and one bridge node still reaches both (Jepsen's `bridge`
    /// nemesis). Reachability is no longer transitive: two nodes that cannot
    /// talk share a peer that talks to both, so a leader may hear a majority
    /// that does not hear each other. Needs three nodes; with fewer it
    /// isolates one node.
    Bridge,

    /// Random pairs: each pair of nodes is cut with probability one half, in
    /// both directions, drawn independently. The cut is usually partial and
    /// non-transitive: a node reaches some peers and not others.
    RandomPairs,
}

/// Connection establishment failure mode for fault injection.
///
/// Controls how connection attempts fail during chaos testing.
/// FDB ref: sim2.actor.cpp:1243-1250 (`SIM_CONNECT_ERROR_MODE`)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectFailureMode {
    /// Disabled - no connection failures injected
    #[default]
    Disabled,
    /// Always fail with `ConnectionRefused` when buggified
    AlwaysFail,
    /// Probabilistic: a buggified connect is refused with probability
    /// [`ChaosConfiguration::connect_failure_probability`] (`ConnectionRefused`,
    /// or sometimes `HostUnreachable`). A small share of the other buggified
    /// connects hangs like an unanswered SYN and fails with `TimedOut` after
    /// 127 simulated seconds; the rest connect normally.
    Probabilistic,
}

/// A network fault family that can be retained or suppressed by a
/// [`NetworkFaultMask`].
///
/// The mask only suppresses faults selected by a network chaos profile; it
/// never enables a family whose sampled probability or mode is already off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkFault {
    /// Write-delivery clogging.
    Clog,
    /// Directed network partitions.
    Partition,
    /// In-flight data bit-flip corruption.
    BitFlip,
    /// Spontaneous connection closes during I/O.
    RandomClose,
    /// Connection-establishment failures and hangs.
    ConnectFailure,
    /// One world-wide drift of `timer()` ahead of `now()` (never behind,
    /// no rate error). It is not per node: per-process clocks are
    /// [`Chaos::Clocks`](crate::Chaos::Clocks).
    ClockDrift,
    /// Buggify-driven extra timer delay.
    BuggifiedDelay,
    /// Permanent per-IP-pair latency degradation.
    PairLatency,
    /// Connections whose sends vanish silently and forever.
    BlackHole,
    /// Datagrams lost on their way. Streams never lose anything.
    DatagramLoss,
    /// Datagrams that arrive twice.
    DatagramDuplication,
    /// Datagrams that arrive after some of those that were sent later.
    DatagramReordering,
}

impl NetworkFault {
    /// Every network fault family, in mask order.
    pub const ALL: [Self; 12] = [
        Self::Clog,
        Self::Partition,
        Self::BitFlip,
        Self::RandomClose,
        Self::ConnectFailure,
        Self::ClockDrift,
        Self::BuggifiedDelay,
        Self::PairLatency,
        Self::BlackHole,
        Self::DatagramLoss,
        Self::DatagramDuplication,
        Self::DatagramReordering,
    ];

    /// The family's name in `snake_case`, as the `chaos_families` fault
    /// event writes it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Clog => "clog",
            Self::Partition => "partition",
            Self::BitFlip => "bit_flip",
            Self::RandomClose => "random_close",
            Self::ConnectFailure => "connect_failure",
            Self::ClockDrift => "clock_drift",
            Self::BuggifiedDelay => "buggified_delay",
            Self::PairLatency => "pair_latency",
            Self::BlackHole => "black_hole",
            Self::DatagramLoss => "datagram_loss",
            Self::DatagramDuplication => "datagram_duplication",
            Self::DatagramReordering => "datagram_reordering",
        }
    }

    const fn bit(self) -> u16 {
        match self {
            Self::Clog => 1 << 0,
            Self::Partition => 1 << 1,
            Self::BitFlip => 1 << 2,
            Self::RandomClose => 1 << 3,
            Self::ConnectFailure => 1 << 4,
            Self::ClockDrift => 1 << 5,
            Self::BuggifiedDelay => 1 << 6,
            Self::PairLatency => 1 << 7,
            Self::BlackHole => 1 << 8,
            Self::DatagramLoss => 1 << 9,
            Self::DatagramDuplication => 1 << 10,
            Self::DatagramReordering => 1 << 11,
        }
    }
}

/// A deterministic allow-mask for per-seed network fault profiles.
///
/// [`NetworkFaultMask::all`] is the default. Removing a family makes that
/// family inert after the builder has sampled its Random or Swarm profile,
/// without consuming either simulation or configuration randomness. This
/// makes the mask safe for frontier exploration and exact recipe replay.
///
/// Partial reads and writes are TCP behavior exercised by buggify rather than
/// independently sampled fault families, so this mask deliberately leaves
/// them unchanged.
///
/// # Example
///
/// ```
/// use moonpool_sim::{NetworkFault, NetworkFaultMask};
///
/// let mask = NetworkFaultMask::all().without(NetworkFault::BitFlip);
/// assert!(!mask.contains(NetworkFault::BitFlip));
/// assert!(mask.contains(NetworkFault::Partition));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkFaultMask(u16);

impl Default for NetworkFaultMask {
    fn default() -> Self {
        Self::all()
    }
}

impl NetworkFaultMask {
    const ALL: u16 = (1 << 12) - 1;

    /// The families that strike datagrams only.
    const DATAGRAMS: u16 = NetworkFault::DatagramLoss.bit()
        | NetworkFault::DatagramDuplication.bit()
        | NetworkFault::DatagramReordering.bit();

    /// Retain every selected network fault family.
    #[must_use]
    pub const fn all() -> Self {
        Self(Self::ALL)
    }

    /// Suppress every network fault family.
    #[must_use]
    pub const fn none() -> Self {
        Self(0)
    }

    /// Return a mask that also retains `fault`.
    #[must_use]
    pub const fn with(self, fault: NetworkFault) -> Self {
        Self(self.0 | fault.bit())
    }

    /// Return a mask that suppresses `fault`.
    #[must_use]
    pub const fn without(self, fault: NetworkFault) -> Self {
        Self(self.0 & !fault.bit())
    }

    /// Return whether `fault` is retained by this mask.
    #[must_use]
    pub const fn contains(self, fault: NetworkFault) -> bool {
        self.0 & fault.bit() != 0
    }

    /// The families that a sampled configuration has on: the inverse of
    /// applying a mask. A seed's Random or Swarm profile, after the caller's
    /// mask, gives the families that can fire in its run.
    #[must_use]
    pub fn of(chaos: &ChaosConfiguration) -> Self {
        let on = [
            (NetworkFault::Clog, chaos.clog_rate > 0.0),
            (NetworkFault::Partition, chaos.partition_rate > 0.0),
            (NetworkFault::BitFlip, chaos.bit_flip_probability > 0.0),
            (
                NetworkFault::RandomClose,
                chaos.random_close_probability > 0.0,
            ),
            (
                NetworkFault::ConnectFailure,
                chaos.connect_failure_mode != ConnectFailureMode::Disabled,
            ),
            (NetworkFault::ClockDrift, chaos.clock_drift_enabled),
            (NetworkFault::BuggifiedDelay, chaos.buggified_delay_enabled),
            (
                NetworkFault::PairLatency,
                chaos.max_pair_latency.end > Duration::ZERO,
            ),
            (NetworkFault::BlackHole, chaos.black_hole_probability > 0.0),
            (
                NetworkFault::DatagramLoss,
                chaos.datagrams.loss_probability > 0.0,
            ),
            (
                NetworkFault::DatagramDuplication,
                chaos.datagrams.duplication_probability > 0.0,
            ),
            (
                NetworkFault::DatagramReordering,
                chaos.datagrams.reordering_probability > 0.0,
            ),
        ];
        on.into_iter()
            .filter(|(_, on)| *on)
            .fold(Self::none(), |mask, (fault, _)| mask.with(fault))
    }

    /// The names of the families this mask retains, comma separated, in mask
    /// order.
    #[must_use]
    pub fn names(self) -> String {
        NetworkFault::ALL
            .into_iter()
            .filter(|f| self.contains(*f))
            .map(NetworkFault::name)
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Split the mask into the families that can strike any run, and those
    /// that need a datagram.
    pub(crate) const fn split_datagrams(self) -> (Self, Self) {
        (
            Self(self.0 & !Self::DATAGRAMS),
            Self(self.0 & Self::DATAGRAMS),
        )
    }

    pub(crate) fn apply_to(self, chaos: &mut ChaosConfiguration) {
        if !self.contains(NetworkFault::Clog) {
            chaos.clog_rate = 0.0;
        }
        if !self.contains(NetworkFault::Partition) {
            chaos.partition_rate = 0.0;
        }
        if !self.contains(NetworkFault::BitFlip) {
            chaos.bit_flip_probability = 0.0;
        }
        if !self.contains(NetworkFault::RandomClose) {
            chaos.random_close_probability = 0.0;
        }
        if !self.contains(NetworkFault::ConnectFailure) {
            chaos.connect_failure_mode = ConnectFailureMode::Disabled;
            chaos.connect_failure_probability = 0.0;
        }
        if !self.contains(NetworkFault::ClockDrift) {
            chaos.clock_drift_enabled = false;
        }
        if !self.contains(NetworkFault::BuggifiedDelay) {
            chaos.buggified_delay_enabled = false;
        }
        if !self.contains(NetworkFault::PairLatency) {
            chaos.max_pair_latency = Duration::ZERO..Duration::ZERO;
        }
        if !self.contains(NetworkFault::BlackHole) {
            chaos.black_hole_probability = 0.0;
        }
        if !self.contains(NetworkFault::DatagramLoss) {
            chaos.datagrams.loss_probability = 0.0;
        }
        if !self.contains(NetworkFault::DatagramDuplication) {
            chaos.datagrams.duplication_probability = 0.0;
        }
        if !self.contains(NetworkFault::DatagramReordering) {
            chaos.datagrams.reordering_probability = 0.0;
        }
    }
}

impl ConnectFailureMode {
    /// Create a random failure mode for chaos testing
    #[must_use]
    pub fn random_for_seed() -> Self {
        match sim_random_range(0..3) {
            0 => Self::Disabled,
            1 => Self::AlwaysFail,
            _ => Self::Probabilistic,
        }
    }
}

/// Configuration for chaos injection in simulations.
///
/// This struct contains all settings related to fault injection and chaos testing,
/// following `FoundationDB`'s BUGGIFY patterns for deterministic testing.
#[derive(Debug, Clone, PartialEq)]
pub struct ChaosConfiguration {
    /// Interface clogs started per simulated second, for the whole network.
    ///
    /// A rate, not a per-write coin: arrivals are a Poisson process in
    /// simulated time (FDB's `RandomClogging` workload), so traffic volume
    /// does not raise it. Each arrival picks one IP that has an open
    /// connection or a UDP socket, and clogs the sends, the receives, or both
    /// of all of them for one [`clog_duration`](Self::clog_duration) draw.
    /// A clog only delays; an overlapping clog keeps the later deadline.
    /// `f64::INFINITY` starts a clog before every simulation event.
    pub clog_rate: f64,
    /// Duration range for clog delays
    pub clog_duration: Range<Duration>,

    /// Random partitions started per simulated second.
    ///
    /// A rate, not a per-event coin: arrivals are a Poisson process in
    /// simulated time, so the number of partitions does not grow with the
    /// number of simulator events. At most one random partition is in force at
    /// a time: the next arrival is drawn from the moment the current one heals
    /// (`TigerBeetle`'s partition and unpartition stability), so every partition
    /// is followed by a healed gap. `f64::INFINITY` starts the next partition
    /// as soon as the previous one heals.
    pub partition_rate: f64,
    /// Duration range for network partitions
    pub partition_duration: Range<Duration>,

    /// Bit flip probability for in-flight data corruption (0.0 - 1.0).
    ///
    /// Zero by default: TCP delivers what was written, and only a protocol
    /// that checksums its own frames can tell a flipped bit from data. Enable
    /// it (or a Random / Swarm network chaos profile) to test such a
    /// checksum; mask it with [`NetworkFaultMask`] for protocols without one.
    pub bit_flip_probability: f64,
    /// Minimum number of bits to flip (power-law distribution lower bound).
    /// Must not exceed [`bit_flip_max_bits`](Self::bit_flip_max_bits).
    pub bit_flip_min_bits: u32,
    /// Maximum number of bits to flip (power-law distribution upper bound)
    pub bit_flip_max_bits: u32,
    /// Cooldown duration after bit flip to prevent excessive corruption
    pub bit_flip_cooldown: Duration,

    /// Maximum bytes for partial write simulation: BUGGIFY sends a queued
    /// chunk in two parts, the first of 1 to `max_bytes` bytes. Follows FDB's
    /// approach of truncating writes to test TCP backpressure handling.
    /// Must be greater than zero.
    pub partial_write_max_bytes: usize,

    /// Maximum bytes for partial read simulation (BUGGIFY truncates reads to 1-max_bytes)
    /// Mirrors FDB's `Sim2Conn` partial delivery on the receiver to test short reads
    /// and message reassembly. Always delivers at least one byte so a partial read is
    /// never mistaken for EOF.
    pub partial_read_max_bytes: usize,

    /// Random connection close probability per I/O operation (0.0 - 1.0)
    /// FDB default: 0.00001 (0.001%) - see sim2.actor.cpp:584
    pub random_close_probability: f64,

    /// Cooldown duration after a random close event (prevents cascading failures)
    /// FDB uses connectionFailuresDisableDuration - see sim2.actor.cpp:583
    pub random_close_cooldown: Duration,

    /// Ratio of explicit exceptions vs silent failures (0.0 - 1.0)
    /// FDB default: 0.3 (30% explicit) - see sim2.actor.cpp:602
    pub random_close_explicit_ratio: f64,

    /// Per-I/O probability that a connection is *black-holed* (0.0 - 1.0).
    ///
    /// A black-holed direction accepts every write and delivers nothing: the
    /// bytes are acknowledged locally and vanish, the peer's reads stay
    /// `Pending` with no data and no EOF, and a graceful close on the holed
    /// side never reaches the peer either. The connection looks alive to both
    /// ends. That is what a peer whose kernel keeps acknowledging into a frozen
    /// application, or a middlebox that dropped its state, looks like — and
    /// it is the fault that finds a request without a timeout: nothing errors,
    /// nothing closes, and only the caller's own deadline (an application
    /// timeout, an HTTP/2 keep-alive ping) can notice.
    ///
    /// Rolled on the same I/O operations as
    /// [`random_close_probability`](Self::random_close_probability), with its
    /// own cooldown, and it picks a direction the way random close does: this
    /// side's sends, the peer's sends, or both. A black-holed connection never recovers; only a new
    /// connection is clean. An abort (`RST`) still reaches the peer, as a
    /// kernel reset would once the host is back; the RST that a closed socket
    /// answers late data with does not. Recovery mode stops new
    /// black holes but keeps the ones in force. Off by default.
    pub black_hole_probability: f64,

    /// Cooldown after a black hole before another connection may be holed.
    pub black_hole_cooldown: Duration,

    /// Idle drops per simulated second for the whole network: a Poisson
    /// process in sim time that black-holes both directions of one idle
    /// connection (nothing queued, nothing in flight, nothing unread), as a
    /// NAT or a load balancer forgets a pooled connection. It belongs to
    /// the black-hole family: it runs only while
    /// [`black_hole_probability`](Self::black_hole_probability) is above
    /// zero, and draws nothing otherwise.
    pub idle_drop_rate: f64,

    /// Enable clock drift simulation
    /// When enabled, `timer()` can return a time up to `clock_drift_max` ahead of `now()`
    /// FDB ref: sim2.actor.cpp:1058-1064
    pub clock_drift_enabled: bool,

    /// Maximum clock drift (default 100ms per FDB)
    /// `timer()` can be up to this much ahead of `now()`
    pub clock_drift_max: Duration,

    /// Enable buggified delays on sleep/timer operations
    /// When enabled, 25% of sleep operations get extra delay
    /// FDB ref: sim2.actor.cpp:1100-1105
    pub buggified_delay_enabled: bool,

    /// Maximum additional delay for buggified sleep (default 100ms)
    /// Uses power-law distribution: `max_delay` * `pow(random01()`, 1000.0)
    /// FDB ref: sim2.actor.cpp:1104
    pub buggified_delay_max: Duration,

    /// Probability of adding buggified delay (default 25% per FDB)
    pub buggified_delay_probability: f64,

    /// Connection establishment failure mode (per FDB)
    /// FDB ref: sim2.actor.cpp:1243-1250 (`SIM_CONNECT_ERROR_MODE`)
    pub connect_failure_mode: ConnectFailureMode,

    /// Probability that a buggified connect is refused when Probabilistic
    /// mode is enabled (default 50%). Of the remainder, a small share hangs
    /// and fails with `TimedOut` after 127 simulated seconds, and the rest
    /// connect normally. `1.0` always refuses; `0.0` never refuses.
    pub connect_failure_probability: f64,

    /// Permanent per-IP-pair latency range (FDB `SimClogging::MAX_CLOGGING_LATENCY`).
    /// Each ordered IP pair samples a fixed latency from this range at first contact
    /// (via [`sample_duration`]), then adds it to every delivery on that pair for the
    /// whole run — modelling a stably-slow link. An all-zero range (`end` is zero)
    /// disables it, leaving behavior unchanged. FDB's `MAX * random01()` is the
    /// `ZERO..MAX` case. FDB ref: `sim2.actor.cpp` ~294-299, 352-354.
    pub max_pair_latency: Range<Duration>,

    /// The probability that a link of the `max_pair_latency` family is slow, drawn
    /// once for each ordered IP pair and kept for the whole run. A stream on a slow
    /// link carries [`SLOW_LINK_WINDOW_BYTES`] at a time, so a latency of 100 ms
    /// leaves it 640 KB each second. The other links carry 25 MB each second or
    /// more ([`NetworkConfiguration::tcp_send_window_bytes`]). Inert while
    /// `max_pair_latency` is off or the window is fixed.
    pub slow_link_probability: f64,

    /// Network partition strategy.
    /// Controls how nodes are selected for partitioning.
    /// `TigerBeetle` ref: `packet_simulator.zig` partition modes
    ///
    /// # Real-World Scenario
    /// Different strategies test different failure scenarios:
    /// - Random: unpredictable chaos
    /// - `UniformSize`: various quorum sizes
    /// - `IsolateSingle`: single node isolation (common in production)
    pub partition_strategy: PartitionStrategy,

    /// The faults that strike datagrams only.
    ///
    /// [`random_for_seed`](Self::random_for_seed) and
    /// [`swarm_for_seed`](Self::swarm_for_seed) leave them off: these families
    /// came after the others, and a draw for them there would change what
    /// every seed samples next. A builder campaign samples them last, with
    /// [`DatagramChaos::random_for_seed`] or [`DatagramChaos::swarm_for_seed`].
    pub datagrams: DatagramChaos,
}

impl Default for ChaosConfiguration {
    fn default() -> Self {
        Self {
            clog_rate: 0.0,
            clog_duration: Duration::from_millis(100)..Duration::from_millis(300),
            partition_rate: 0.0,
            partition_duration: Duration::from_millis(200)..Duration::from_secs(2),
            // Off by default: opt-in, like clogs, partitions and black holes.
            // FDB flips bits only where the protocol checksums its packets
            // (`FlowTransport` under `checksumEnabled`, while connection
            // failures are enabled), so a flip is always caught. A raw TCP
            // stream carrying a protocol with no checksum (HTTP/2, gRPC)
            // would serve the flipped bytes as data. The Random and Swarm
            // profiles still sample it; `NetworkFaultMask` removes it there.
            bit_flip_probability: 0.0,
            bit_flip_min_bits: 1,
            bit_flip_max_bits: 32,
            bit_flip_cooldown: Duration::ZERO, // No cooldown by default for maximum chaos
            partial_write_max_bytes: 1000,     // Matches FDB's randomInt(0, 1000)
            partial_read_max_bytes: 1000,      // Symmetric with partial writes
            random_close_probability: 0.00001, // 0.001% - matches FDB's sim2.actor.cpp:584
            random_close_cooldown: Duration::from_secs(5), // Reasonable default
            random_close_explicit_ratio: 0.3,  // 30% explicit - matches FDB's sim2.actor.cpp:602
            black_hole_probability: 0.0,       // Off by default: opt-in, like clogs and partitions
            black_hole_cooldown: Duration::from_secs(5),
            idle_drop_rate: 0.05,
            clock_drift_enabled: true, // Enable by default for chaos testing
            clock_drift_max: Duration::from_millis(100), // FDB default: 0.1 seconds
            buggified_delay_enabled: true, // Enable by default for chaos testing
            buggified_delay_max: Duration::from_millis(100), // FDB: MAX_BUGGIFIED_DELAY
            buggified_delay_probability: 0.25, // FDB: random01() < 0.25
            connect_failure_mode: ConnectFailureMode::Probabilistic, // FDB: SIM_CONNECT_ERROR_MODE = 2
            connect_failure_probability: 0.5,                        // FDB: random01() > 0.5 errors
            max_pair_latency: Duration::ZERO..Duration::ZERO, // FDB: MAX_CLOGGING_LATENCY default 0
            slow_link_probability: 0.01,
            partition_strategy: PartitionStrategy::default(),
            datagrams: DatagramChaos::default(),
        }
    }
}

impl ChaosConfiguration {
    /// Create a configuration with all chaos disabled (for fast local testing)
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            clog_rate: 0.0,
            clog_duration: Duration::ZERO..Duration::ZERO,
            partition_rate: 0.0,
            partition_duration: Duration::ZERO..Duration::ZERO,
            bit_flip_probability: 0.0,
            bit_flip_min_bits: 1,
            bit_flip_max_bits: 32,
            bit_flip_cooldown: Duration::ZERO,
            partial_write_max_bytes: 1000,
            partial_read_max_bytes: 1000,
            random_close_probability: 0.0,
            random_close_cooldown: Duration::ZERO,
            random_close_explicit_ratio: 0.3,
            black_hole_probability: 0.0,
            black_hole_cooldown: Duration::ZERO,
            idle_drop_rate: 0.0,
            clock_drift_enabled: false,
            clock_drift_max: Duration::from_millis(100),
            buggified_delay_enabled: false,
            buggified_delay_max: Duration::from_millis(100),
            buggified_delay_probability: 0.25,
            connect_failure_mode: ConnectFailureMode::Disabled,
            connect_failure_probability: 0.5,
            max_pair_latency: Duration::ZERO..Duration::ZERO,
            slow_link_probability: 0.0,
            partition_strategy: PartitionStrategy::Random, // Default strategy
            datagrams: DatagramChaos::disabled(),
        }
    }

    /// Create a randomized chaos configuration for seed-based testing
    #[must_use]
    pub fn random_for_seed() -> Self {
        Self {
            // 0.05-1 clogs per simulated second: low, never zero, so the swarm
            // mask alone decides whether the family is off.
            clog_rate: f64::from(sim_random_range(1..21)) / 20.0,
            clog_duration: floor_and_width_micros(50_000..300_000, 50_000..300_000),
            // 0.05-0.5 partitions per simulated second (one every 2-20 s on
            // average), one at a time. FDB has none by default; TigerBeetle
            // keeps a partition about every few seconds. Never zero, so the
            // swarm mask alone decides whether the family is off.
            partition_rate: f64::from(sim_random_range(1..11)) / 20.0,
            // One seed in four draws long partitions of 5 to 30 s, longer than
            // the call timeouts of a typical system: a stale leader keeps
            // running with its memory, and the bytes held in flight arrive
            // late at heal. The other seeds keep cuts of 0.1 to 3 s. Both
            // arms draw the floor and the width, so the draw count is fixed.
            partition_duration: if sim_random_range(0..4) == 0 {
                floor_and_width_micros(5_000_000..15_000_000, 1..15_000_000)
            } else {
                floor_and_width_micros(100_000..1_000_000, 100_000..2_000_000)
            },
            // Bit flip probability range: 0.001% to 0.02% (very low, like FDB)
            bit_flip_probability: f64::from(sim_random_range(1..20)) / 100_000.0,
            bit_flip_min_bits: 1,
            bit_flip_max_bits: 32,
            bit_flip_cooldown: Duration::from_millis(sim_random_range(0..100)),
            partial_write_max_bytes: sim_random_range(100..2000), // Vary max bytes for different scenarios
            // Random close probability: 0.0001% to 0.01% (very low, like FDB)
            random_close_probability: f64::from(sim_random_range(1..100)) / 1_000_000.0,
            random_close_cooldown: Duration::from_millis(sim_random_range(1000..10_000)),
            random_close_explicit_ratio: f64::from(sim_random_range(20..40)) / 100.0, // 20-40%
            clock_drift_enabled: true,
            clock_drift_max: Duration::from_millis(sim_random_range(50..150)), // 50-150ms
            buggified_delay_enabled: true,
            buggified_delay_max: Duration::from_millis(sim_random_range(50..150)), // 50-150ms
            buggified_delay_probability: f64::from(sim_random_range(20..30)) / 100.0, // 20-30%
            connect_failure_mode: ConnectFailureMode::random_for_seed(),
            connect_failure_probability: f64::from(sim_random_range(40..60)) / 100.0, // 40-60%
            // Randomly choose partition strategy. The locality-shaped arms
            // degrade to `Random` selection when the run has no topology, so
            // they are safe to draw for every seed.
            partition_strategy: match sim_random_range(0..9) {
                0 => PartitionStrategy::Random,
                1 => PartitionStrategy::UniformSize,
                2 => PartitionStrategy::IsolateSingle,
                3 => PartitionStrategy::IsolateZone,
                4 => PartitionStrategy::IsolateDatacenter,
                5 => PartitionStrategy::AsymmetricSend,
                6 => PartitionStrategy::AsymmetricRecv,
                7 => PartitionStrategy::Bridge,
                _ => PartitionStrategy::RandomPairs,
            },
            // Permanent per-pair latency, randomized upper bound up to 100ms (FDB
            // buggifies MAX_CLOGGING_LATENCY to 0.1s). Kept last so existing RNG
            // draws above are unaffected.
            max_pair_latency: Duration::ZERO..Duration::from_millis(sim_random_range(0..100)),
            // One link in a hundred. A constant, so the draws keep their values.
            slow_link_probability: 0.01,
            // Vary max bytes for different scenarios. Appended last (after
            // max_pair_latency) so the RNG draws above keep their per-seed values.
            partial_read_max_bytes: sim_random_range(100..2000),
            // Black holes: as rare as random closes, with the same cooldown
            // range. Drawn after partial_read_max_bytes for the same reason.
            black_hole_probability: f64::from(sim_random_range(1..100)) / 1_000_000.0,
            black_hole_cooldown: Duration::from_millis(sim_random_range(1000..10_000)),
            // One idle drop every 20 s on average while the family is on; a
            // constant, so the seeded draws above keep their values.
            idle_drop_rate: 0.05,
            datagrams: DatagramChaos::disabled(),
        }
    }

    /// Create a swarm-testing chaos configuration for seed-based testing.
    ///
    /// Starts from [`random_for_seed`](Self::random_for_seed), then disables each
    /// fault family with ~50% probability (drawn from the simulation stream).
    /// This implements *swarm testing* (Groce et al., ISSTA 2012): each
    /// seed exercises a random *subset* of fault families — including the all-off
    /// subset — instead of every family being slightly on at once (which lets
    /// families crowd each other out, the passive-suppression anti-pattern).
    #[must_use]
    pub fn swarm_for_seed() -> Self {
        let mut chaos = Self::random_for_seed();
        chaos.apply_swarm_mask();
        chaos
    }

    /// Disable each fault family with ~50% probability using the simulation
    /// stream (see [`swarm_for_seed`](Self::swarm_for_seed)).
    ///
    /// Draws exactly nine `sim_random_bool` values (one per family) so the
    /// call sequence is fixed and reproducible per seed. Durations,
    /// cooldowns, and strategy stay as sampled — they are inert once their family
    /// is off.
    fn apply_swarm_mask(&mut self) {
        if !sim_random_bool(0.5) {
            self.clog_rate = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.partition_rate = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.bit_flip_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.random_close_probability = 0.0;
        }
        if !sim_random_bool(0.5) {
            self.connect_failure_mode = ConnectFailureMode::Disabled;
            self.connect_failure_probability = 0.0;
        }
        self.clock_drift_enabled = sim_random_bool(0.5);
        self.buggified_delay_enabled = sim_random_bool(0.5);
        // Appended after the seven draws above so they stay stable across seeds.
        if !sim_random_bool(0.5) {
            self.max_pair_latency = Duration::ZERO..Duration::ZERO;
        }
        // Appended last, for the same reason.
        if !sim_random_bool(0.5) {
            self.black_hole_probability = 0.0;
        }
    }

    /// Spike selected fault *magnitudes* under buggify (FDB's
    /// `if (randomize && BUGGIFY) KNOB = random(lo, hi)`).
    ///
    /// Composes on top of [`random_for_seed`](Self::random_for_seed) /
    /// [`swarm_for_seed`](Self::swarm_for_seed): each knob keeps its sampled value
    /// unless its own [`buggify_knob!`](crate::buggify_knob) call site fires for the
    /// seed, in which case it jumps to an aggressive value within bounds. A
    /// representative subset — extend by adding more `buggify_knob!` lines.
    ///
    /// A knob only raises a family the seed already has: a family the swarm
    /// (or the configuration) left at zero stays off, and its `buggify_knob!`
    /// site is not drawn. The spikes stay winnable: partitions remain one at a
    /// time with a healed gap after each, and clogs stay bounded by
    /// `clog_duration`.
    pub fn apply_buggify_knobs(&mut self) {
        if self.clog_rate > 0.0 {
            self.clog_rate = crate::buggify_knob!(self.clog_rate, 2.0..5.0);
        }
        if self.partition_rate > 0.0 {
            self.partition_rate = crate::buggify_knob!(self.partition_rate, 0.5..2.0);
        }
        if self.random_close_probability > 0.0 {
            self.random_close_probability =
                crate::buggify_knob!(self.random_close_probability, 0.01..0.1);
        }
        if self.black_hole_probability > 0.0 {
            self.black_hole_probability =
                crate::buggify_knob!(self.black_hole_probability, 0.01..0.1);
        }
        // Bit flips are spiked only where the seed enabled them, so a swarm
        // seed without the family never gains it. The sampled rate
        // (0.001%–0.02% per send) is too rare for integrity checks above the
        // transport (checksummed framing) to see corruption in a bounded run;
        // the spike makes it a per-seed extreme instead. This call site is one
        // more buggify draw on seeds with bit flips enabled, so it shifts the
        // draw schedule (and so which seeds hit what) for every downstream
        // user of `Chaos::BuggifyKnobs`; it never changes whether a seed
        // replays identically.
        if self.bit_flip_probability > 0.0 {
            self.bit_flip_probability =
                crate::buggify_knob!(self.bit_flip_probability, 0.001..0.01);
        }
    }

    /// Turn every network fault family off, leaving performance shaping alone.
    ///
    /// This is the chaos half of the recovery-mode transition
    /// ([`SimWorld::enter_recovery_mode`](crate::SimWorld::enter_recovery_mode)):
    /// after this call the engine samples no new partitions, clogs, bit flips,
    /// spontaneous closes, black holes, connect failures, clock drift, sleep
    /// delays, per-pair latency degradations, or datagram faults. It is exactly
    /// [`NetworkFaultMask::none()`](crate::NetworkFaultMask::none) applied to
    /// this configuration and consumes no randomness.
    ///
    /// It only stops *new* faults. Everything already produced stays: a
    /// partition still in force, a clog still ticking down, corrupted bytes
    /// already delivered, a connection the application already saw close, a
    /// black-holed connection (it never recovers), and the fixed extra latency
    /// a slow pair already sampled.
    ///
    /// Latencies (`bind`/`accept`/`connect`/`write`, `link_latency`) and the
    /// TCP-realistic partial read/write sizes are untouched: they are the
    /// deployment's normal characteristics, not injected damage.
    pub fn disable_fault_injection(&mut self) {
        NetworkFaultMask::none().apply_to(self);
    }
}

/// What the network does to a datagram and never to a stream, whose transport
/// repairs it.
///
/// A program without UDP sockets meets none of it and draws nothing for it,
/// whatever the values are.
#[derive(Debug, Clone, PartialEq)]
pub struct DatagramChaos {
    /// Probability that a datagram for another host is lost (0.0 - 1.0). One
    /// draw per datagram while it is above zero.
    /// FDB default: 0.000005 (0.0005%) - see sim2.actor.cpp:2714
    ///
    /// Datagrams also go missing without this family: when a partition cuts
    /// their link, and when they find the receive queue full
    /// ([`NetworkConfiguration::udp_receive_buffer_bytes`]).
    pub loss_probability: f64,

    /// Probability that a datagram for another host arrives twice (0.0 - 1.0).
    /// One draw per datagram that is not lost, while it is above zero. The
    /// second copy travels on its own and is late by a draw of
    /// [`lateness`](Self::lateness): it can come after the answer to the first.
    /// `TigerBeetle` ref: `packet_simulator.zig` `packet_replay_probability`.
    /// FDB has no duplicates.
    pub duplication_probability: f64,

    /// Probability that a datagram for another host leaves the order of its
    /// flow (0.0 - 1.0). One draw per datagram that is not lost, while it is
    /// above zero. It is late by a draw of [`lateness`](Self::lateness), and
    /// those sent after it do not wait for it. All the others arrive in the
    /// order they were sent.
    /// FDB orders no datagram: each takes a random delay of its own, 2 ms at
    /// most - see sim2.actor.cpp:2748
    pub reordering_probability: f64,

    /// How much later than usual the second copy of a datagram arrives, and
    /// the datagram that left the order of its flow.
    pub lateness: Range<Duration>,
}

impl Default for DatagramChaos {
    fn default() -> Self {
        Self {
            loss_probability: 0.000_005,
            duplication_probability: 0.0, // Off by default: opt-in, like clogs and partitions
            reordering_probability: 0.0,  // Off by default, for the same reason
            lateness: Duration::from_millis(1)..Duration::from_millis(10),
        }
    }
}

impl DatagramChaos {
    /// Create a configuration with every datagram fault off.
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            loss_probability: 0.0,
            ..Self::default()
        }
    }

    /// Create a randomized configuration for seed-based testing.
    #[must_use]
    pub fn random_for_seed() -> Self {
        // On one seed in four a family strikes 5 to 30% of the datagrams, on
        // the others 0.1 to 2%. Never zero, so the swarm mask alone decides
        // whether the family is off, and both arms draw once, so the draw
        // count is fixed.
        let probability = || {
            if sim_random_range(0..4) == 0 {
                f64::from(sim_random_range(5..31)) / 100.0
            } else {
                f64::from(sim_random_range(1..21)) / 1000.0
            }
        };
        Self {
            loss_probability: probability(),
            duplication_probability: probability(),
            reordering_probability: probability(),
            // Up to half a second: past the timer after which a program
            // repeats its request.
            lateness: floor_and_width_micros(100..5_000, 1_000..500_000),
        }
    }

    /// Create a swarm-testing configuration: start from
    /// [`random_for_seed`](Self::random_for_seed), then turn each family off
    /// with ~50% probability (one draw per family).
    #[must_use]
    pub fn swarm_for_seed() -> Self {
        let mut chaos = Self::random_for_seed();
        for probability in [
            &mut chaos.loss_probability,
            &mut chaos.duplication_probability,
            &mut chaos.reordering_probability,
        ] {
            if !sim_random_bool(0.5) {
                *probability = 0.0;
            }
        }
        chaos
    }
}

/// Distance-based latency, one [`LatencyDistribution`] per locality class.
///
/// This is *realism*, not chaos: a cross-datacenter hop is slow on a healthy
/// day. Attach it to [`NetworkConfiguration::link_latency`] and the engine
/// classifies every IP pair through the installed locality topology
/// ([`SimWorld::set_localities`](crate::SimWorld::set_localities)), samples the
/// matching distribution once at first contact, and applies that fixed extra to
/// every delivery on the pair (it lands in the same per-pair budget as
/// [`ChaosConfiguration::max_pair_latency`], summed with it).
///
/// A pair where either endpoint has no locality gets no distance latency, so
/// plain `.processes()` runs are unaffected.
///
/// `FoundationDB` does not model this (a single global latency distribution),
/// but it is what makes cross-datacenter replication testing meaningful.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkLatencyConfig {
    /// Processes collocated on one machine (loopback).
    pub same_machine: LatencyDistribution,
    /// Different machines in the same zone (rack-local).
    pub same_zone: LatencyDistribution,
    /// Different zones in the same datacenter.
    pub same_datacenter: LatencyDistribution,
    /// Different datacenters (wide area).
    pub cross_datacenter: LatencyDistribution,
}

impl Default for LinkLatencyConfig {
    /// Rough real-world one-way link delays: microseconds on loopback, tens of
    /// milliseconds between regions.
    fn default() -> Self {
        let uniform = |start, end| LatencyDistribution::Uniform { start, end };
        Self {
            same_machine: uniform(Duration::from_micros(10), Duration::from_micros(50)),
            same_zone: uniform(Duration::from_micros(100), Duration::from_micros(500)),
            same_datacenter: uniform(Duration::from_micros(500), Duration::from_millis(2)),
            cross_datacenter: uniform(Duration::from_millis(20), Duration::from_millis(80)),
        }
    }
}

impl LinkLatencyConfig {
    /// The distribution to sample for a given locality distance.
    #[must_use]
    pub fn distribution_for(&self, class: LinkClass) -> &LatencyDistribution {
        match class {
            LinkClass::SameMachine => &self.same_machine,
            LinkClass::SameZone => &self.same_zone,
            LinkClass::SameDatacenter => &self.same_datacenter,
            LinkClass::CrossDatacenter => &self.cross_datacenter,
        }
    }
}

/// Configuration for network simulation parameters
#[derive(Debug, Clone, PartialEq)]
pub struct NetworkConfiguration {
    /// Latency distribution for bind operations
    pub bind_latency: LatencyDistribution,
    /// Latency distribution for accept operations.
    ///
    /// Drawn once per connection when it enters the listener's backlog, not
    /// per `accept()` call: a dropped accept future never restarts it.
    pub accept_latency: LatencyDistribution,
    /// Latency distribution for connect operations. The fixed latency of the
    /// link, there and back, comes on top.
    pub connect_latency: LatencyDistribution,
    /// One-way latency of each segment a stream puts on the wire, a FIN and
    /// an RST included. Every chunk samples its own: each write, each part of a partial write and each
    /// slice of a vectored write, so a burst of writes does not cross the
    /// link faster than one write does.
    pub write_latency: LatencyDistribution,

    /// Distance-based per-pair latency, resolved through the locality topology.
    ///
    /// `None` (the default) keeps every link equally fast, whatever the
    /// topology. See [`LinkLatencyConfig`].
    pub link_latency: Option<LinkLatencyConfig>,

    /// End-to-end byte window of each stream direction, in bytes.
    ///
    /// This many bytes may be written ahead of what the peer's application
    /// has read, counting the local send queue, everything in flight and the
    /// peer's unread receive buffer together. Once the window is full,
    /// `poll_write` returns `Poll::Pending` until the peer reads, so a slow
    /// reader backs a fast writer up end to end, as TCP flow control does.
    /// A direction that stops making progress (a partition, a black hole)
    /// fills its window and blocks instead of accepting data forever.
    ///
    /// The value is read when a connection is created; changing it later
    /// applies to new connections only.
    ///
    /// `None`, the default, sizes each direction for its link, as `FoundationDB`
    /// does (`sim2.actor.cpp:355`): a draw from 0 to 5 MB, and at least what
    /// 25 MB each second need over the latency of the link. A small share of the
    /// links is slow instead and keeps [`SLOW_LINK_WINDOW_BYTES`]
    /// ([`ChaosConfiguration::slow_link_probability`]). `Some` is the window of every
    /// link: a small one is a deliberate choice for a test that wants
    /// backpressure to bite early. Must be greater than zero.
    pub tcp_send_window_bytes: Option<usize>,

    /// Maximum handshaked but unaccepted connections per listener.
    ///
    /// Pending connections and connections reserved by an `accept()` still
    /// waiting on its latency both occupy a slot. When all slots are occupied,
    /// new `connect()` calls wait until an accept completes or the listener
    /// disappears. It bounds the queue of a Unix listener too, where the next
    /// `connect_unix()` fails with `WouldBlock`, as on Linux. Must be greater
    /// than zero. Default 128.
    pub accept_backlog_capacity: usize,

    /// Receive buffer of each UDP socket, in bytes.
    ///
    /// A datagram takes its length plus 832 bytes of it until it is read, so
    /// many small datagrams fill it as few large ones do. One that finds no
    /// room is lost, and nobody is told. An empty buffer takes a datagram of
    /// any length.
    ///
    /// The value is read when a socket is bound. Default 212,992 bytes, as on
    /// Linux ([`DEFAULT_UDP_RECEIVE_BUFFER_BYTES`]): 256 empty datagrams, or
    /// 104 of 1,200 bytes. Must be greater than zero.
    pub udp_receive_buffer_bytes: usize,

    /// Chaos injection configuration
    pub chaos: ChaosConfiguration,
}

/// The window of each stream on a slow link
/// ([`ChaosConfiguration::slow_link_probability`]), and of every stream of
/// [`NetworkConfiguration::fast_local`]: 64 KiB, a TCP window with no scaling.
pub const SLOW_LINK_WINDOW_BYTES: usize = 64 * 1024;

/// Default number of unaccepted TCP connections held by one listener.
pub const DEFAULT_ACCEPT_BACKLOG_CAPACITY: usize = 128;

/// Default [`NetworkConfiguration::udp_receive_buffer_bytes`]: the
/// `net.core.rmem_default` of Linux.
pub const DEFAULT_UDP_RECEIVE_BUFFER_BYTES: usize = 212_992;

impl NetworkConfiguration {
    /// The default latencies with every fault family off
    /// ([`ChaosConfiguration::disabled`]): no random close, no connect
    /// failure or hang, no clock drift and no buggified delay. The runner
    /// uses it when the simulation has no `Chaos::Network`.
    #[must_use]
    pub fn without_chaos() -> Self {
        Self {
            chaos: ChaosConfiguration::disabled(),
            ..Self::default()
        }
    }
}

impl Default for NetworkConfiguration {
    fn default() -> Self {
        Self {
            bind_latency: LatencyDistribution::Uniform {
                start: Duration::from_micros(50),
                end: Duration::from_micros(150),
            },
            accept_latency: LatencyDistribution::Uniform {
                start: Duration::from_millis(1),
                end: Duration::from_millis(6),
            },
            connect_latency: LatencyDistribution::Uniform {
                start: Duration::from_millis(1),
                end: Duration::from_millis(11),
            },
            write_latency: LatencyDistribution::Uniform {
                start: Duration::from_micros(100),
                end: Duration::from_micros(600),
            },
            // Realism knob, opt-in: distance-blind by default.
            link_latency: None,
            tcp_send_window_bytes: None,
            accept_backlog_capacity: DEFAULT_ACCEPT_BACKLOG_CAPACITY,
            udp_receive_buffer_bytes: DEFAULT_UDP_RECEIVE_BUFFER_BYTES,
            chaos: ChaosConfiguration::default(),
        }
    }
}

impl NetworkConfiguration {
    /// Turn every network fault family off while keeping latency, link, and
    /// other performance characteristics intact.
    ///
    /// See [`ChaosConfiguration::disable_fault_injection`] for the precise
    /// contract.
    pub fn disable_fault_injection(&mut self) {
        self.chaos.disable_fault_injection();
    }
}

/// Sample a random duration from a range
#[must_use]
pub fn sample_duration(range: &Range<Duration>) -> Duration {
    uniform_nanos(range.start, range.end)
}

/// Sample a uniform duration in `[start, end)` using the simulation RNG.
///
/// Shared by [`sample_duration`] and [`LatencyDistribution::Uniform`] so both
/// consume exactly one RNG draw with identical semantics. A degenerate range
/// (`start >= end`) returns `start` and consumes no draw (see
/// [`sim_random_range_or_default`]).
fn uniform_nanos(start: Duration, end: Duration) -> Duration {
    let start_nanos = u64::try_from(start.as_nanos()).unwrap_or(u64::MAX);
    let end_nanos = u64::try_from(end.as_nanos()).unwrap_or(u64::MAX);
    Duration::from_nanos(sim_random_range_or_default(start_nanos..end_nanos))
}

/// A pluggable latency distribution for per-operation latency sampling.
///
/// Replaces plain uniform `Range<Duration>` sampling so simulations can exercise
/// the heavy P99 tail where timeout cascades, retry storms, and backpressure
/// collapse live. All variants sample deterministically through the simulation
/// RNG, so the same seed always yields the same sequence.
///
/// The default is [`Uniform`](Self::Uniform), which samples identically to the
/// historical [`sample_duration`] (one RNG draw, no extra draws), keeping default
/// behavior unchanged.
///
/// # References
///
/// - `Exponential` mirrors `TigerBeetle`'s `random_int_exponential` storage/network
///   delay (`packet_simulator.zig`).
/// - `Bimodal` mirrors `FoundationDB`'s `halfLatency` fast/slow split (`sim2.actor.cpp`).
#[derive(Debug, Clone, PartialEq)]
pub enum LatencyDistribution {
    /// Uniform latency in `[start, end)`. Equivalent to the historical
    /// `Range<Duration>` sampling.
    Uniform {
        /// Inclusive lower bound.
        start: Duration,
        /// Exclusive upper bound.
        end: Duration,
    },
    /// Exponential latency with a minimum floor, modelling a long tail.
    ///
    /// Samples `min + mean * (-ln(u))` with `u` drawn uniformly from `(0, 1]`,
    /// giving a mean delay of roughly `min + mean`. Note this is the additive
    /// form from the issue; `TigerBeetle` instead clamps with `max(min, exp(mean))`.
    Exponential {
        /// Minimum latency added to every sample.
        min: Duration,
        /// Mean of the exponential component (the tail scale).
        mean: Duration,
    },
    /// Bimodal latency: a fast cluster most of the time, a slow tail rarely.
    ///
    /// With probability `slow_probability` the sample is drawn uniformly from
    /// `slow_range`; otherwise from `fast_range`.
    Bimodal {
        /// Range sampled on the common, fast path.
        fast_range: Range<Duration>,
        /// Range sampled on the rare, slow path.
        slow_range: Range<Duration>,
        /// Probability in `[0, 1]` of taking the slow path.
        slow_probability: f64,
    },
}

impl Default for LatencyDistribution {
    fn default() -> Self {
        // Callers (config constructors) set real bounds per field; this
        // type-level default is only a neutral fallback.
        Self::Uniform {
            start: Duration::ZERO,
            end: Duration::ZERO,
        }
    }
}

impl LatencyDistribution {
    /// Return the `(start, end)` bounds when this is a [`Uniform`](Self::Uniform)
    /// distribution, otherwise `None`. Convenience for tests and reporting.
    #[must_use]
    pub fn uniform_bounds(&self) -> Option<(Duration, Duration)> {
        match self {
            Self::Uniform { start, end } => Some((*start, *end)),
            _ => None,
        }
    }
}

/// Sample a latency from a [`LatencyDistribution`] using the simulation RNG.
///
/// Deterministic for a given seed. The [`Uniform`](LatencyDistribution::Uniform)
/// variant consumes exactly one RNG draw (identical to [`sample_duration`]);
/// `Exponential` consumes one `f64` draw; `Bimodal` consumes one `f64` draw to
/// pick the branch plus one uniform draw.
#[must_use]
pub fn sample_latency(distribution: &LatencyDistribution) -> Duration {
    match distribution {
        LatencyDistribution::Uniform { start, end } => uniform_nanos(*start, *end),
        LatencyDistribution::Exponential { min, mean } => {
            // u in [0.0, 1.0); 1.0 - u in (0.0, 1.0] so -ln(.) in [0.0, +inf),
            // never inf or NaN. Compute in f64 seconds via `Duration`'s own API
            // to avoid lossy manual casts. A product that overflows `Duration`
            // saturates to `Duration::MAX` instead of panicking.
            let u = sim_random_f64();
            let factor = -libm::log(1.0 - u);
            let extra_secs = mean.as_secs_f64() * factor;
            let extra = Duration::try_from_secs_f64(extra_secs).unwrap_or(Duration::MAX);
            min.saturating_add(extra)
        }
        LatencyDistribution::Bimodal {
            fast_range,
            slow_range,
            slow_probability,
        } => {
            // Draw the branch selector unconditionally so the RNG call-count is
            // stable regardless of which path is taken.
            if sim_random_f64() < *slow_probability {
                uniform_nanos(slow_range.start, slow_range.end)
            } else {
                uniform_nanos(fast_range.start, fast_range.end)
            }
        }
    }
}

/// A latency range drawn as a floor and a width, in microseconds: the end is
/// always after the start. Two independent draws for the start and the end
/// invert on some seeds, and an inverted range samples its start only, so a
/// seed got one constant latency. Two draws, as before.
fn floor_and_width_micros(
    floor: std::ops::Range<u64>,
    width: std::ops::Range<u64>,
) -> std::ops::Range<Duration> {
    let start = sim_random_range(floor);
    let width = sim_random_range(width).max(1);
    Duration::from_micros(start)..Duration::from_micros(start.saturating_add(width))
}

/// Pick a per-field [`LatencyDistribution`] for chaos seeds, mixing all three
/// variants around a baseline uniform range.
///
/// One in three seeds keeps the field uniform; the others derive an exponential
/// or bimodal shape from the same baseline so the mean stays comparable. Draws
/// from the simulation RNG, so it is deterministic per seed.
pub(crate) fn random_latency_for_seed(uniform: Range<Duration>) -> LatencyDistribution {
    match sim_random_range(0..3) {
        0 => LatencyDistribution::Uniform {
            start: uniform.start,
            end: uniform.end,
        },
        1 => LatencyDistribution::Exponential {
            min: uniform.start,
            // Mean tail scale of one baseline width above the floor.
            mean: uniform.end.saturating_sub(uniform.start),
        },
        _ => {
            // Slow path is one decade beyond the baseline upper bound.
            let slow_start = uniform.end;
            let slow_end = uniform.end.saturating_mul(10);
            LatencyDistribution::Bimodal {
                fast_range: uniform,
                slow_range: slow_start..slow_end,
                // 0.1% .. 1% slow tail.
                slow_probability: f64::from(sim_random_range(1..10)) / 1000.0,
            }
        }
    }
}

impl NetworkConfiguration {
    /// Create a new network configuration with default settings
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a randomized network configuration for chaos testing
    #[must_use]
    pub fn random_for_seed() -> Self {
        Self {
            bind_latency: random_latency_for_seed(floor_and_width_micros(10..200, 10..200)),
            accept_latency: random_latency_for_seed(floor_and_width_micros(
                1000..10_000,
                1000..10_000,
            )),
            connect_latency: random_latency_for_seed(floor_and_width_micros(
                1000..50_000,
                5000..50_000,
            )),
            write_latency: random_latency_for_seed(floor_and_width_micros(50..1000, 100..1500)),
            // Distance latency models the deployment, not the seed, so chaos
            // runs leave it to the caller (and draw no RNG for it).
            link_latency: None,
            tcp_send_window_bytes: None,
            accept_backlog_capacity: DEFAULT_ACCEPT_BACKLOG_CAPACITY,
            udp_receive_buffer_bytes: DEFAULT_UDP_RECEIVE_BUFFER_BYTES,
            chaos: ChaosConfiguration::random_for_seed(),
        }
    }

    /// Create a swarm-testing network configuration for seed-based testing.
    ///
    /// Identical to [`random_for_seed`](Self::random_for_seed) for the baseline
    /// latencies, but the embedded [`ChaosConfiguration`] enables only a random
    /// *subset* of fault families per seed. See
    /// [`ChaosConfiguration::swarm_for_seed`].
    #[must_use]
    pub fn swarm_for_seed() -> Self {
        let mut config = Self::random_for_seed();
        config.chaos.apply_swarm_mask();
        config
    }

    /// Create a configuration optimized for fast local testing
    #[must_use]
    pub fn fast_local() -> Self {
        let one_us = Duration::from_micros(1);
        let ten_us = Duration::from_micros(10);
        let uniform = |start, end| LatencyDistribution::Uniform { start, end };
        Self {
            bind_latency: uniform(one_us, one_us),
            accept_latency: uniform(ten_us, ten_us),
            connect_latency: uniform(ten_us, ten_us),
            write_latency: uniform(one_us, one_us),
            link_latency: None,
            tcp_send_window_bytes: Some(SLOW_LINK_WINDOW_BYTES),
            accept_backlog_capacity: DEFAULT_ACCEPT_BACKLOG_CAPACITY,
            udp_receive_buffer_bytes: DEFAULT_UDP_RECEIVE_BUFFER_BYTES,
            chaos: ChaosConfiguration::disabled(),
        }
    }
}

#[cfg(test)]
mod swarm_tests {
    use super::{
        ChaosConfiguration, ConnectFailureMode, DatagramChaos, NetworkConfiguration, NetworkFault,
        NetworkFaultMask,
    };
    use crate::sim::rng::{reset_sim_rng, set_sim_seed};
    use std::time::Duration;

    /// The on/off state of each swarmed fault family, in mask order.
    fn enabled_families(chaos: &ChaosConfiguration) -> [bool; 8] {
        [
            chaos.clog_rate > 0.0,
            chaos.partition_rate > 0.0,
            chaos.bit_flip_probability > 0.0,
            chaos.random_close_probability > 0.0,
            chaos.connect_failure_mode != ConnectFailureMode::Disabled,
            chaos.clock_drift_enabled,
            chaos.buggified_delay_enabled,
            chaos.black_hole_probability > 0.0,
        ]
    }

    /// Build a swarm config the way the runner does: the stream seeded per iteration.
    fn swarm_for(seed: u64) -> NetworkConfiguration {
        reset_sim_rng();
        set_sim_seed(seed);
        NetworkConfiguration::swarm_for_seed()
    }

    /// A share of seeds draws partitions longer than a call timeout (5 to
    /// 30 s), the others short cuts of at most 3 s.
    #[test]
    fn some_seeds_draw_long_partitions() {
        let (mut long, mut short) = (0, 0);
        for seed in 0..400_u64 {
            reset_sim_rng();
            set_sim_seed(seed);
            let range = NetworkConfiguration::random_for_seed()
                .chaos
                .partition_duration;
            if range.start >= Duration::from_secs(5) {
                assert!(
                    range.end <= Duration::from_secs(30),
                    "seed {seed}: {range:?}"
                );
                long += 1;
            } else {
                assert!(
                    range.end <= Duration::from_secs(3),
                    "seed {seed}: {range:?}"
                );
                short += 1;
            }
        }
        assert!((60..140).contains(&long), "{long} long, {short} short");
    }

    /// No seed gets a latency or duration range that inverts into a
    /// constant: every range drawn per seed has its end after its start.
    #[test]
    fn seeded_ranges_never_invert() {
        use super::LatencyDistribution;
        for seed in 0..1000_u64 {
            reset_sim_rng();
            set_sim_seed(seed);
            let config = NetworkConfiguration::random_for_seed();
            for range in [
                &config.chaos.clog_duration,
                &config.chaos.partition_duration,
            ] {
                assert!(range.start < range.end, "seed {seed}: {range:?}");
            }
            for latency in [
                &config.bind_latency,
                &config.accept_latency,
                &config.connect_latency,
                &config.write_latency,
            ] {
                if let LatencyDistribution::Uniform { start, end } = latency {
                    assert!(start < end, "seed {seed}: {latency:?}");
                }
            }
        }
    }

    /// The bit-flip knob spikes the rate on some seeds and never switches
    /// the family on for a seed that left it off.
    #[test]
    fn bit_flip_knob_spikes_only_enabled_bit_flips() {
        let mut spiked = false;
        for seed in 0..400_u64 {
            reset_sim_rng();
            set_sim_seed(seed);
            crate::chaos::buggify_init(0.5);
            let mut config = NetworkConfiguration::swarm_for_seed();
            let enabled = config.chaos.bit_flip_probability > 0.0;
            config.chaos.apply_buggify_knobs();
            if enabled {
                spiked |= config.chaos.bit_flip_probability >= 0.001;
            } else {
                assert!(
                    config.chaos.bit_flip_probability.abs() < f64::EPSILON,
                    "seed {seed}: the knob enabled a disabled family"
                );
            }
        }
        crate::chaos::buggify_reset();
        assert!(spiked, "no seed spiked the bit-flip rate");
    }

    /// No buggify knob switches on a family the swarm switched off: a
    /// knob only spikes the rate of a family the seed already has.
    #[test]
    fn buggify_knobs_never_enable_a_swarmed_off_family() {
        let mut spiked_partitions = false;
        for seed in 0..400_u64 {
            reset_sim_rng();
            set_sim_seed(seed);
            crate::chaos::buggify_init(0.5);
            let mut config = NetworkConfiguration::swarm_for_seed();
            let before = enabled_families(&config.chaos);
            let partition_rate = config.chaos.partition_rate;
            config.chaos.apply_buggify_knobs();
            assert_eq!(
                before,
                enabled_families(&config.chaos),
                "seed {seed}: a knob changed which families are on"
            );
            spiked_partitions |= config.chaos.partition_rate > partition_rate;
        }
        crate::chaos::buggify_reset();
        assert!(spiked_partitions, "no seed spiked the partition rate");
    }

    #[test]
    fn swarm_subset_is_deterministic_per_seed() {
        for seed in [0_u64, 1, 42, 12_345] {
            let first = enabled_families(&swarm_for(seed).chaos);
            let second = enabled_families(&swarm_for(seed).chaos);
            assert_eq!(
                first, second,
                "swarm subset must be reproducible for seed {seed}"
            );
        }
    }

    #[test]
    fn swarm_reaches_all_off_and_mixed_subsets() {
        let mut saw_all_off = false;
        let mut saw_mixed = false;

        for seed in 0..1000_u64 {
            let families = enabled_families(&swarm_for(seed).chaos);
            let on = families.iter().filter(|&&e| e).count();
            if on == 0 {
                saw_all_off = true;
            }
            if on > 0 && on < families.len() {
                saw_mixed = true;
            }
            if saw_all_off && saw_mixed {
                break;
            }
        }

        assert!(
            saw_all_off,
            "no seed in 0..1000 produced the all-off subset"
        );
        assert!(saw_mixed, "no seed in 0..1000 produced a mixed subset");
    }

    #[test]
    fn swarm_all_off_seed_has_zero_fault_probabilities() {
        // Find a seed whose subset is entirely off, then assert every family is inert.
        let seed = (0..1000_u64)
            .find(|&s| enabled_families(&swarm_for(s).chaos).iter().all(|&e| !e))
            .expect("expected an all-off seed within 0..1000");

        let chaos = swarm_for(seed).chaos;
        assert_zero(chaos.clog_rate);
        assert_zero(chaos.partition_rate);
        assert_zero(chaos.bit_flip_probability);
        assert_zero(chaos.random_close_probability);
        assert_eq!(chaos.connect_failure_mode, ConnectFailureMode::Disabled);
        assert_zero(chaos.connect_failure_probability);
        assert!(!chaos.clock_drift_enabled);
        assert!(!chaos.buggified_delay_enabled);
        assert_zero(chaos.black_hole_probability);
    }

    /// Each bit of the mask switches one family off and leaves the others on.
    #[test]
    fn a_mask_removes_one_family_at_a_time() {
        let everything = ChaosConfiguration {
            clog_rate: 1.0,
            partition_rate: 1.0,
            bit_flip_probability: 1.0,
            random_close_probability: 1.0,
            connect_failure_mode: ConnectFailureMode::AlwaysFail,
            clock_drift_enabled: true,
            buggified_delay_enabled: true,
            max_pair_latency: Duration::ZERO..Duration::from_millis(1),
            black_hole_probability: 1.0,
            datagrams: DatagramChaos {
                loss_probability: 1.0,
                duplication_probability: 1.0,
                reordering_probability: 1.0,
                ..DatagramChaos::disabled()
            },
            ..ChaosConfiguration::disabled()
        };
        assert_eq!(NetworkFaultMask::of(&everything), NetworkFaultMask::all());
        for fault in NetworkFault::ALL {
            let others = NetworkFaultMask::all().without(fault);
            let mut chaos = everything.clone();
            others.apply_to(&mut chaos);
            assert_eq!(NetworkFaultMask::of(&chaos), others, "{}", fault.name());
        }
    }

    /// About half of the swarm seeds have each datagram family on, and a few
    /// of them strike many datagrams.
    #[test]
    fn the_swarm_samples_each_datagram_family() {
        let (mut on, mut heavy) = ([0; 3], [0; 3]);
        for seed in 0..400_u64 {
            reset_sim_rng();
            set_sim_seed(seed);
            let chaos = DatagramChaos::swarm_for_seed();
            let families = [
                chaos.loss_probability,
                chaos.duplication_probability,
                chaos.reordering_probability,
            ];
            for (family, probability) in families.into_iter().enumerate() {
                assert!((0.0..=0.3).contains(&probability), "seed {seed}");
                on[family] += u32::from(probability > 0.0);
                heavy[family] += u32::from(probability >= 0.05);
            }
            let lateness = chaos.lateness;
            assert!(Duration::ZERO < lateness.start, "seed {seed}");
            assert!(lateness.start < lateness.end, "seed {seed}");
        }
        assert!(on.iter().all(|on| (150..250).contains(on)), "{on:?}");
        let few = |heavy| (25..75).contains(heavy);
        assert!(heavy.iter().all(few), "{heavy:?}");
    }

    #[test]
    fn the_mask_can_suppress_black_holes_alone() {
        let mut chaos = ChaosConfiguration {
            black_hole_probability: 1.0,
            random_close_probability: 1.0,
            ..ChaosConfiguration::disabled()
        };
        NetworkFaultMask::all()
            .without(NetworkFault::BlackHole)
            .apply_to(&mut chaos);
        assert_zero(chaos.black_hole_probability);
        assert!(
            chaos.random_close_probability > 0.0,
            "removing one family must leave the others alone"
        );
        assert!(NetworkFaultMask::all().contains(NetworkFault::BlackHole));
        assert!(!NetworkFaultMask::none().contains(NetworkFault::BlackHole));
    }

    /// Assert an f64 is exactly `+0.0` (bit-exact, avoiding the float-cmp lint).
    fn assert_zero(value: f64) {
        assert_eq!(
            value.to_bits(),
            0.0_f64.to_bits(),
            "expected 0.0, got {value}"
        );
    }

    /// The families of a sampled profile after a mask are within the mask,
    /// and `names` lists them in mask order.
    #[test]
    fn the_families_of_a_masked_profile_stay_within_the_mask() {
        for seed in 0..64 {
            let mut config = swarm_for(seed);
            let mask = NetworkFaultMask::all()
                .without(NetworkFault::Partition)
                .without(NetworkFault::BlackHole);
            mask.apply_to(&mut config.chaos);
            let on = NetworkFaultMask::of(&config.chaos);
            assert!(!on.contains(NetworkFault::Partition));
            assert!(!on.contains(NetworkFault::BlackHole));
            let names = on.names();
            assert!(!names.contains("partition") && !names.contains("black_hole"));
        }
        assert_eq!(
            NetworkFaultMask::none()
                .with(NetworkFault::BlackHole)
                .with(NetworkFault::Clog)
                .names(),
            "clog,black_hole"
        );
    }
}

#[cfg(test)]
mod partition_strategy_tests {
    use super::{ChaosConfiguration, PartitionStrategy};
    use crate::sim::rng::{reset_sim_rng, set_sim_seed};
    use std::collections::BTreeSet;

    fn strategy_for(seed: u64) -> PartitionStrategy {
        reset_sim_rng();
        set_sim_seed(seed);
        ChaosConfiguration::random_for_seed().partition_strategy
    }

    #[test]
    fn random_for_seed_reaches_every_strategy() {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for seed in 0..500_u64 {
            seen.insert(format!("{:?}", strategy_for(seed)));
        }
        for expected in [
            PartitionStrategy::Random,
            PartitionStrategy::UniformSize,
            PartitionStrategy::IsolateSingle,
            PartitionStrategy::IsolateZone,
            PartitionStrategy::IsolateDatacenter,
            PartitionStrategy::AsymmetricSend,
            PartitionStrategy::AsymmetricRecv,
            PartitionStrategy::Bridge,
            PartitionStrategy::RandomPairs,
        ] {
            assert!(
                seen.contains(&format!("{expected:?}")),
                "no seed in 0..500 selected {expected:?}"
            );
        }
    }

    #[test]
    fn strategy_selection_is_reproducible_per_seed() {
        for seed in [0_u64, 1, 42, 12_345] {
            assert_eq!(strategy_for(seed), strategy_for(seed));
        }
    }
}

#[cfg(test)]
mod latency_distribution_tests {
    use super::{LatencyDistribution, NetworkConfiguration, sample_duration, sample_latency};
    use crate::sim::rng::set_sim_seed;
    use crate::storage::StorageConfiguration;
    use std::time::Duration;

    /// Collect `n` samples from a distribution under a fresh seed.
    fn samples(seed: u64, dist: &LatencyDistribution, n: usize) -> Vec<Duration> {
        set_sim_seed(seed);
        (0..n).map(|_| sample_latency(dist)).collect()
    }

    /// The 99th percentile of a sample set, by sorted index.
    fn p99(mut values: Vec<Duration>) -> Duration {
        values.sort_unstable();
        let idx = ((values.len() * 99) / 100).min(values.len() - 1);
        values[idx]
    }

    #[test]
    fn uniform_matches_sample_duration_byte_for_byte() {
        // The Uniform variant must consume exactly the same RNG as the legacy
        // `sample_duration`: identical value AND identical resulting RNG state
        // (one draw, no extra). Two interleaved draws prove both.
        let start = Duration::from_micros(100);
        let end = Duration::from_micros(600);
        let dist = LatencyDistribution::Uniform { start, end };
        let range = start..end;

        set_sim_seed(7);
        let a1 = sample_latency(&dist);
        let a2 = sample_duration(&range);

        set_sim_seed(7);
        let b1 = sample_duration(&range);
        let b2 = sample_duration(&range);

        assert_eq!((a1, a2), (b1, b2));
    }

    #[test]
    fn each_variant_is_deterministic_per_seed() {
        let variants = [
            LatencyDistribution::Uniform {
                start: Duration::from_micros(10),
                end: Duration::from_micros(60),
            },
            LatencyDistribution::Exponential {
                min: Duration::from_micros(10),
                mean: Duration::from_micros(100),
            },
            LatencyDistribution::Bimodal {
                fast_range: Duration::from_millis(1)..Duration::from_millis(2),
                slow_range: Duration::from_millis(50)..Duration::from_millis(100),
                slow_probability: 0.05,
            },
        ];
        for dist in &variants {
            let first = samples(42, dist, 64);
            let second = samples(42, dist, 64);
            assert_eq!(first, second, "distribution not deterministic: {dist:?}");
        }
    }

    #[test]
    fn default_configs_are_all_uniform() {
        let net = NetworkConfiguration::default();
        for dist in [
            &net.bind_latency,
            &net.accept_latency,
            &net.connect_latency,
            &net.write_latency,
        ] {
            assert!(
                dist.uniform_bounds().is_some(),
                "network default not uniform: {dist:?}"
            );
        }
        let storage = StorageConfiguration::default();
        for dist in [
            &storage.read_latency,
            &storage.write_latency,
            &storage.sync_latency,
        ] {
            assert!(
                dist.uniform_bounds().is_some(),
                "storage default not uniform: {dist:?}"
            );
        }
    }

    #[test]
    fn exponential_has_heavier_tail_than_uniform_at_equal_mean() {
        // Uniform [0, 2ms) and Exponential{min: 0, mean: 1ms} share a 1ms mean,
        // but the exponential's tail pushes its p99 well above the uniform's.
        let uniform = LatencyDistribution::Uniform {
            start: Duration::ZERO,
            end: Duration::from_millis(2),
        };
        let exponential = LatencyDistribution::Exponential {
            min: Duration::ZERO,
            mean: Duration::from_millis(1),
        };
        let uni_p99 = p99(samples(123, &uniform, 10_000));
        let exp_p99 = p99(samples(123, &exponential, 10_000));
        assert!(
            exp_p99 > uni_p99,
            "exponential p99 {exp_p99:?} should exceed uniform p99 {uni_p99:?}"
        );
    }

    #[test]
    fn bimodal_shows_fast_cluster_and_slow_tail() {
        let fast = Duration::from_millis(1)..Duration::from_millis(2);
        let slow = Duration::from_millis(50)..Duration::from_millis(100);
        let dist = LatencyDistribution::Bimodal {
            fast_range: fast.clone(),
            slow_range: slow.clone(),
            slow_probability: 0.05,
        };
        let values = samples(99, &dist, 10_000);
        let fast_count = values.iter().filter(|d| fast.contains(d)).count();
        let slow_count = values.iter().filter(|d| slow.contains(d)).count();
        assert!(
            fast_count > 8_000,
            "expected a dominant fast cluster, got {fast_count}"
        );
        assert!(slow_count > 0, "expected a non-empty slow tail");
        assert_eq!(fast_count + slow_count, values.len());
    }

    #[test]
    fn exponential_with_zero_mean_returns_min() {
        let dist = LatencyDistribution::Exponential {
            min: Duration::from_micros(42),
            mean: Duration::ZERO,
        };
        set_sim_seed(5);
        for _ in 0..100 {
            assert_eq!(sample_latency(&dist), Duration::from_micros(42));
        }
    }

    #[test]
    fn bimodal_probability_bounds_select_expected_range() {
        let fast = Duration::from_millis(1)..Duration::from_millis(2);
        let slow = Duration::from_millis(50)..Duration::from_millis(100);
        let never_slow = LatencyDistribution::Bimodal {
            fast_range: fast.clone(),
            slow_range: slow.clone(),
            slow_probability: 0.0,
        };
        let always_slow = LatencyDistribution::Bimodal {
            fast_range: fast.clone(),
            slow_range: slow.clone(),
            slow_probability: 1.0,
        };
        for d in samples(1, &never_slow, 500) {
            assert!(fast.contains(&d), "slow_probability 0.0 produced {d:?}");
        }
        for d in samples(2, &always_slow, 500) {
            assert!(slow.contains(&d), "slow_probability 1.0 produced {d:?}");
        }
    }

    #[test]
    fn exponential_saturates_instead_of_panicking() {
        // A mean near the Duration ceiling can overflow when scaled by the tail
        // factor; sampling must saturate, never panic.
        let dist = LatencyDistribution::Exponential {
            min: Duration::from_secs(1),
            mean: Duration::from_secs(u64::MAX / 2),
        };
        set_sim_seed(3);
        for _ in 0..1_000 {
            let sampled = sample_latency(&dist);
            assert!(sampled >= Duration::from_secs(1));
        }
    }
}

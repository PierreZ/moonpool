//! Mutable state owned by the simulated network engine.
//!
//! # Byte lifecycle
//!
//! Every byte an application writes to a simulated stream moves through four
//! places, always in this order and never skipping one:
//!
//! ```text
//! application write
//!     |  poll_write accepts min(len, available window)
//! local send queue        ConnectionState::send_buffer      (sender side)
//!     |  ProcessSendBuffer: latency sampled, chunk put on the wire
//! in flight               ConnectionState::in_flight        (sender side)
//!     |  Delivery event at deliver_at, unless the direction is held
//! peer receive buffer     ConnectionState::receive_buffer   (receiver side)
//!     |  poll_read drains
//! application read
//! ```
//!
//! A fault is defined for every stage. A partition that cuts the direction
//! stalls the send queue *and* freezes what is already in flight
//! ([`ConnectionState::in_flight_held_since`]); a black hole makes in-flight
//! bytes vanish at the instant they would land; an abort discards the send
//! queue and puts an RST in flight behind what is already on the wire. Bytes that reached the receive
//! buffer are the peer's: nothing on the wire can take them back.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    net::IpAddr,
    time::Duration,
};

use crate::network::NetworkConfiguration;

use super::{ConnectionId, ListenerId};

/// Where the ephemeral ports start: the IANA dynamic range.
pub(super) const FIRST_EPHEMERAL_PORT: u16 = 49_152;

/// A temporary connection clog.
#[derive(Debug)]
pub(crate) struct ClogState {
    pub(crate) expires_at: Duration,
}

/// What the peers of a dead process learn, and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeathNotice {
    /// The process died and its host lives on (a kill, an expired grace
    /// period, a restart in place): the host resets each connection. The
    /// RST is in flight like data, behind the bytes already on the wire.
    Reset,
    /// The host lost power: nothing is sent. A peer learns of the death only
    /// when its own data or FIN reaches the dead endpoint, which answers
    /// with one RST.
    Silent,
}

/// Reason for connection closure, distinguishing FIN from RST semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CloseReason {
    /// Connection is open.
    #[default]
    None,
    /// Graceful FIN close.
    Graceful,
    /// Aborted RST close.
    Aborted,
}

/// One item that has left its sender and not yet reached the peer's receive
/// buffer: a data chunk or the FIN that ends the stream.
///
/// Items are delivered strictly in `seq` order at `deliver_at`, which only
/// ever moves later (a partition freezes the flight and shifts every item by
/// the time it stayed cut). The `seq` doubles as the identity a scheduled
/// [`NetworkEvent::Delivery`](super::NetworkEvent::Delivery) refers to, so a
/// delivery event that fires for an item already delivered, or re-timed, is a
/// no-op.
#[derive(Debug, Clone)]
pub(crate) struct InFlight {
    pub(crate) seq: u64,
    pub(crate) deliver_at: Duration,
    pub(crate) payload: InFlightPayload,
}

/// What an in-flight item carries.
#[derive(Debug, Clone)]
pub(crate) enum InFlightPayload {
    /// Ordered stream bytes.
    Data(Vec<u8>),
    /// A graceful close; always the last item of a stream.
    Fin,
    /// A reset from an endpoint whose process died, whose application
    /// aborted it, or that was closed when data reached it; always the last
    /// item of a stream. It lands like data: behind the bytes already on the
    /// wire, after the link latency, and never across a partition.
    Rst,
}

impl InFlightPayload {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Data(bytes) => bytes.len(),
            Self::Fin | Self::Rst => 0,
        }
    }
}

/// A directed partition between two IP addresses.
#[derive(Debug, Clone)]
pub(crate) struct PartitionState {
    pub(crate) expires_at: Duration,
}

/// Bit-packed flags for a simulated connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ConnectionFlags(u16);

impl ConnectionFlags {
    const IS_CLOSED: u16 = 1 << 0;
    const SEND_CLOSED: u16 = 1 << 1;
    const RECV_CLOSED: u16 = 1 << 2;
    const GRACEFUL_CLOSE_PENDING: u16 = 1 << 6;
    const REMOTE_FIN_RECEIVED: u16 = 1 << 7;
    const SEND_IN_PROGRESS: u16 = 1 << 8;
    const SEND_STALLED: u16 = 1 << 9;
    const SEND_BLACK_HOLED: u16 = 1 << 10;
    const RESET_ON_ARRIVAL: u16 = 1 << 11;
    const APP_RELEASED: u16 = 1 << 12;
    const FIN_QUEUED: u16 = 1 << 13;
    const PEER_RESET: u16 = 1 << 14;
    const IN_HANDSHAKE: u16 = 1 << 15;

    fn get(self, mask: u16) -> bool {
        (self.0 & mask) != 0
    }

    fn set_bit(&mut self, mask: u16, value: bool) {
        if value {
            self.0 |= mask;
        } else {
            self.0 &= !mask;
        }
    }

    pub(crate) fn is_closed(self) -> bool {
        self.get(Self::IS_CLOSED)
    }

    pub(crate) fn set_is_closed(&mut self, value: bool) {
        self.set_bit(Self::IS_CLOSED, value);
    }

    pub(crate) fn send_closed(self) -> bool {
        self.get(Self::SEND_CLOSED)
    }

    pub(crate) fn set_send_closed(&mut self, value: bool) {
        self.set_bit(Self::SEND_CLOSED, value);
    }

    pub(crate) fn recv_closed(self) -> bool {
        self.get(Self::RECV_CLOSED)
    }

    pub(crate) fn set_recv_closed(&mut self, value: bool) {
        self.set_bit(Self::RECV_CLOSED, value);
    }

    pub(crate) fn graceful_close_pending(self) -> bool {
        self.get(Self::GRACEFUL_CLOSE_PENDING)
    }

    pub(crate) fn set_graceful_close_pending(&mut self, value: bool) {
        self.set_bit(Self::GRACEFUL_CLOSE_PENDING, value);
    }

    pub(crate) fn remote_fin_received(self) -> bool {
        self.get(Self::REMOTE_FIN_RECEIVED)
    }

    pub(crate) fn set_remote_fin_received(&mut self, value: bool) {
        self.set_bit(Self::REMOTE_FIN_RECEIVED, value);
    }

    pub(crate) fn send_in_progress(self) -> bool {
        self.get(Self::SEND_IN_PROGRESS)
    }

    pub(crate) fn set_send_in_progress(&mut self, value: bool) {
        self.set_bit(Self::SEND_IN_PROGRESS, value);
    }

    /// Whether a queued send is held back by a partition.
    ///
    /// A stalled connection owns no scheduled work: it is re-driven when the
    /// partitions blocking it heal.
    pub(crate) fn send_stalled(self) -> bool {
        self.get(Self::SEND_STALLED)
    }

    pub(crate) fn set_send_stalled(&mut self, value: bool) {
        self.set_bit(Self::SEND_STALLED, value);
    }

    /// Whether this endpoint's sends vanish: every chunk drained from the send
    /// buffer is dropped instead of delivered, and its FIN never leaves.
    ///
    /// The flag is permanent for the connection's lifetime; only a fresh
    /// connection is clean again.
    pub(crate) fn send_black_holed(self) -> bool {
        self.get(Self::SEND_BLACK_HOLED)
    }

    pub(crate) fn set_send_black_holed(&mut self, value: bool) {
        self.set_bit(Self::SEND_BLACK_HOLED, value);
    }

    /// The endpoint died silently (power loss): the first data or FIN that
    /// lands on it sends one RST back.
    pub(crate) fn reset_on_arrival(self) -> bool {
        self.get(Self::RESET_ON_ARRIVAL)
    }

    pub(crate) fn set_reset_on_arrival(&mut self, value: bool) {
        self.set_bit(Self::RESET_ON_ARRIVAL, value);
    }

    /// The server end of a connect that no listener has yet: on a real server,
    /// no socket exists for it.
    pub(crate) fn in_handshake(self) -> bool {
        self.get(Self::IN_HANDSHAKE)
    }

    pub(crate) fn set_in_handshake(&mut self, value: bool) {
        self.set_bit(Self::IN_HANDSHAKE, value);
    }

    /// The application dropped its stream: no handle will ever ask about
    /// this endpoint again.
    pub(crate) fn app_released(self) -> bool {
        self.get(Self::APP_RELEASED)
    }

    pub(crate) fn set_app_released(&mut self, value: bool) {
        self.set_bit(Self::APP_RELEASED, value);
    }

    /// This side's FIN is on the wire, or pending behind its send queue
    /// (`shutdown_send` or a graceful close put it there). A send side shut
    /// by a random close has no FIN: `send_closed` alone does not say one
    /// was sent.
    pub(crate) fn fin_queued(self) -> bool {
        self.get(Self::FIN_QUEUED)
    }

    pub(crate) fn set_fin_queued(&mut self, value: bool) {
        self.set_bit(Self::FIN_QUEUED, value);
    }

    /// The peer's RST landed here behind its FIN: the send side is gone, the
    /// application still reads, and this endpoint sends nothing any more, not
    /// even an RST of its own when it closes.
    pub(crate) fn peer_reset(self) -> bool {
        self.get(Self::PEER_RESET)
    }

    pub(crate) fn set_peer_reset(&mut self, value: bool) {
        self.set_bit(Self::PEER_RESET, value);
    }
}

/// One chunk the application wrote, waiting in the local send queue.
#[derive(Debug, Clone)]
pub(crate) struct SendChunk {
    pub(crate) data: Vec<u8>,
    /// The writer's clock when it wrote the chunk: the scheduler's, or the
    /// local clock of the writing process's poll under the CPU model. The
    /// chunk goes on the wire no earlier, so a process's send happens after
    /// the CPU time of the poll that made it, even when an earlier chunk's
    /// send is still in progress.
    pub(crate) ready_at: Duration,
}

/// State for one endpoint of a simulated TCP connection.
///
/// The sending half (`send_buffer`, `in_flight`, the delivery clock) belongs
/// to this endpoint and describes the direction `local_ip -> remote_ip`; the
/// receiving half is `receive_buffer`, filled by the peer's deliveries.
#[derive(Debug, Clone)]
pub(crate) struct ConnectionState {
    pub(crate) local_ip: Option<IpAddr>,
    pub(crate) remote_ip: Option<IpAddr>,
    pub(crate) peer_address: String,
    pub(crate) receive_buffer: VecDeque<u8>,
    pub(crate) paired_connection: Option<ConnectionId>,
    /// Chunks accepted from the application and not yet put on the wire.
    pub(crate) send_buffer: VecDeque<SendChunk>,
    /// Chunks (and at most one trailing FIN) on the wire towards the peer, in
    /// delivery order.
    pub(crate) in_flight: VecDeque<InFlight>,
    /// Set while a partition freezes the flight: the instant it was cut.
    ///
    /// A held direction delivers nothing. When every partition blocking it has
    /// healed, each in-flight item is re-timed by the time the direction spent
    /// cut, so the cut delays every byte it caught by exactly its own length
    /// and never reorders the stream.
    pub(crate) in_flight_held_since: Option<Duration>,
    /// Next `seq` to hand an in-flight item.
    pub(crate) next_in_flight_seq: u64,
    /// Delivery time of the most recent item put on the wire; the next item
    /// is delivered strictly after it, which is what keeps the stream FIFO.
    pub(crate) last_delivery_at: Option<Duration>,
    pub(crate) flags: ConnectionFlags,
    pub(crate) close_reason: CloseReason,
    /// Byte budget shared by every stage of this direction, see [`SendWindow`].
    pub(crate) window: SendWindow,
}

impl ConnectionState {
    /// Bytes waiting in the local send queue.
    pub(crate) fn queued_bytes(&self) -> usize {
        self.send_buffer.iter().map(|chunk| chunk.data.len()).sum()
    }

    /// Bytes on the wire (excluding the FIN, which carries none).
    pub(crate) fn in_flight_bytes(&self) -> usize {
        self.in_flight.iter().map(|item| item.payload.len()).sum()
    }
}

/// The end-to-end byte window of one stream direction.
///
/// `outstanding` counts every byte the application has written that the peer
/// application has not yet read, wherever it currently sits: the local send
/// queue, the flight, or the peer's receive buffer. It is acquired when
/// `poll_write` accepts the bytes and released only when the peer's
/// `poll_read` hands them to its application, byte for byte, so a slow reader
/// backs the writer up through every stage in between — the invariant is
///
/// ```text
/// outstanding = queued + in_flight + unread_at_peer + vanished
/// outstanding <= capacity
/// ```
///
/// where `vanished` are bytes a black hole swallowed, or that landed on a
/// closed socket: nobody acknowledges them, so the credit they took is never
/// returned. A black-holed direction fills its window and blocks instead of
/// accepting data forever, and a closed socket answers with an RST.
///
/// Moving bytes between the stages neither acquires nor releases. Bytes a
/// receive-shut peer discards on arrival are released (the kernel
/// acknowledges what it throws away), and bytes a close discards from the
/// local queue are released too, so a writer is never left parked on credits
/// nothing can return.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SendWindow {
    capacity: usize,
    outstanding: usize,
}

impl SendWindow {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            outstanding: 0,
        }
    }

    pub(crate) fn capacity(self) -> usize {
        self.capacity
    }

    pub(crate) fn outstanding(self) -> usize {
        self.outstanding
    }

    pub(crate) fn available(self) -> usize {
        self.capacity
            .checked_sub(self.outstanding)
            .expect("send window: outstanding bytes exceed the capacity")
    }

    /// Whether a writer parked on a full window should wake: once the free
    /// window is at least half of what is still outstanding, a third of the
    /// capacity when it filled. Linux wakes a blocked writer at the same mark
    /// (`sk_stream_write_space`: free space at least `sk_stream_min_wspace`,
    /// half the queued bytes). Waking on every byte a reader frees instead
    /// lets the writer take the window back a sliver at a time, so a stream
    /// that stays full moves a byte or two per write and the world spends a
    /// few events on every byte (silly-window syndrome).
    pub(crate) fn wakes_writer(self) -> bool {
        self.available()
            .checked_mul(2)
            .is_none_or(|doubled| doubled >= self.outstanding)
    }

    /// Take `bytes` of the window.
    ///
    /// # Panics
    ///
    /// Panics if that would push `outstanding` past the capacity: `poll_write`
    /// clamps to [`available`](Self::available) before it buffers, so an
    /// over-acquire is an accounting bug, not an operating condition.
    pub(crate) fn acquire(&mut self, bytes: usize) {
        let outstanding = self
            .outstanding
            .checked_add(bytes)
            .expect("send window: outstanding bytes overflow");
        assert!(
            outstanding <= self.capacity,
            "send window: acquired {bytes} bytes with only {} available",
            self.available()
        );
        self.outstanding = outstanding;
    }

    /// Return `bytes` to the window.
    ///
    /// # Panics
    ///
    /// Panics if more is released than is outstanding: a double release would
    /// otherwise let a writer overrun the window silently.
    pub(crate) fn release(&mut self, bytes: usize) {
        self.outstanding = self
            .outstanding
            .checked_sub(bytes)
            .expect("send window: released more bytes than were outstanding");
    }
}

/// Protocol state owned exclusively by the simulated network engine.
/// A live listener on one address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BoundListener {
    pub(crate) id: ListenerId,
    pub(crate) owner: IpAddr,
}

#[derive(Debug)]
pub(crate) struct NetworkState {
    pub(crate) next_connection_id: u64,
    pub(crate) next_listener_id: u64,
    pub(crate) next_ephemeral_port: u16,
    pub(crate) config: NetworkConfiguration,
    pub(crate) connections: BTreeMap<ConnectionId, ConnectionState>,
    /// The bound endpoints: which listener owns each address, and which
    /// process owns the listener. A `connect` to an address absent here is
    /// refused, a `bind` to one present fails with `AddrInUse`.
    pub(crate) bound: BTreeMap<String, BoundListener>,
    pub(crate) pending_connections: BTreeMap<String, VecDeque<ConnectionId>>,
    pub(crate) connection_clogs: BTreeMap<ConnectionId, ClogState>,
    pub(crate) read_clogs: BTreeMap<ConnectionId, ClogState>,
    pub(crate) ip_partitions: BTreeMap<(IpAddr, IpAddr), PartitionState>,
    pub(crate) send_partitions: BTreeMap<IpAddr, Duration>,
    pub(crate) recv_partitions: BTreeMap<IpAddr, Duration>,
    pub(crate) last_random_close_time: Duration,
    pub(crate) last_black_hole_time: Duration,
    /// When the next random partition starts; `None` until the rate is first
    /// seen non-zero (and again once it drops to zero).
    pub(crate) next_partition_at: Option<Duration>,
    /// When the next random interface clog starts; `None` like
    /// [`next_partition_at`](Self::next_partition_at).
    pub(crate) next_clog_at: Option<Duration>,
    /// When the next idle drop happens; `None` like
    /// [`next_partition_at`](Self::next_partition_at).
    pub(crate) next_idle_drop_at: Option<Duration>,
    pub(crate) pair_latencies: BTreeMap<(IpAddr, IpAddr), Duration>,
    /// The ordered pairs whose streams keep the window of a slow link.
    pub(crate) slow_links: BTreeSet<(IpAddr, IpAddr)>,
    /// Per-process network slowness of a gray failure (see
    /// [`Slowness`](crate::Slowness)): the latency of every chunk to or from
    /// that process is multiplied by it. A process absent here is healthy.
    pub(crate) slow_factors: BTreeMap<IpAddr, u32>,
}

impl NetworkState {
    /// The network slowness of `ip` (1 is healthy).
    pub(crate) fn slow_factor(&self, ip: IpAddr) -> u32 {
        self.slow_factors.get(&ip).copied().unwrap_or(1)
    }

    pub(crate) fn new(config: NetworkConfiguration) -> Self {
        Self {
            next_connection_id: 0,
            next_listener_id: 0,
            next_ephemeral_port: FIRST_EPHEMERAL_PORT,
            config,
            connections: BTreeMap::new(),
            bound: BTreeMap::new(),
            pending_connections: BTreeMap::new(),
            connection_clogs: BTreeMap::new(),
            read_clogs: BTreeMap::new(),
            ip_partitions: BTreeMap::new(),
            send_partitions: BTreeMap::new(),
            recv_partitions: BTreeMap::new(),
            last_random_close_time: Duration::ZERO,
            last_black_hole_time: Duration::ZERO,
            next_partition_at: None,
            next_clog_at: None,
            next_idle_drop_at: None,
            pair_latencies: BTreeMap::new(),
            slow_links: BTreeSet::new(),
            slow_factors: BTreeMap::new(),
        }
    }

    pub(crate) fn parse_ip_from_addr(addr: &str) -> Option<IpAddr> {
        if addr.starts_with('[')
            && let Some(bracket_end) = addr.find(']')
        {
            return addr[1..bracket_end].parse().ok();
        }
        if let Some(colon_pos) = addr.rfind(':') {
            addr[..colon_pos].parse().ok()
        } else {
            addr.parse().ok()
        }
    }

    /// Deadline at which every partition blocking `from_ip -> to_ip` has healed.
    ///
    /// Returns `None` when the direction is not partitioned at `now`. Directed,
    /// send-side, and receive-side partitions can overlap, so the caller has to
    /// wait for the latest of the deadlines currently in force. No partition
    /// cuts a process from itself: its own traffic never leaves the machine.
    pub(crate) fn partition_clear_at(
        &self,
        from_ip: IpAddr,
        to_ip: IpAddr,
        now: Duration,
    ) -> Option<Duration> {
        if from_ip == to_ip {
            return None;
        }
        [
            self.ip_partitions
                .get(&(from_ip, to_ip))
                .map(|partition| partition.expires_at),
            self.send_partitions.get(&from_ip).copied(),
            self.recv_partitions.get(&to_ip).copied(),
        ]
        .into_iter()
        .flatten()
        .filter(|expires_at| now < *expires_at)
        .max()
    }

    pub(crate) fn is_partitioned(&self, from_ip: IpAddr, to_ip: IpAddr, now: Duration) -> bool {
        self.partition_clear_at(from_ip, to_ip, now).is_some()
    }

    /// Deadline at which `connection_id` may send again, if it is partitioned.
    pub(crate) fn connection_partition_clear_at(
        &self,
        connection_id: ConnectionId,
        now: Duration,
    ) -> Option<Duration> {
        let connection = self.connections.get(&connection_id)?;
        self.partition_clear_at(connection.local_ip?, connection.remote_ip?, now)
    }
}

#[cfg(test)]
mod tests {
    use super::SendWindow;

    #[test]
    fn the_window_accounts_byte_for_byte() {
        let mut window = SendWindow::new(10);
        assert_eq!(window.available(), 10);
        window.acquire(7);
        assert_eq!(window.outstanding(), 7);
        assert_eq!(window.available(), 3);
        window.release(3);
        window.release(4);
        assert_eq!(window.outstanding(), 0);
        assert_eq!(window.available(), 10);
    }

    #[test]
    fn a_full_window_wakes_its_writer_only_once_a_third_is_free() {
        let mut window = SendWindow::new(90);
        assert!(window.wakes_writer(), "an empty window");
        window.acquire(90);
        assert!(!window.wakes_writer(), "a full window");
        window.release(1);
        assert!(!window.wakes_writer(), "one byte read back is a sliver");
        window.release(28);
        assert!(!window.wakes_writer(), "29 free of 90 is under a third");
        window.release(1);
        assert!(window.wakes_writer(), "30 free, 60 outstanding");
        window.release(60);
        assert!(window.wakes_writer(), "drained");
    }

    #[test]
    #[should_panic(expected = "released more bytes than were outstanding")]
    fn a_double_release_is_caught() {
        let mut window = SendWindow::new(10);
        window.acquire(4);
        window.release(4);
        window.release(1);
    }

    #[test]
    #[should_panic(expected = "acquired 5 bytes with only 2 available")]
    fn an_over_acquire_is_caught() {
        let mut window = SendWindow::new(10);
        window.acquire(8);
        window.acquire(5);
    }
}

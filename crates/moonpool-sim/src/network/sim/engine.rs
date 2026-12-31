//! Stateful network simulation independent from the global event scheduler.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    task::Waker,
    time::Duration,
};

use crate::{
    SimulationError, SimulationResult,
    chaos::fault_events::SimFaultEvent,
    locality::LocalityInfo,
    network::{LinkLatencyConfig, NetworkConfiguration, SLOW_LINK_WINDOW_BYTES},
    sim::{
        rng::{sim_random_bool, sim_random_range},
        wakers::{WakeBatch, WakerRegistry},
    },
};

use super::{
    ConnectionId, ListenerId, NetworkEvent,
    datagram::DatagramNetwork,
    event::NetworkOperationId,
    state::{
        BoundListener, CloseReason, ConnectionFlags, ConnectionState, DeathNotice,
        FIRST_EPHEMERAL_PORT, NetworkState, SendChunk, SendWindow,
    },
    unix::UnixNetwork,
};

#[derive(Debug, Default)]
pub(super) struct NetworkWaiters {
    accepts: BTreeMap<String, BTreeMap<AcceptWaiterId, Waker>>,
    connects: BTreeMap<String, BTreeMap<ConnectWaiterId, ConnectWaiter>>,
    /// The connects whose handshake a partition holds.
    cut_connects: BTreeMap<ConnectWaiterId, (ConnectionId, Waker)>,
    pub(super) reads: WakerRegistry<ConnectionId>,
    pub(super) write_clogs: WakerRegistry<ConnectionId>,
    pub(super) read_clogs: WakerRegistry<ConnectionId>,
    pub(super) send_buffers: WakerRegistry<ConnectionId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct AcceptWaiterId(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ConnectWaiterId(u64);

#[derive(Debug)]
struct ConnectWaiter {
    listener_id: ListenerId,
    connection_id: ConnectionId,
    waker: Waker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingPublish {
    Published,
    Full,
    /// A partition cuts one direction of the link: the handshake waits.
    Cut,
    Unbound,
    Aborted,
}

#[derive(Debug)]
struct AcceptReservation {
    addr: String,
    listener_id: ListenerId,
    connection_id: ConnectionId,
    waker: Waker,
}

/// Ordered changes emitted by the network engine for the coordinator to apply.
#[derive(Debug, Default)]
pub(crate) struct NetworkActions {
    scheduled: Vec<(Duration, NetworkEvent)>,
    faults: Vec<SimFaultEvent>,
}

impl NetworkActions {
    pub(crate) fn schedule_at(&mut self, at: Duration, event: NetworkEvent) {
        self.scheduled.push((at, event));
    }

    pub(crate) fn record(&mut self, fault: SimFaultEvent) {
        self.faults.push(fault);
    }

    pub(crate) fn extend(&mut self, other: Self) {
        self.scheduled.extend(other.scheduled);
        self.faults.extend(other.faults);
    }

    pub(crate) fn into_parts(self) -> (Vec<(Duration, NetworkEvent)>, Vec<SimFaultEvent>) {
        (self.scheduled, self.faults)
    }
}

/// Network protocol state, topology, fault injection, and resource waiters.
#[derive(Debug)]
pub(crate) struct NetworkSimulation {
    pub(super) state: NetworkState,
    pub(super) waiters: NetworkWaiters,
    pub(super) localities: BTreeMap<IpAddr, LocalityInfo>,
    pub(super) last_bit_flip_time: Duration,
    next_operation_id: u64,
    next_accept_waiter_id: u64,
    next_connect_waiter_id: u64,
    completed_operations: BTreeSet<NetworkOperationId>,
    failed_operations: BTreeSet<NetworkOperationId>,
    failed_accepts: BTreeMap<AcceptWaiterId, SimulationError>,
    failed_connects: BTreeSet<ConnectWaiterId>,
    accept_reservations: BTreeMap<AcceptWaiterId, AcceptReservation>,
    /// The instant each published connection becomes acceptable. The accept
    /// latency is charged to the connection when it enters the backlog, as a
    /// kernel completes the handshake whether or not an `accept()` is
    /// pending: dropping an `AcceptFuture` returns the connection to the
    /// queue with its clock intact, and a later accept waits out only the
    /// remainder (#210).
    accept_ready_at: BTreeMap<ConnectionId, Duration>,
    operation_waiters: WakerRegistry<NetworkOperationId>,
    /// Shown every delivery of stream bytes.
    pub(super) taps: TapSlot,
    /// The UDP sockets, and the datagrams between them.
    pub(super) datagrams: DatagramNetwork,
    /// The Unix sockets, and the bytes between them.
    pub(super) unix: UnixNetwork,
    /// The world is over: no partition holds a connect any more.
    is_shut_down: bool,
}

/// Holds the installed [`NetworkTap`](crate::network::NetworkTap)s in a
/// `Debug` struct.
#[derive(Clone, Default)]
pub(crate) struct TapSlot(pub(super) Vec<crate::network::NetworkTap>);

impl std::fmt::Debug for TapSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TapSlot({})", self.0.len())
    }
}

/// Draw the window of a stream over a link with `latency`: up to 5 MB, and at
/// least what 25 MB each second need to cross it (`sim2.actor.cpp:355`).
fn sample_window(latency: Duration) -> usize {
    const BYTES_PER_MICROSECOND: u128 = 25;
    let crossing = latency.saturating_add(Duration::from_millis(2));
    let floor = usize::try_from(BYTES_PER_MICROSECOND.saturating_mul(crossing.as_micros()))
        .unwrap_or(usize::MAX);
    sim_random_range(0..5_000_000_usize).max(floor)
}

/// Reject a configuration the engine cannot run: a value that would panic
/// deep inside a send or a delivery, or park every writer for good.
///
/// # Panics
///
/// Panics with the name of the first invalid field.
fn validate_config(config: &NetworkConfiguration) {
    assert!(
        config.accept_backlog_capacity > 0,
        "accept backlog capacity must be positive"
    );
    assert!(
        config.tcp_send_window_bytes != Some(0),
        "tcp_send_window_bytes must be positive: a zero window parks every write"
    );
    assert!(
        config.udp_receive_buffer_bytes > 0,
        "udp_receive_buffer_bytes must be positive"
    );
    assert!(
        config.chaos.partial_write_max_bytes > 0,
        "partial_write_max_bytes must be positive: a partial write sends at least one byte"
    );
    assert!(
        config.chaos.bit_flip_min_bits <= config.chaos.bit_flip_max_bits,
        "bit_flip_min_bits must not exceed bit_flip_max_bits"
    );
}

/// Scan the IANA dynamic-port range once, starting at the deterministic
/// `cursor`, for a port that `is_free`.
pub(super) fn allocate_ephemeral_port(
    cursor: &mut u16,
    is_free: impl Fn(u16) -> bool,
) -> Option<u16> {
    (FIRST_EPHEMERAL_PORT..=u16::MAX)
        .map(|_| {
            let port = *cursor;
            *cursor = port.checked_add(1).unwrap_or(FIRST_EPHEMERAL_PORT);
            port
        })
        .find(|port| is_free(*port))
}

impl NetworkSimulation {
    pub(crate) fn new(config: NetworkConfiguration) -> Self {
        validate_config(&config);
        Self {
            state: NetworkState::new(config),
            waiters: NetworkWaiters::default(),
            localities: BTreeMap::new(),
            last_bit_flip_time: Duration::ZERO,
            next_operation_id: 0,
            next_accept_waiter_id: 0,
            next_connect_waiter_id: 0,
            completed_operations: BTreeSet::new(),
            taps: TapSlot::default(),
            failed_operations: BTreeSet::new(),
            failed_accepts: BTreeMap::new(),
            failed_connects: BTreeSet::new(),
            accept_reservations: BTreeMap::new(),
            accept_ready_at: BTreeMap::new(),
            operation_waiters: WakerRegistry::default(),
            datagrams: DatagramNetwork::default(),
            unix: UnixNetwork::default(),
            is_shut_down: false,
        }
    }

    pub(crate) fn config(&self) -> &NetworkConfiguration {
        &self.state.config
    }

    /// Endpoints the table still holds (two per pair).
    #[cfg(test)]
    pub(crate) fn connection_count(&self) -> usize {
        self.state.connections.len()
    }

    pub(crate) fn set_config(
        &mut self,
        config: NetworkConfiguration,
        now: Duration,
    ) -> (NetworkActions, WakeBatch) {
        validate_config(&config);
        let schedule_maintenance =
            config.chaos.partition_rate > 0.0 || config.chaos.clog_rate > 0.0;
        let backlog_grew =
            config.accept_backlog_capacity > self.state.config.accept_backlog_capacity;
        self.state.config = config;
        let mut actions = NetworkActions::default();
        if schedule_maintenance {
            actions.schedule_at(now, NetworkEvent::Maintenance);
        }
        let mut wakes = WakeBatch::default();
        if backlog_grew {
            let addresses: Vec<String> = self.waiters.connects.keys().cloned().collect();
            for addr in addresses {
                self.wake_first_connect_if_room(&addr, &mut wakes);
            }
        }
        (actions, wakes)
    }

    pub(crate) fn set_localities(&mut self, localities: BTreeMap<IpAddr, LocalityInfo>) {
        self.localities = localities;
    }

    /// Add a tap that is shown every delivery of stream bytes.
    pub(crate) fn add_tap(&mut self, tap: crate::network::NetworkTap) {
        self.taps.0.push(tap);
    }

    /// Bind `addr` for `owner`, resolving a numeric socket address's port zero
    /// to a free ephemeral port. Other addresses remain opaque logical names.
    pub(crate) fn bind_listener(
        &mut self,
        addr: &str,
        owner: IpAddr,
    ) -> Result<(ListenerId, String), io::ErrorKind> {
        let resolved = match addr.parse::<SocketAddr>() {
            Ok(socket) if socket.port() == 0 => self.allocate_ephemeral_addr(socket)?,
            _ => addr.to_string(),
        };
        if self.state.bound.contains_key(&resolved) {
            return Err(io::ErrorKind::AddrInUse);
        }
        let id = ListenerId(self.state.next_listener_id);
        self.state.next_listener_id += 1;
        self.state
            .bound
            .insert(resolved.clone(), BoundListener { id, owner });
        Ok((id, resolved))
    }

    /// A live explicit bind in the ephemeral range also occupies its port.
    fn allocate_ephemeral_addr(&mut self, socket: SocketAddr) -> Result<String, io::ErrorKind> {
        let bound = &self.state.bound;
        let address = |port| SocketAddr::new(socket.ip(), port).to_string();
        allocate_ephemeral_port(&mut self.state.next_ephemeral_port, |port| {
            !bound.contains_key(&address(port))
        })
        .map(address)
        .ok_or(io::ErrorKind::AddrNotAvailable)
    }

    /// Release the address `id` holds, if it still holds it (a later bind may
    /// have taken the address after a shutdown cleared the registry).
    /// Connections that arrived and were never accepted are reset: nobody will
    /// ever accept them.
    pub(crate) fn unbind_listener(&mut self, id: ListenerId) -> WakeBatch {
        let Some(addr) = self
            .state
            .bound
            .iter()
            .find_map(|(addr, bound)| (bound.id == id).then(|| addr.clone()))
        else {
            return WakeBatch::default();
        };
        self.state.bound.remove(&addr);
        self.abort_backlog(&addr)
    }

    /// Release every listener `ip` owns: what a crash does to a process's
    /// sockets.
    pub(crate) fn unbind_listeners_for_ip(&mut self, ip: IpAddr) -> WakeBatch {
        let ids: Vec<ListenerId> = self
            .state
            .bound
            .values()
            .filter(|bound| bound.owner == ip)
            .map(|bound| bound.id)
            .collect();
        let mut wakes = WakeBatch::default();
        for id in ids {
            wakes.append(self.unbind_listener(id));
        }
        wakes
    }

    /// Whether a live listener holds `addr`.
    pub(crate) fn is_bound(&self, addr: &str) -> bool {
        self.state.bound.contains_key(addr)
    }

    pub(crate) fn listener_matches(&self, addr: &str, id: ListenerId) -> bool {
        self.state
            .bound
            .get(addr)
            .is_some_and(|bound| bound.id == id)
    }

    /// Reset all unaccepted endpoints and wake every waiter tied to this
    /// listener generation. A later bind at the same address starts fresh.
    fn abort_backlog(&mut self, addr: &str) -> WakeBatch {
        let mut queued: Vec<ConnectionId> = self
            .state
            .pending_connections
            .remove(addr)
            .map_or_default(Vec::from);
        let mut wakes = WakeBatch::default();
        let reserved_ids: Vec<AcceptWaiterId> = self
            .accept_reservations
            .iter()
            .filter_map(|(id, reservation)| (reservation.addr == addr).then_some(*id))
            .collect();
        for id in reserved_ids {
            if let Some(reservation) = self.accept_reservations.remove(&id) {
                queued.push(reservation.connection_id);
                self.failed_accepts.insert(
                    id,
                    SimulationError::InvalidState("listener closed".to_string()),
                );
                wakes.extend([reservation.waker]);
            }
        }
        if let Some(waiters) = self.waiters.accepts.remove(addr) {
            for (id, waker) in waiters {
                self.failed_accepts.insert(
                    id,
                    SimulationError::InvalidState("listener closed".to_string()),
                );
                wakes.extend([waker]);
            }
        }
        if let Some(waiters) = self.waiters.connects.remove(addr) {
            for (id, waiter) in waiters {
                self.failed_connects.insert(id);
                wakes.extend([waiter.waker]);
            }
        }
        for id in queued {
            self.accept_ready_at.remove(&id);
            wakes.append(self.close_aborted(id));
        }
        wakes
    }

    /// Drain up to `buf.len()` bytes from `connection_id`'s receive buffer.
    ///
    /// Exactly the bytes handed to the application are released from the
    /// peer's send window (see [`SendWindow`]): a partial read returns a
    /// partial credit, and a writer parked on that window is woken. Draws
    /// randomness only when data is available and the partial-read fault
    /// fires; an empty read consumes none.
    pub(crate) fn read(
        &mut self,
        connection_id: ConnectionId,
        buf: &mut [u8],
    ) -> (SimulationResult<usize>, WakeBatch) {
        let partial_read_max_bytes = self.state.config.chaos.partial_read_max_bytes;
        let mut wakes = WakeBatch::default();
        let Some(connection) = self.state.connections.get_mut(&connection_id) else {
            return (
                Err(SimulationError::InvalidState(
                    "connection not found".to_string(),
                )),
                wakes,
            );
        };
        let available = buf.len().min(connection.receive_buffer.len());
        let limit = if available > 0 && crate::buggify!() {
            let max_read = available.min(partial_read_max_bytes);
            if max_read >= 1 {
                sim_random_range(1..max_read + 1)
            } else {
                available
            }
        } else {
            available
        };
        if limit < available {
            crate::assert_reachable!("network: a read returns partially");
        }
        for (slot, byte) in buf.iter_mut().zip(connection.receive_buffer.drain(..limit)) {
            *slot = byte;
        }
        if limit > 0
            && let Some(sender) = connection.paired_connection
        {
            self.release_window(sender, limit, &mut wakes);
        }
        (Ok(limit), wakes)
    }

    /// Return `bytes` to `sender`'s window and wake a writer parked on it
    /// once the window has room enough ([`SendWindow::wakes_writer`]).
    pub(super) fn release_window(
        &mut self,
        sender: ConnectionId,
        bytes: usize,
        wakes: &mut WakeBatch,
    ) {
        if bytes == 0 {
            return;
        }
        if let Some(sender_state) = self.state.connections.get_mut(&sender) {
            sender_state.window.release(bytes);
            if sender_state.window.wakes_writer() {
                Self::take_waiter(&mut self.waiters.send_buffers, sender, wakes);
            }
        }
    }

    /// Drop everything still queued locally on `id`, returning its bytes to
    /// the window: nothing can deliver them any more, so nothing else could
    /// ever release them.
    pub(super) fn discard_send_queue(&mut self, id: ConnectionId) {
        if let Some(connection) = self.state.connections.get_mut(&id) {
            let queued = connection.queued_bytes();
            connection.send_buffer.clear();
            connection.window.release(queued);
        }
    }

    /// Drop what `id` received but never read — it is reset, or its receive
    /// side is cut, so nothing will read it now — and return the bytes
    /// to the peer's window, waking a writer parked on them. The kernel does
    /// the same: a receive buffer freed by a close was acknowledged already.
    fn discard_receive_buffer(&mut self, id: ConnectionId, wakes: &mut WakeBatch) {
        let Some(connection) = self.state.connections.get_mut(&id) else {
            return;
        };
        let unread = connection.receive_buffer.len();
        connection.receive_buffer.clear();
        if let Some(sender) = connection.paired_connection {
            self.release_window(sender, unread, wakes);
        }
    }

    /// Drop everything `id` has on the wire (an abort resets the flight) and
    /// return its bytes to the window.
    fn discard_in_flight(&mut self, id: ConnectionId) {
        if let Some(connection) = self.state.connections.get_mut(&id) {
            let in_flight = connection.in_flight_bytes();
            connection.in_flight.clear();
            connection.in_flight_held_since = None;
            connection.window.release(in_flight);
        }
    }

    /// Whether a partition holds bytes in flight on some connection.
    pub(crate) fn has_held_in_flight(&self) -> bool {
        self.state
            .connections
            .values()
            .any(|connection| connection.in_flight_held_since.is_some())
    }

    pub(crate) fn has_readable_data(&self, connection_id: ConnectionId) -> bool {
        self.state
            .connections
            .get(&connection_id)
            .is_some_and(|connection| !connection.receive_buffer.is_empty())
    }

    pub(crate) fn buffer_send(
        &mut self,
        connection_id: ConnectionId,
        data: Vec<u8>,
        now: Duration,
        ready_at: Duration,
    ) -> SimulationResult<NetworkActions> {
        let connection = self
            .state
            .connections
            .get_mut(&connection_id)
            .ok_or_else(|| SimulationError::InvalidState("connection not found".to_string()))?;
        // The window is taken here, the moment the application's bytes are
        // accepted, and given back only by the peer's read.
        connection.window.acquire(data.len());
        connection
            .send_buffer
            .push_back(SendChunk { data, ready_at });
        let mut actions = NetworkActions::default();
        if !connection.flags.send_in_progress() {
            connection.flags.set_send_in_progress(true);
            actions.schedule_at(now, NetworkEvent::ProcessSendBuffer { connection_id });
        }
        Ok(actions)
    }

    pub(crate) fn create_connection_pair(
        &mut self,
        client_addr: &str,
        server_addr: &str,
    ) -> (ConnectionId, ConnectionId) {
        let client_conn = ConnectionId(self.state.next_connection_id);
        self.state.next_connection_id += 1;
        let server_conn = ConnectionId(self.state.next_connection_id);
        self.state.next_connection_id += 1;
        let client_endpoint = NetworkState::parse_ip_from_addr(client_addr);
        // The server's IP is the one in the address; a listener bound by a
        // logical name has none, so its owner serves it. Partitions, clogs,
        // slowness and kills then reach the connection through that machine.
        let server_endpoint = NetworkState::parse_ip_from_addr(server_addr).or_else(|| {
            self.state
                .bound
                .get(server_addr)
                .map(|listener| listener.owner)
        });
        let ephemeral_peer_addr = match client_endpoint {
            Some(IpAddr::V4(ipv4)) => {
                let octets = ipv4.octets();
                let offset =
                    u8::try_from(sim_random_range(0u32..256)).expect("range bounded to u8");
                let ip = std::net::Ipv4Addr::new(
                    octets[0],
                    octets[1],
                    octets[2],
                    octets[3].wrapping_add(offset),
                );
                let port = sim_random_range(40000u16..60000);
                format!("{ip}:{port}")
            }
            Some(IpAddr::V6(ipv6)) => {
                let mut segments = ipv6.segments();
                segments[7] = segments[7].wrapping_add(sim_random_range(0u16..256));
                let ip = std::net::Ipv6Addr::from(segments);
                let port = sim_random_range(40000u16..60000);
                format!("[{ip}]:{port}")
            }
            None => format!("unknown:{}", sim_random_range(40000u16..60000)),
        };
        // FDB SimClogging: the permanent latency and speed of a pair, fixed at
        // first contact for both directions.
        let client_window = self.stream_window(client_endpoint, server_endpoint);
        let server_window = self.stream_window(server_endpoint, client_endpoint);
        let connection =
            |local_ip, remote_ip, peer_address, paired_connection, window| ConnectionState {
                local_ip,
                remote_ip,
                peer_address,
                receive_buffer: VecDeque::new(),
                paired_connection: Some(paired_connection),
                send_buffer: VecDeque::new(),
                in_flight: VecDeque::new(),
                in_flight_held_since: None,
                next_in_flight_seq: 0,
                last_delivery_at: None,
                flags: ConnectionFlags::default(),
                close_reason: CloseReason::None,
                window: SendWindow::new(window),
            };
        self.state.connections.insert(
            client_conn,
            connection(
                client_endpoint,
                server_endpoint,
                server_addr.to_owned(),
                server_conn,
                client_window,
            ),
        );
        let mut server = connection(
            server_endpoint,
            client_endpoint,
            ephemeral_peer_addr,
            client_conn,
            server_window,
        );
        server.flags.set_in_handshake(true);
        self.state.connections.insert(server_conn, server);
        (client_conn, server_conn)
    }

    pub(crate) fn discard_connection_pair(&mut self, id: ConnectionId) -> WakeBatch {
        let paired = self.paired(id);
        let mut wakes = WakeBatch::default();
        for current in [Some(id), paired].into_iter().flatten() {
            self.state.connections.remove(&current);
            self.state.connection_clogs.remove(&current);
            self.state.read_clogs.remove(&current);
            self.accept_ready_at.remove(&current);
            wakes.push(self.waiters.reads.take(&current));
            Self::take_waiter(&mut self.waiters.write_clogs, current, &mut wakes);
            Self::take_waiter(&mut self.waiters.read_clogs, current, &mut wakes);
            Self::take_waiter(&mut self.waiters.send_buffers, current, &mut wakes);
            for queue in self.state.pending_connections.values_mut() {
                queue.retain(|connection| *connection != current);
            }
        }
        self.state
            .pending_connections
            .retain(|_, queue| !queue.is_empty());
        wakes
    }

    /// The application dropped its stream on `id` (after the close that the
    /// drop makes). Remove the pair once nothing can use it any more.
    pub(crate) fn release_endpoint(&mut self, id: ConnectionId) -> WakeBatch {
        if let Some(connection) = self.state.connections.get_mut(&id) {
            connection.flags.set_app_released(true);
        }
        self.reap_if_finished(id)
    }

    /// Remove `id` and its peer from the table once the pair is finished:
    /// both endpoints closed and released by their application, and nothing
    /// queued, pending or in flight in either direction. Without this, every
    /// closed pair stays for the whole run, and each scan of the table
    /// (partition, clog, idle drop, heal, kill) grows with the total number
    /// of connections ever made.
    ///
    /// Draws nothing and changes no behavior: every scan already skips a
    /// closed endpoint with an empty flight, and the events still scheduled
    /// for the pair find no connection and do nothing. An endpoint that no
    /// application ever accepted is never released, so it stays.
    pub(super) fn reap_if_finished(&mut self, id: ConnectionId) -> WakeBatch {
        let finished = |connection: &ConnectionState| {
            connection.flags.is_closed()
                && connection.flags.app_released()
                && !connection.flags.graceful_close_pending()
                && connection.send_buffer.is_empty()
                && connection.in_flight.is_empty()
        };
        let Some(peer) = self.paired(id) else {
            return WakeBatch::default();
        };
        if [id, peer]
            .iter()
            .all(|endpoint| self.connection(*endpoint).is_some_and(finished))
        {
            return self.discard_connection_pair(id);
        }
        WakeBatch::default()
    }

    pub(crate) fn register_read(&mut self, id: ConnectionId, waker: &Waker) -> bool {
        if self
            .connection(id)
            .is_none_or(|connection| connection.flags.is_closed())
        {
            return false;
        }
        self.waiters.reads.register(id, waker);
        true
    }

    pub(crate) fn allocate_accept_waiter(&mut self) -> Option<AcceptWaiterId> {
        let id = AcceptWaiterId(self.next_accept_waiter_id);
        self.next_accept_waiter_id = self.next_accept_waiter_id.checked_add(1)?;
        Some(id)
    }

    pub(crate) fn allocate_connect_waiter(&mut self) -> Option<ConnectWaiterId> {
        let id = ConnectWaiterId(self.next_connect_waiter_id);
        self.next_connect_waiter_id = self.next_connect_waiter_id.checked_add(1)?;
        Some(id)
    }

    /// Publish the connection when a slot is open and every older parked
    /// connect has gone first. Otherwise retain its waker until accept frees
    /// a slot or the listener goes away.
    pub(crate) fn poll_store_pending(
        &mut self,
        addr: &str,
        connection_id: ConnectionId,
        id: ConnectWaiterId,
        context_waker: Waker,
        now: Duration,
    ) -> (PendingPublish, WakeBatch) {
        let mut wakes = WakeBatch::default();
        // Nothing crosses a cut link: no answer of the listener either.
        if self.is_handshake_cut(connection_id, now) {
            if self.remove_connect_waiter(addr, id) {
                self.wake_first_connect_if_room(addr, &mut wakes);
            }
            let held = (connection_id, context_waker);
            self.waiters.cut_connects.insert(id, held);
            return (PendingPublish::Cut, wakes);
        }
        self.waiters.cut_connects.remove(&id);
        if self.failed_connects.remove(&id) {
            return (PendingPublish::Unbound, wakes);
        }
        if self.is_closed(connection_id) {
            wakes.append(self.cancel_connect_waiter(addr, id));
            return (PendingPublish::Aborted, wakes);
        }
        let Some(listener_id) = self.state.bound.get(addr).map(|bound| bound.id) else {
            return (PendingPublish::Unbound, wakes);
        };
        if self
            .waiters
            .connects
            .get(addr)
            .and_then(|waiters| waiters.get(&id))
            .is_some_and(|waiter| waiter.listener_id != listener_id)
        {
            wakes.append(self.cancel_connect_waiter(addr, id));
            return (PendingPublish::Unbound, wakes);
        }
        let first = self
            .waiters
            .connects
            .get(addr)
            .and_then(|waiters| waiters.keys().next().copied());
        if self.has_backlog_room(addr) && first.is_none_or(|first| first == id) {
            self.remove_connect_waiter(addr, id);
            wakes.append(self.publish_pending(addr, listener_id, connection_id, now));
            self.wake_first_connect_if_room(addr, &mut wakes);
            return (PendingPublish::Published, wakes);
        }
        let waiters = self.waiters.connects.entry(addr.to_string()).or_default();
        if !waiters
            .get(&id)
            .is_some_and(|waiter| waiter.waker.will_wake(&context_waker))
        {
            waiters.insert(
                id,
                ConnectWaiter {
                    listener_id,
                    connection_id,
                    waker: context_waker,
                },
            );
        }
        self.wake_first_connect_if_room(addr, &mut wakes);
        (PendingPublish::Full, wakes)
    }

    /// Whether a partition cuts the link of a connect in one direction: its SYN
    /// or the answer to it does not arrive.
    fn is_handshake_cut(&self, id: ConnectionId, now: Duration) -> bool {
        if self.is_shut_down {
            return false;
        }
        let ends = self
            .connection(id)
            .and_then(|end| end.local_ip.zip(end.remote_ip));
        ends.is_some_and(|(here, there)| {
            self.state.is_partitioned(here, there, now)
                || self.state.is_partitioned(there, here, now)
        })
    }

    /// Whether a healed partition held a connect that can go on.
    pub(super) fn has_released_connect(&self, now: Duration) -> bool {
        let mut held = self.waiters.cut_connects.values();
        held.any(|(id, _)| !self.is_handshake_cut(*id, now))
    }

    fn remove_connect_waiter(&mut self, addr: &str, id: ConnectWaiterId) -> bool {
        let removed = self
            .waiters
            .connects
            .get_mut(addr)
            .and_then(|waiters| waiters.remove(&id))
            .is_some();
        if self
            .waiters
            .connects
            .get(addr)
            .is_some_and(BTreeMap::is_empty)
        {
            self.waiters.connects.remove(addr);
        }
        removed
    }

    pub(crate) fn cancel_connect_waiter(&mut self, addr: &str, id: ConnectWaiterId) -> WakeBatch {
        self.failed_connects.remove(&id);
        self.waiters.cut_connects.remove(&id);
        let removed = self.remove_connect_waiter(addr, id);
        let mut wakes = WakeBatch::default();
        if removed {
            self.wake_first_connect_if_room(addr, &mut wakes);
        }
        wakes
    }

    pub(crate) fn poll_accept(
        &mut self,
        addr: &str,
        id: AcceptWaiterId,
        waker: Waker,
    ) -> SimulationResult<Option<ConnectionId>> {
        if let Some(error) = self.failed_accepts.remove(&id) {
            return Err(error);
        }
        if let Some(reservation) = self.accept_reservations.get(&id) {
            return Ok(Some(reservation.connection_id));
        }
        if let Some(connection_id) = self.pending_connection(addr) {
            let Some(listener_id) = self.state.bound.get(addr).map(|bound| bound.id) else {
                return Err(SimulationError::InvalidState(
                    "reserved connection has no listener".to_string(),
                ));
            };
            self.accept_reservations.insert(
                id,
                AcceptReservation {
                    addr: addr.to_string(),
                    listener_id,
                    connection_id,
                    waker,
                },
            );
            return Ok(Some(connection_id));
        }
        let waiters = self.waiters.accepts.entry(addr.to_string()).or_default();
        if !waiters
            .get(&id)
            .is_some_and(|registered| registered.will_wake(&waker))
        {
            waiters.insert(id, waker);
        }
        Ok(None)
    }

    /// Release a backlog slot only when the delayed accept actually returns.
    pub(crate) fn complete_accept(&mut self, id: AcceptWaiterId) -> WakeBatch {
        let mut wakes = WakeBatch::default();
        if let Some(reservation) = self.accept_reservations.remove(&id) {
            self.accept_ready_at.remove(&reservation.connection_id);
            self.wake_first_connect_if_room(&reservation.addr, &mut wakes);
        }
        wakes
    }

    /// How long the connection still has to wait before an accept may
    /// return it: its queue-time ready instant minus `now`, never a fresh
    /// latency. Zero once the instant has passed.
    pub(crate) fn accept_remaining(&self, id: ConnectionId, now: Duration) -> Duration {
        self.accept_ready_at
            .get(&id)
            .map_or(Duration::ZERO, |ready_at| ready_at.saturating_sub(now))
    }

    pub(crate) fn refresh_accept_reservation_waker(&mut self, id: AcceptWaiterId, waker: Waker) {
        if let Some(reservation) = self.accept_reservations.get_mut(&id)
            && !reservation.waker.will_wake(&waker)
        {
            reservation.waker = waker;
        }
    }

    pub(crate) fn cancel_accept(&mut self, addr: &str, id: AcceptWaiterId) -> WakeBatch {
        self.failed_accepts.remove(&id);
        if let Some(waiters) = self.waiters.accepts.get_mut(addr) {
            waiters.remove(&id);
            if waiters.is_empty() {
                self.waiters.accepts.remove(addr);
            }
        }
        if let Some(reservation) = self.accept_reservations.remove(&id) {
            if self
                .state
                .bound
                .get(&reservation.addr)
                .is_some_and(|bound| bound.id == reservation.listener_id)
                && !self.is_closed(reservation.connection_id)
            {
                return self
                    .return_pending_connection(&reservation.addr, reservation.connection_id);
            }
            self.accept_ready_at.remove(&reservation.connection_id);
            let mut wakes = self.close_aborted(reservation.connection_id);
            self.wake_first_connect_if_room(&reservation.addr, &mut wakes);
            return wakes;
        }
        WakeBatch::default()
    }

    /// Publish an arriving connection only if the listener has room and no
    /// earlier blocked connect is waiting. Direct low-level callers cannot
    /// bypass the same capacity/FIFO rule used by `connect()`.
    #[cfg(test)]
    pub(crate) fn store_pending(
        &mut self,
        addr: &str,
        connection_id: ConnectionId,
        now: Duration,
    ) -> Option<WakeBatch> {
        let listener_id = self.state.bound.get(addr)?.id;
        if !self.has_backlog_room(addr) || self.waiters.connects.contains_key(addr) {
            return None;
        }
        Some(self.publish_pending(addr, listener_id, connection_id, now))
    }

    /// Enter `connection_id` into the listener's backlog, stamping the
    /// instant it becomes acceptable. This is the one accept-latency draw a
    /// connection ever gets, however many accept futures later reserve and
    /// drop it.
    fn publish_pending(
        &mut self,
        addr: &str,
        listener_id: ListenerId,
        connection_id: ConnectionId,
        now: Duration,
    ) -> WakeBatch {
        if let Some(server) = self.state.connections.get_mut(&connection_id) {
            server.flags.set_in_handshake(false);
        }
        let delay = crate::network::sample_latency(&self.state.config.accept_latency);
        self.accept_ready_at
            .insert(connection_id, now.saturating_add(delay));
        if let Some((waiter_id, waker)) = self.take_next_accept(addr) {
            self.accept_reservations.insert(
                waiter_id,
                AcceptReservation {
                    addr: addr.to_string(),
                    listener_id,
                    connection_id,
                    waker: waker.clone(),
                },
            );
            let mut wakes = WakeBatch::default();
            wakes.extend([waker]);
            return wakes;
        }
        self.state
            .pending_connections
            .entry(addr.to_string())
            .or_default()
            .push_back(connection_id);
        WakeBatch::default()
    }

    fn backlog_occupancy(&self, addr: &str) -> usize {
        let queued = self
            .state
            .pending_connections
            .get(addr)
            .map_or(0, VecDeque::len);
        let reserved = self
            .accept_reservations
            .values()
            .filter(|reservation| reservation.addr == addr)
            .count();
        queued + reserved
    }

    fn has_backlog_room(&self, addr: &str) -> bool {
        self.backlog_occupancy(addr) < self.state.config.accept_backlog_capacity
    }

    fn wake_first_connect_if_room(&self, addr: &str, wakes: &mut WakeBatch) {
        if self.is_bound(addr)
            && self.has_backlog_room(addr)
            && let Some(waiter) = self
                .waiters
                .connects
                .get(addr)
                .and_then(|waiters| waiters.values().next())
        {
            wakes.extend([waiter.waker.clone()]);
        }
    }

    pub(crate) fn pending_connection(&mut self, addr: &str) -> Option<ConnectionId> {
        let queue = self.state.pending_connections.get_mut(addr)?;
        let result = queue.pop_front();
        let empty = queue.is_empty();
        if empty {
            self.state.pending_connections.remove(addr);
        }
        result
    }

    fn return_pending_connection(&mut self, addr: &str, connection_id: ConnectionId) -> WakeBatch {
        let Some(listener_id) = self.state.bound.get(addr).map(|bound| bound.id) else {
            return self.close_aborted(connection_id);
        };
        if let Some((waiter_id, waker)) = self.take_next_accept(addr) {
            self.accept_reservations.insert(
                waiter_id,
                AcceptReservation {
                    addr: addr.to_string(),
                    listener_id,
                    connection_id,
                    waker: waker.clone(),
                },
            );
            let mut wakes = WakeBatch::default();
            wakes.extend([waker]);
            return wakes;
        }
        self.state
            .pending_connections
            .entry(addr.to_string())
            .or_default()
            .push_front(connection_id);
        WakeBatch::default()
    }

    fn take_next_accept(&mut self, addr: &str) -> Option<(AcceptWaiterId, Waker)> {
        let waiters = self.waiters.accepts.get_mut(addr)?;
        let id = *waiters.keys().next()?;
        let waker = waiters.remove(&id);
        if waiters.is_empty() {
            self.waiters.accepts.remove(addr);
        }
        waker.map(|waker| (id, waker))
    }

    pub(crate) fn peer_address(&self, id: ConnectionId) -> Option<String> {
        self.state
            .connections
            .get(&id)
            .map(|c| c.peer_address.clone())
    }

    /// Per-step network work done before the popped event is handled: start
    /// the random partition, the random interface clog and the idle drop
    /// whose arrival time has passed.
    ///
    /// All are Poisson processes in simulated time, so the work here draws
    /// randomness only at an arrival, never per event. Clog expiry is not
    /// swept here: `clog_write` and `clog_read` each schedule their own
    /// `ClogClear` / `ReadClogClear` at the deadline, and that event alone
    /// clears the clog and wakes its waiter, for both directions alike.
    pub(crate) fn before_event(&mut self, now: Duration) -> NetworkActions {
        let mut actions = self.randomly_trigger_partitions(now);
        actions.extend(self.randomly_trigger_clogs(now));
        actions.extend(self.randomly_drop_idle_connection(now));
        actions
    }

    pub(crate) fn handle_event(
        &mut self,
        event: NetworkEvent,
        now: Duration,
    ) -> (NetworkActions, WakeBatch) {
        let mut actions = NetworkActions::default();
        let mut wakes = WakeBatch::default();
        match event {
            NetworkEvent::Maintenance => {}
            NetworkEvent::OperationReady { operation_id } => {
                self.completed_operations.insert(operation_id);
                wakes.push(self.operation_waiters.take(&operation_id));
            }
            NetworkEvent::ClogClear {
                connection_id,
                expected_deadline,
            } => {
                if self
                    .state
                    .connection_clogs
                    .get(&connection_id)
                    .is_some_and(|state| {
                        state.expires_at == expected_deadline && now >= expected_deadline
                    })
                {
                    self.state.connection_clogs.remove(&connection_id);
                    Self::take_waiter(&mut self.waiters.write_clogs, connection_id, &mut wakes);
                }
            }
            NetworkEvent::ReadClogClear {
                connection_id,
                expected_deadline,
            } => {
                if self
                    .state
                    .read_clogs
                    .get(&connection_id)
                    .is_some_and(|state| {
                        state.expires_at == expected_deadline && now >= expected_deadline
                    })
                {
                    self.state.read_clogs.remove(&connection_id);
                    Self::take_waiter(&mut self.waiters.read_clogs, connection_id, &mut wakes);
                }
            }
            NetworkEvent::PartitionRestore { expected_deadline } => {
                self.state.ip_partitions.retain(|_, state| {
                    state.expires_at != expected_deadline || now < expected_deadline
                });
                self.resume_after_heal(now, &mut actions);
            }
            NetworkEvent::SendPartitionClear { expected_deadline } => {
                self.state.send_partitions.retain(|_, deadline| {
                    *deadline != expected_deadline || now < expected_deadline
                });
                self.resume_after_heal(now, &mut actions);
            }
            NetworkEvent::RecvPartitionClear { expected_deadline } => {
                self.state.recv_partitions.retain(|_, deadline| {
                    *deadline != expected_deadline || now < expected_deadline
                });
                self.resume_after_heal(now, &mut actions);
            }
            NetworkEvent::ConnectsReleased => {
                let held = std::mem::take(&mut self.waiters.cut_connects);
                for (id, (connection_id, waker)) in held {
                    if self.is_handshake_cut(connection_id, now) {
                        let held = (connection_id, waker);
                        self.waiters.cut_connects.insert(id, held);
                    } else {
                        wakes.push(Some(waker));
                    }
                }
            }
            NetworkEvent::Delivery { connection_id, seq } => {
                self.handle_delivery(connection_id, seq, now, &mut actions, &mut wakes);
                wakes.append(self.reap_if_finished(connection_id));
            }
            NetworkEvent::ProcessSendBuffer { connection_id } => {
                self.handle_process_send_buffer(connection_id, now, &mut actions, &mut wakes);
                wakes.append(self.reap_if_finished(connection_id));
            }
            NetworkEvent::DatagramArrival { datagram_id } => {
                self.handle_datagram_arrival(datagram_id, now, &mut actions, &mut wakes);
            }
            NetworkEvent::DatagramClogClear {
                ip,
                expected_deadline,
            } => {
                self.handle_datagram_clog_clear(ip, expected_deadline, now, &mut wakes);
            }
            NetworkEvent::UnixConnection { socket } => {
                self.handle_unix_connection(socket, &mut wakes);
            }
            NetworkEvent::UnixDelivery { stream_id } => {
                self.handle_unix_delivery(stream_id, &mut wakes);
            }
        }
        (actions, wakes)
    }

    pub(super) fn take_waiter(
        registered: &mut WakerRegistry<ConnectionId>,
        id: ConnectionId,
        wakes: &mut WakeBatch,
    ) {
        wakes.push(registered.take(&id));
    }

    pub(crate) fn shutdown_waiters(&mut self) -> WakeBatch {
        let mut wakes = WakeBatch::default();
        self.is_shut_down = true;
        let cut = std::mem::take(&mut self.waiters.cut_connects);
        wakes.extend(cut.into_values().map(|(_, waker)| waker));
        for waiters in std::mem::take(&mut self.waiters.accepts).into_values() {
            for (id, waker) in waiters {
                self.failed_accepts
                    .insert(id, SimulationError::SimulationShutdown);
                wakes.extend([waker]);
            }
        }
        for (id, reservation) in std::mem::take(&mut self.accept_reservations) {
            self.failed_accepts
                .insert(id, SimulationError::SimulationShutdown);
            wakes.extend([reservation.waker]);
        }
        for waiters in std::mem::take(&mut self.waiters.connects).into_values() {
            for (id, waiter) in waiters {
                self.failed_connects.insert(id);
                wakes.extend([waiter.waker]);
            }
        }
        self.state.pending_connections.clear();
        self.accept_ready_at.clear();
        // The world is over: every listener is dead, and a listener bound
        // after the shutdown must not collide with a leftover of it.
        self.state.bound.clear();
        let connections = self.state.connections.keys().copied().collect::<Vec<_>>();
        for connection in connections {
            wakes.append(self.close_aborted(connection));
        }
        wakes.append(self.close_all_udp());
        wakes.append(self.close_all_unix());
        wakes.extend(self.waiters.reads.drain().map(|(_, waker)| waker));
        for waiters in [
            &mut self.waiters.write_clogs,
            &mut self.waiters.read_clogs,
            &mut self.waiters.send_buffers,
        ] {
            wakes.extend(waiters.drain().map(|(_, waker)| waker));
        }
        for operation in std::mem::take(&mut self.completed_operations) {
            self.failed_operations.insert(operation);
        }
        for (operation, waker) in self.operation_waiters.drain() {
            self.failed_operations.insert(operation);
            wakes.extend([waker]);
        }
        wakes
    }

    pub(crate) fn allocate_operation(&mut self) -> Option<NetworkOperationId> {
        let id = NetworkOperationId(self.next_operation_id);
        self.next_operation_id = self.next_operation_id.checked_add(1)?;
        Some(id)
    }

    pub(crate) fn poll_operation(
        &mut self,
        id: NetworkOperationId,
        waker: &Waker,
    ) -> SimulationResult<bool> {
        if self.failed_operations.remove(&id) {
            self.operation_waiters.take(&id);
            return Err(SimulationError::SimulationShutdown);
        }
        if self.completed_operations.remove(&id) {
            self.operation_waiters.take(&id);
            Ok(true)
        } else {
            self.operation_waiters.register(id, waker);
            Ok(false)
        }
    }

    pub(crate) fn cancel_operation(&mut self, id: NetworkOperationId) {
        self.completed_operations.remove(&id);
        self.failed_operations.remove(&id);
        self.operation_waiters.take(&id);
    }

    pub(crate) fn fail_operation(&mut self, id: NetworkOperationId) {
        self.completed_operations.remove(&id);
        self.failed_operations.insert(id);
    }

    pub(super) fn connection(&self, id: ConnectionId) -> Option<&ConnectionState> {
        self.state.connections.get(&id)
    }

    pub(super) fn paired(&self, id: ConnectionId) -> Option<ConnectionId> {
        self.connection(id).and_then(|c| c.paired_connection)
    }

    // Control/query methods are kept on the engine so `SimWorld` remains a lock wrapper.
    pub(crate) fn is_closed(&self, id: ConnectionId) -> bool {
        self.connection(id).is_some_and(|c| c.flags.is_closed())
    }

    pub(crate) fn close_reason(&self, id: ConnectionId) -> CloseReason {
        self.connection(id)
            .map_or(CloseReason::None, |c| c.close_reason)
    }

    pub(crate) fn is_send_closed(&self, id: ConnectionId) -> bool {
        self.connection(id)
            .is_some_and(|c| c.flags.send_closed() || c.flags.is_closed())
    }

    pub(crate) fn is_recv_closed(&self, id: ConnectionId) -> bool {
        self.connection(id)
            .is_some_and(|c| c.flags.recv_closed() || c.flags.is_closed())
    }

    pub(crate) fn remote_fin_received(&self, id: ConnectionId) -> bool {
        self.connection(id)
            .is_some_and(|c| c.flags.remote_fin_received())
    }

    pub(crate) fn send_window_bytes(&self, id: ConnectionId) -> usize {
        self.connection(id).map_or(0, |c| c.window.capacity())
    }

    pub(crate) fn outstanding_send_bytes(&self, id: ConnectionId) -> usize {
        self.connection(id).map_or(0, |c| c.window.outstanding())
    }

    pub(crate) fn available_send_bytes(&self, id: ConnectionId) -> usize {
        self.connection(id).map_or(0, |c| c.window.available())
    }

    /// Whether a writer parked on `id`'s window would wake now
    /// ([`SendWindow::wakes_writer`]).
    pub(crate) fn has_send_room(&self, id: ConnectionId) -> bool {
        self.connection(id).is_some_and(|c| c.window.wakes_writer())
    }

    pub(crate) fn queued_send_bytes(&self, id: ConnectionId) -> usize {
        self.connection(id).map_or(0, ConnectionState::queued_bytes)
    }

    pub(crate) fn in_flight_bytes(&self, id: ConnectionId) -> usize {
        self.connection(id)
            .map_or(0, ConnectionState::in_flight_bytes)
    }

    pub(crate) fn unread_bytes(&self, id: ConnectionId) -> usize {
        self.connection(id).map_or(0, |c| c.receive_buffer.len())
    }

    pub(crate) fn is_in_flight_held(&self, id: ConnectionId) -> bool {
        self.connection(id)
            .is_some_and(|c| c.in_flight_held_since.is_some())
    }

    pub(crate) fn register_send_buffer(&mut self, id: ConnectionId, waker: &Waker) -> bool {
        if self
            .connection(id)
            .is_none_or(|connection| connection.flags.is_closed() || connection.flags.send_closed())
        {
            return false;
        }
        self.waiters.send_buffers.register(id, waker);
        true
    }

    /// Set the network slowness of `ip` (1 is healthy).
    pub(crate) fn set_slow_factor(&mut self, ip: IpAddr, factor: u32) {
        if factor <= 1 {
            self.state.slow_factors.remove(&ip);
        } else {
            self.state.slow_factors.insert(ip, factor);
        }
    }

    /// The network slowness of `ip` (1 is healthy).
    pub(crate) fn slow_factor(&self, ip: IpAddr) -> u32 {
        self.state.slow_factor(ip)
    }

    /// The machines with a network slowness on record.
    pub(crate) fn slow_ips(&self) -> impl Iterator<Item = IpAddr> + '_ {
        self.state.slow_factors.keys().copied()
    }

    /// Forget every network slowness.
    pub(crate) fn clear_slow_factors(&mut self) {
        self.state.slow_factors.clear();
    }

    pub(crate) fn pair_latency(&self, src: IpAddr, dst: IpAddr) -> Option<Duration> {
        self.state.pair_latencies.get(&(src, dst)).copied()
    }

    pub(crate) fn connection_base_latency(&mut self, id: ConnectionId) -> Duration {
        self.connection(id)
            .and_then(|c| Some((c.local_ip?, c.remote_ip?)))
            .map_or(Duration::ZERO, |(local, remote)| {
                self.pair_base_latency(local, remote)
            })
    }

    /// The window of a new stream that sends from `local` to `remote`: the
    /// configured one, or one sized for the link as `Sim2Conn::connect` does
    /// (`sim2.actor.cpp:355`). An end with no address has no link to size for.
    fn stream_window(&mut self, local: Option<IpAddr>, remote: Option<IpAddr>) -> usize {
        let link = local.zip(remote);
        // The first stream of a pair fixes the link, also under a fixed window.
        let latency = link.map_or(Duration::ZERO, |(local, remote)| {
            self.pair_base_latency(local, remote)
        });
        let slow = link.is_some_and(|pair| self.state.slow_links.contains(&pair));
        self.state.config.tcp_send_window_bytes.unwrap_or_else(|| {
            if slow {
                SLOW_LINK_WINDOW_BYTES
            } else {
                sample_window(latency)
            }
        })
    }

    /// The fixed extra latency of the link from `local` to `remote`, sampled
    /// at first contact.
    pub(super) fn pair_base_latency(&mut self, local: IpAddr, remote: IpAddr) -> Duration {
        // A pair samples its fixed extra latency once and keeps it for the rest
        // of the run. Checking the cache *before* the configuration means
        // recovery mode (which zeroes `max_pair_latency`) stops new pairs from
        // degrading without healing a link that is already slow.
        if let Some(latency) = self.pair_latency(local, remote) {
            return latency;
        }
        let range = self.state.config.chaos.max_pair_latency.clone();
        let link = self.state.config.link_latency.clone();
        if range.end.is_zero() && link.is_none() {
            return Duration::ZERO;
        }
        let mut latency = Duration::ZERO;
        if !range.end.is_zero() {
            latency = crate::network::sample_duration(&range);
            if sim_random_bool(self.state.config.chaos.slow_link_probability) {
                crate::assert_reachable!("network: a link is slow for the whole run");
                self.state.slow_links.insert((local, remote));
            }
        }
        if let Some(link) = &link {
            latency = latency.saturating_add(self.sample_link_latency(link, local, remote));
        }
        *self
            .state
            .pair_latencies
            .entry((local, remote))
            .or_insert(latency)
    }

    /// The time a connect of `id` takes, `delay` the sample of the connect
    /// latency: its SYN crosses the link and the answer comes back,
    /// both at the pace of the slower end.
    pub(crate) fn connect_delay(&self, id: ConnectionId, delay: Duration) -> Duration {
        let (there, slowness) = self.link_quality(id);
        let back = self
            .paired(id)
            .map_or(Duration::ZERO, |peer| self.link_quality(peer).0);
        delay
            .saturating_add(there)
            .saturating_add(back)
            .saturating_mul(slowness)
    }

    fn sample_link_latency(
        &self,
        config: &LinkLatencyConfig,
        local: IpAddr,
        remote: IpAddr,
    ) -> Duration {
        let Some(class) = self
            .localities
            .get(&local)
            .zip(self.localities.get(&remote))
            .map(|(a, b)| a.link_class(b))
        else {
            return Duration::ZERO;
        };
        crate::network::sample_latency(config.distribution_for(class))
    }

    /// Shut down the send direction only — `shutdown(SHUT_WR)`.
    ///
    /// The FIN goes on the wire behind every byte still queued or in flight
    /// and further writes fail with `BrokenPipe`; the receive direction is
    /// untouched, so what the peer sends after seeing EOF (the reply of an
    /// EOF-delimited request/response protocol) still lands and is still
    /// readable. Nothing is discarded. Returns without effect once the send
    /// side is already shut or the connection closed.
    pub(crate) fn shutdown_send(
        &mut self,
        id: ConnectionId,
        now: Duration,
    ) -> (NetworkActions, WakeBatch) {
        let mut actions = NetworkActions::default();
        let mut wakes = WakeBatch::default();
        let Some((send_closed, is_closed, send_in_progress, queue_empty)) = self.close_snapshot(id)
        else {
            return (actions, wakes);
        };
        if send_closed || is_closed {
            return (actions, wakes);
        }
        if let Some(c) = self.state.connections.get_mut(&id) {
            c.flags.set_send_closed(true);
            c.flags.set_fin_queued(true);
            if send_in_progress || !queue_empty {
                c.flags.set_graceful_close_pending(true);
            }
        }
        // A writer parked on the window or on a clog must wake to the shut
        // send side.
        Self::take_waiter(&mut self.waiters.send_buffers, id, &mut wakes);
        Self::take_waiter(&mut self.waiters.write_clogs, id, &mut wakes);
        if !send_in_progress && queue_empty {
            self.put_fin_in_flight(id, now, &mut actions);
        }
        (actions, wakes)
    }

    /// `(send_closed, is_closed, send_in_progress, send queue empty)`, or
    /// `None` for an unknown connection.
    fn close_snapshot(&self, id: ConnectionId) -> Option<(bool, bool, bool, bool)> {
        self.state.connections.get(&id).map(|c| {
            (
                c.flags.send_closed(),
                c.flags.is_closed(),
                c.flags.send_in_progress(),
                c.send_buffer.is_empty(),
            )
        })
    }

    /// The application closed `id`. A drained socket sends its FIN behind the
    /// queued bytes. A socket with unread bytes loses acknowledged data, so
    /// it is reset instead, as in a kernel.
    pub(crate) fn close(&mut self, id: ConnectionId, now: Duration) -> (NetworkActions, WakeBatch) {
        let mut actions = NetworkActions::default();
        let mut wakes = WakeBatch::default();
        let Some((send_closed, is_closed, send_in_progress, queue_empty)) = self.close_snapshot(id)
        else {
            return (actions, wakes);
        };
        if is_closed {
            return (actions, wakes);
        }
        // A send side that a random close cut has no FIN, and the bytes it
        // discarded are lost: a FIN now would let the peer take a cut stream
        // as complete, so this close is a reset too.
        let fin_sent = self.connection(id).is_some_and(|c| c.flags.fin_queued());
        let peer_reset = self.connection(id).is_some_and(|c| c.flags.peer_reset());
        let cut = send_closed && !fin_sent && !peer_reset;
        if cut {
            crate::assert_reachable!("network: a close after a send-side cut sends an RST");
        }
        if cut || peer_reset || self.has_readable_data(id) {
            return self.abort_endpoint(id, now);
        }
        // A send side already shut by `shutdown_send` has its FIN on the
        // wire or pending behind the queue; the close adds the receive half
        // and must not send a second FIN.
        if let Some(c) = self.state.connections.get_mut(&id) {
            c.flags.set_is_closed(true);
            c.flags.set_send_closed(true);
            c.close_reason = CloseReason::Graceful;
            c.flags.set_fin_queued(true);
            if !fin_sent && (send_in_progress || !queue_empty) {
                c.flags.set_graceful_close_pending(true);
            }
        }
        wakes.push(self.waiters.reads.take(&id));
        // The FIN goes on the wire behind whatever is already in flight; it
        // can never overtake the stream's last bytes.
        if !fin_sent && !send_in_progress && queue_empty {
            self.put_fin_in_flight(id, now, &mut actions);
        }
        (actions, wakes)
    }

    pub(crate) fn close_aborted(&mut self, id: ConnectionId) -> WakeBatch {
        let paired = self.paired(id);
        let mut wakes = self.evict_aborted_from_backlogs(id, paired);
        for current in [Some(id), paired].into_iter().flatten() {
            if let Some(c) = self.state.connections.get_mut(&current) {
                c.flags.set_is_closed(true);
                c.flags.set_send_closed(true);
                c.flags.set_recv_closed(true);
                c.flags.set_send_in_progress(false);
                c.flags.set_send_stalled(false);
                c.flags.set_graceful_close_pending(false);
                c.close_reason = CloseReason::Aborted;
            }
            // An RST resets both directions: the queue, the flight and the
            // unread bytes are gone, and every writer parked on the window
            // wakes to the error.
            self.discard_send_queue(current);
            self.discard_in_flight(current);
        }
        for current in [Some(id), paired].into_iter().flatten() {
            self.discard_receive_buffer(current, &mut wakes);
        }
        for current in [Some(id), paired].into_iter().flatten() {
            wakes.push(self.waiters.reads.take(&current));
            Self::take_waiter(&mut self.waiters.write_clogs, current, &mut wakes);
            Self::take_waiter(&mut self.waiters.read_clogs, current, &mut wakes);
            Self::take_waiter(&mut self.waiters.send_buffers, current, &mut wakes);
        }
        wakes
    }

    /// An RST reached `id`: this endpoint alone is reset. Its queue, its
    /// flight and its unread bytes are gone, and every task parked on it
    /// wakes to the error. The peer that sent the RST closed already.
    pub(super) fn reset_endpoint(&mut self, id: ConnectionId) -> WakeBatch {
        let mut wakes = WakeBatch::default();
        let Some(c) = self.state.connections.get_mut(&id) else {
            return wakes;
        };
        c.flags.set_is_closed(true);
        c.flags.set_send_closed(true);
        c.flags.set_recv_closed(true);
        c.flags.set_send_in_progress(false);
        c.flags.set_send_stalled(false);
        c.flags.set_graceful_close_pending(false);
        c.close_reason = CloseReason::Aborted;
        self.discard_send_queue(id);
        self.discard_in_flight(id);
        self.discard_receive_buffer(id, &mut wakes);
        self.wake_all_waiters(id, &mut wakes);
        wakes
    }

    /// An RST reached `id` behind its peer's FIN. The stream towards `id` is
    /// complete, so the reader keeps its unread bytes and the EOF behind
    /// them. Only the send side is gone, and a write fails with
    /// `BrokenPipe`, as Linux answers a reset in `CLOSE_WAIT`.
    pub(super) fn shut_send_after_fin(&mut self, id: ConnectionId, wakes: &mut WakeBatch) {
        let Some(c) = self.state.connections.get_mut(&id) else {
            return;
        };
        c.flags.set_peer_reset(true);
        c.flags.set_send_closed(true);
        c.flags.set_send_in_progress(false);
        c.flags.set_send_stalled(false);
        c.flags.set_graceful_close_pending(false);
        self.discard_send_queue(id);
        self.discard_in_flight(id);
        self.wake_all_waiters(id, wakes);
    }

    fn wake_all_waiters(&mut self, id: ConnectionId, wakes: &mut WakeBatch) {
        wakes.push(self.waiters.reads.take(&id));
        Self::take_waiter(&mut self.waiters.write_clogs, id, wakes);
        Self::take_waiter(&mut self.waiters.read_clogs, id, wakes);
        Self::take_waiter(&mut self.waiters.send_buffers, id, wakes);
    }

    /// The process on `ip` died. Each endpoint it owned closes on its own
    /// side; its peers learn of the death through the network, never at the
    /// same instant:
    ///
    /// - the bytes it had on the wire still land, so the last reply that it
    ///   wrote before it died can still arrive;
    /// - what it had queued but not sent, and what it had received but not
    ///   read, is gone, except on an endpoint the application had closed
    ///   already: under [`DeathNotice::Reset`] the host's kernel still owns
    ///   that one, and its queued bytes and FIN still go out;
    /// - [`DeathNotice::Reset`] puts an RST on the wire behind those bytes,
    ///   which honors the link latency and partitions;
    ///   [`DeathNotice::Silent`] sends nothing, and the endpoint answers the
    ///   first data or FIN that reaches it with an RST.
    ///
    /// A connection whose server endpoint no application accepted yet is
    /// reset at once on both sides, as before: it lives only in a listener
    /// backlog, and a backlog must never hold a dead endpoint. A connect that
    /// did not reach the listener of a dead server is not touched: the server
    /// has no socket for it.
    pub(crate) fn kill_endpoints_for_ip(
        &mut self,
        ip: IpAddr,
        notice: DeathNotice,
        now: Duration,
    ) -> (NetworkActions, WakeBatch) {
        let mut actions = NetworkActions::default();
        let mut wakes = WakeBatch::default();
        let owned = self
            .state
            .connections
            .iter()
            .filter_map(|(id, c)| (c.local_ip == Some(ip)).then_some(*id))
            .collect::<Vec<_>>();
        for id in owned {
            // The host has no socket for a connect that did not arrive. At its
            // arrival, whoever listens there then answers it.
            if self.is_in_handshake(id) {
                continue;
            }
            if self.is_unaccepted(id)
                || self.paired(id).is_some_and(|peer| self.is_unaccepted(peer))
            {
                wakes.append(self.close_aborted(id));
                continue;
            }
            let Some(c) = self.state.connections.get(&id) else {
                continue;
            };
            if c.close_reason == CloseReason::Aborted {
                continue;
            }
            // A side that the application closed belongs to the kernel now:
            // a host that lives on still sends its queued bytes and the FIN
            // (or RST) behind them, so the death changes nothing on it.
            if notice == DeathNotice::Reset && c.flags.is_closed() {
                continue;
            }
            self.close_endpoint_locally(id, &mut wakes);
            match notice {
                DeathNotice::Reset => self.put_rst_in_flight(id, now, &mut actions),
                DeathNotice::Silent => {
                    if let Some(c) = self.state.connections.get_mut(&id) {
                        c.flags.set_reset_on_arrival(true);
                    }
                }
            }
        }
        (actions, wakes)
    }

    /// Close `id` on its own side with RST semantics: what it queued and
    /// what it received but never read are gone, and every task parked on
    /// it wakes to the error. Bytes it already put on the wire stay there
    /// and still land. Its peer is untouched: it learns of the close only
    /// through the network.
    pub(super) fn close_endpoint_locally(&mut self, id: ConnectionId, wakes: &mut WakeBatch) {
        let Some(c) = self.state.connections.get_mut(&id) else {
            return;
        };
        c.flags.set_is_closed(true);
        c.flags.set_send_closed(true);
        c.flags.set_recv_closed(true);
        c.flags.set_send_in_progress(false);
        c.flags.set_send_stalled(false);
        c.flags.set_graceful_close_pending(false);
        c.close_reason = CloseReason::Aborted;
        self.discard_send_queue(id);
        self.discard_receive_buffer(id, wakes);
        self.wake_all_waiters(id, wakes);
    }

    /// The application aborted `id` (`SO_LINGER` 0, or a drop with unread
    /// bytes): this side is reset now, and an RST goes on the wire to the
    /// peer behind the bytes already in flight. The RST takes the link
    /// latency and a partition holds it, as the RST of a dead process does,
    /// so a peer never learns of the abort at the same instant or across a
    /// cut.
    ///
    /// A connection that no application accepted yet is reset at once on
    /// both sides: it lives only in a listener backlog, and a backlog must
    /// never hold a dead endpoint.
    pub(crate) fn abort_endpoint(
        &mut self,
        id: ConnectionId,
        now: Duration,
    ) -> (NetworkActions, WakeBatch) {
        let mut actions = NetworkActions::default();
        if self.is_unaccepted(id) || self.paired(id).is_some_and(|peer| self.is_unaccepted(peer)) {
            return (actions, self.close_aborted(id));
        }
        let mut wakes = WakeBatch::default();
        if self
            .connection(id)
            .is_none_or(|c| c.close_reason == CloseReason::Aborted)
        {
            return (actions, wakes);
        }
        self.close_endpoint_locally(id, &mut wakes);
        self.put_rst_in_flight(id, now, &mut actions);
        (actions, wakes)
    }

    /// Whether `id` is the server end of a connect that no listener has yet.
    fn is_in_handshake(&self, id: ConnectionId) -> bool {
        self.connection(id)
            .is_some_and(|end| end.flags.in_handshake())
    }

    /// Whether `id` still waits in a handshake, a listener backlog or an accept
    /// reservation: no application holds it yet.
    fn is_unaccepted(&self, id: ConnectionId) -> bool {
        self.is_in_handshake(id)
            || self
                .state
                .pending_connections
                .values()
                .any(|queue| queue.contains(&id))
            || self
                .accept_reservations
                .values()
                .any(|reservation| reservation.connection_id == id)
    }

    /// A reset destroys unaccepted endpoints as well as their stream buffers.
    /// Remove them before waking parked connects, so an aborted endpoint never
    /// holds a backlog slot until a later accept happens to poll.
    fn evict_aborted_from_backlogs(
        &mut self,
        id: ConnectionId,
        paired: Option<ConnectionId>,
    ) -> WakeBatch {
        let mut affected = BTreeSet::new();
        for (addr, queue) in &mut self.state.pending_connections {
            let old_len = queue.len();
            queue.retain(|queued| *queued != id && Some(*queued) != paired);
            if queue.len() != old_len {
                affected.insert(addr.clone());
            }
        }
        self.state
            .pending_connections
            .retain(|_, queue| !queue.is_empty());
        let reserved_ids: Vec<AcceptWaiterId> = self
            .accept_reservations
            .iter()
            .filter_map(|(waiter_id, reservation)| {
                (reservation.connection_id == id || Some(reservation.connection_id) == paired)
                    .then_some(*waiter_id)
            })
            .collect();
        let mut wakes = WakeBatch::default();
        for waiter_id in reserved_ids {
            if let Some(reservation) = self.accept_reservations.remove(&waiter_id) {
                affected.insert(reservation.addr);
                self.failed_accepts.entry(waiter_id).or_insert_with(|| {
                    SimulationError::InvalidState("pending connection aborted".to_string())
                });
                wakes.extend([reservation.waker]);
            }
        }
        for waiters in self.waiters.connects.values() {
            for waiter in waiters.values() {
                if waiter.connection_id == id || Some(waiter.connection_id) == paired {
                    wakes.extend([waiter.waker.clone()]);
                }
            }
        }
        for addr in affected {
            self.wake_first_connect_if_room(&addr, &mut wakes);
        }
        wakes
    }

    pub(crate) fn close_asymmetric(
        &mut self,
        id: ConnectionId,
        close_send: bool,
        close_recv: bool,
    ) -> WakeBatch {
        let paired = self.paired(id);
        if close_send && let Some(c) = self.state.connections.get_mut(&id) {
            c.flags.set_send_closed(true);
            // A FIN that waits behind bytes this cut loses must not go out:
            // the peer would take the stream as complete. The stream has no
            // FIN then, and its close sends an RST.
            if c.flags.graceful_close_pending() && !c.send_buffer.is_empty() {
                crate::assert_reachable!("network: a cut loses the bytes before a waiting FIN");
                c.flags.set_graceful_close_pending(false);
                c.flags.set_fin_queued(false);
            }
        }
        if close_send {
            self.discard_send_queue(id);
        }
        if close_recv && let Some(c) = paired.and_then(|peer| self.state.connections.get_mut(&peer))
        {
            c.flags.set_recv_closed(true);
        }
        let mut wakes = WakeBatch::default();
        if close_send {
            wakes.push(self.waiters.reads.take(&id));
            Self::take_waiter(&mut self.waiters.write_clogs, id, &mut wakes);
            Self::take_waiter(&mut self.waiters.send_buffers, id, &mut wakes);
        }
        if close_recv && let Some(peer) = paired {
            wakes.push(self.waiters.reads.take(&peer));
            Self::take_waiter(&mut self.waiters.read_clogs, peer, &mut wakes);
            self.discard_receive_buffer(peer, &mut wakes);
        }
        wakes
    }
}

#[cfg(test)]
mod tests {
    use super::NetworkSimulation;
    use crate::network::NetworkConfiguration;
    use std::{
        io,
        net::{IpAddr, Ipv4Addr},
    };

    #[test]
    fn port_zero_exhaustion_is_an_error_instead_of_reusing_a_live_port() {
        let mut network = NetworkSimulation::new(NetworkConfiguration::fast_local());
        let owner = IpAddr::V4(Ipv4Addr::LOCALHOST);
        for _ in 49_152..=u16::MAX {
            network
                .bind_listener("127.0.0.1:0", owner)
                .expect("a free dynamic port remains");
        }
        assert!(matches!(
            network.bind_listener("127.0.0.1:0", owner),
            Err(io::ErrorKind::AddrNotAvailable)
        ));
    }
}

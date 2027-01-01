//! Thin locked facade over the scheduler-independent network engine.

use std::{
    collections::BTreeMap,
    io,
    net::{IpAddr, SocketAddr},
    task::{Poll, Waker, ready},
    time::Duration,
};
use tracing::instrument;

use crate::{
    LocalityInfo, NetworkConfiguration, SimulationError, SimulationResult,
    network::sim::{
        AcceptWaiterId, CloseReason, ConnectWaiterId, ConnectionId, ListenerId, NetworkActions,
        NetworkDelay, NetworkEvent, NetworkOperationId, PendingPublish, UdpSocketId, UdpWaiter,
        UnixStreamId,
    },
    sim::{Event, ScheduleId, SimWorld, wakers::WakeBatch, world::SimInner},
    storage::{StorageError, sim::FileId},
};

impl SimWorld {
    /// Run one timed network transition under the world lock and apply the
    /// scheduling and fault effects it returned.
    fn network_transition(
        &self,
        transition: impl FnOnce(&mut SimInner, Duration) -> NetworkActions,
    ) {
        let mut inner = self.inner.write();
        let now = inner.scheduler_now();
        let actions = transition(&mut inner, now);
        inner.apply_network(actions);
    }

    /// [`network_transition`](Self::network_transition) for a scripted
    /// injection: the faults it records are
    /// [`scripted`](crate::SimFaultRecord::scripted).
    fn scripted_network_transition(
        &self,
        transition: impl FnOnce(&mut SimInner, Duration) -> NetworkActions,
    ) {
        let mut inner = self.inner.write();
        let now = inner.scheduler_now();
        let actions = transition(&mut inner, now);
        inner.scripting = true;
        inner.apply_network(actions);
        inner.scripting = false;
    }

    /// [`network_transition`](Self::network_transition) for a transition that
    /// also releases waiters: they are woken after the lock is released.
    fn network_transition_waking(
        &self,
        transition: impl FnOnce(&mut SimInner, Duration) -> (NetworkActions, WakeBatch),
    ) {
        let wakes = {
            let mut inner = self.inner.write();
            let now = inner.scheduler_now();
            let (actions, wakes) = transition(&mut inner, now);
            inner.apply_network(actions);
            wakes
        };
        self.release_wakes(wakes);
    }

    /// Installs process localities in the network engine.
    #[instrument(level = "debug", skip_all)]
    pub fn set_localities(&mut self, localities: BTreeMap<IpAddr, LocalityInfo>) {
        self.inner.write().network.set_localities(localities);
    }

    /// Adds a tap that is shown every delivery of stream bytes for the rest
    /// of this world's life (see [`NetworkTap`](crate::network::NetworkTap)).
    pub fn tap_network(&self, tap: crate::network::NetworkTap) {
        self.inner.write().network.add_tap(tap);
    }

    /// Borrows the network configuration.
    pub fn with_network_config<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&NetworkConfiguration) -> R,
    {
        f(self.inner.read().network.config())
    }

    /// Replaces the network configuration without discarding live connections.
    ///
    /// After [`enter_recovery_mode`](Self::enter_recovery_mode) the chaos
    /// families in `config` are stripped before it is installed, so the
    /// no-new-faults promise survives a later reconfiguration. Latency
    /// distributions and link shaping are installed as given.
    #[instrument(level = "debug", skip_all)]
    pub fn set_network_config(&mut self, mut config: NetworkConfiguration) {
        self.network_transition_waking(|inner, now| {
            if inner.recovery_mode() {
                config.disable_fault_injection();
            }
            inner.keep_clock_drift();
            inner.network.set_config(config, now)
        });
    }

    /// Bind `addr` for the process at `owner`, returning its resolved address.
    pub(crate) fn bind_listener(
        &self,
        addr: &str,
        owner: IpAddr,
    ) -> Result<(ListenerId, String), io::ErrorKind> {
        self.inner.write().network.bind_listener(addr, owner)
    }

    /// Release the address a dropped listener held.
    pub(crate) fn unbind_listener(&self, id: ListenerId) {
        let wakes = self.inner.write().network.unbind_listener(id);
        self.release_wakes(wakes);
    }

    pub(crate) fn listener_matches(&self, addr: &str, id: ListenerId) -> bool {
        self.inner.read().network.listener_matches(addr, id)
    }

    pub(crate) fn read_from_connection(
        &self,
        id: ConnectionId,
        buf: &mut [u8],
    ) -> SimulationResult<usize> {
        let (result, wakes) = self.inner.write().network.read(id, buf);
        // The bytes just read return window to the peer's writer; wake it
        // outside the lock like every other waiter.
        self.release_wakes(wakes);
        result
    }

    pub(crate) fn has_readable_data(&self, id: ConnectionId) -> bool {
        self.inner.read().network.has_readable_data(id)
    }

    pub(crate) fn buffer_send(&self, id: ConnectionId, data: Vec<u8>) -> SimulationResult<()> {
        let mut inner = self.inner.write();
        // Sending costs CPU time under the CPU model; the chunk leaves no
        // earlier than the sender's local clock after that cost.
        inner.cpu_charge_sent(data.len());
        let now = inner.scheduler_now();
        let ready_at = inner.now();
        let actions = inner.network.buffer_send(id, data, now, ready_at)?;
        inner.apply_network(actions);
        Ok(())
    }

    pub(crate) fn create_connection_pair(
        &self,
        client: &str,
        server: &str,
    ) -> (ConnectionId, ConnectionId) {
        self.inner
            .write()
            .network
            .create_connection_pair(client, server)
    }

    pub(crate) fn discard_connection_pair(&self, id: ConnectionId) {
        let wakes = self.inner.write().network.discard_connection_pair(id);
        self.release_wakes(wakes);
    }

    pub(crate) fn register_read_waker(&self, id: ConnectionId, waker: &Waker) -> bool {
        self.inner.write().network.register_read(id, waker)
    }

    pub(crate) fn allocate_accept_waiter(&self) -> SimulationResult<AcceptWaiterId> {
        self.inner
            .write()
            .network
            .allocate_accept_waiter()
            .ok_or_else(|| {
                SimulationError::InvalidState(
                    "accept waiter identifier space exhausted".to_string(),
                )
            })
    }

    pub(crate) fn poll_accept(
        &self,
        addr: &str,
        id: AcceptWaiterId,
        waker: Waker,
    ) -> SimulationResult<Option<ConnectionId>> {
        self.inner.write().network.poll_accept(addr, id, waker)
    }

    pub(crate) fn cancel_accept(&self, addr: &str, id: AcceptWaiterId) {
        let wakes = self.inner.write().network.cancel_accept(addr, id);
        self.release_wakes(wakes);
    }

    pub(crate) fn complete_accept(&self, id: AcceptWaiterId) {
        let wakes = self.inner.write().network.complete_accept(id);
        self.release_wakes(wakes);
    }

    /// The rest of `id`'s accept latency, measured from its backlog entry.
    pub(crate) fn accept_remaining(&self, id: ConnectionId) -> Duration {
        let inner = self.inner.read();
        inner.network.accept_remaining(id, inner.scheduler_now())
    }

    pub(crate) fn refresh_accept_reservation_waker(&self, id: AcceptWaiterId, waker: Waker) {
        self.inner
            .write()
            .network
            .refresh_accept_reservation_waker(id, waker);
    }

    pub(crate) fn allocate_connect_waiter(&self) -> SimulationResult<ConnectWaiterId> {
        self.inner
            .write()
            .network
            .allocate_connect_waiter()
            .ok_or_else(|| {
                SimulationError::InvalidState(
                    "connect waiter identifier space exhausted".to_string(),
                )
            })
    }

    pub(crate) fn poll_store_pending_connection(
        &self,
        addr: &str,
        connection_id: ConnectionId,
        id: ConnectWaiterId,
        context_waker: Waker,
    ) -> PendingPublish {
        let (status, wakes) = {
            let mut inner = self.inner.write();
            let now = inner.scheduler_now();
            inner
                .network
                .poll_store_pending(addr, connection_id, id, context_waker, now)
        };
        self.release_wakes(wakes);
        status
    }

    pub(crate) fn cancel_connect_waiter(&self, addr: &str, id: ConnectWaiterId) {
        let wakes = self.inner.write().network.cancel_connect_waiter(addr, id);
        self.release_wakes(wakes);
    }

    /// Publish an arriving connection to the listener on `addr`. Returns
    /// `false`, publishing nothing, when nobody is listening there.
    #[cfg(test)]
    pub(crate) fn store_pending_connection(&self, addr: &str, id: ConnectionId) -> bool {
        let wakes = {
            let mut inner = self.inner.write();
            let now = inner.scheduler_now();
            inner.network.store_pending(addr, id, now)
        };
        match wakes {
            Some(wakes) => {
                self.release_wakes(wakes);
                true
            }
            None => false,
        }
    }

    pub(crate) fn connection_peer_address(&self, id: ConnectionId) -> Option<String> {
        self.inner.read().network.peer_address(id)
    }

    pub(crate) fn network_delay(&self, delay: Duration) -> SimulationResult<NetworkDelay> {
        let mut inner = self.inner.write();
        let operation_id = inner.network.allocate_operation().ok_or_else(|| {
            SimulationError::InvalidState(
                "network operation identifier space exhausted".to_string(),
            )
        })?;
        let event = Event::Network(NetworkEvent::OperationReady { operation_id });
        // From the caller's clock: a process's poll under the CPU model
        // waits out its own CPU time first.
        let scheduled = inner
            .now()
            .checked_add(delay)
            .ok_or(crate::sim::ScheduleError::TimeOverflow)
            .and_then(|at| inner.schedule_effect_at(at, event));
        match scheduled {
            Ok(schedule_id) => {
                inner.network_schedules.insert(operation_id, schedule_id);
                Ok(NetworkDelay::new(
                    self.downgrade(),
                    operation_id,
                    schedule_id,
                ))
            }
            Err(error) => {
                inner.network.cancel_operation(operation_id);
                Err(SimulationError::InvalidState(error.to_string()))
            }
        }
    }

    pub(crate) fn poll_network_operation(
        &self,
        operation_id: NetworkOperationId,
        waker: &Waker,
    ) -> SimulationResult<bool> {
        self.inner
            .write()
            .network
            .poll_operation(operation_id, waker)
    }

    pub(crate) fn cancel_network_operation(
        &self,
        operation_id: NetworkOperationId,
        schedule_id: ScheduleId,
    ) {
        let mut inner = self.inner.write();
        inner.scheduler.cancel(schedule_id);
        inner.network_schedules.remove(&operation_id);
        inner.network.cancel_operation(operation_id);
    }

    /// Starts a write clog.
    #[instrument(level = "trace", skip(self))]
    pub fn clog_write(&self, id: ConnectionId) {
        self.network_transition(|inner, now| inner.network.clog_write(id, now));
    }

    /// Returns whether a write is clogged.
    #[must_use]
    pub fn is_write_clogged(&self, id: ConnectionId) -> bool {
        let inner = self.inner.read();
        inner.network.is_write_clogged(id, inner.scheduler_now())
    }

    pub(crate) fn register_clog_waker(&self, id: ConnectionId, waker: &Waker) -> bool {
        self.inner.write().network.register_write_clog(id, waker)
    }

    /// Starts a read clog.
    #[instrument(level = "trace", skip(self))]
    pub fn clog_read(&self, id: ConnectionId) {
        self.network_transition(|inner, now| inner.network.clog_read(id, now));
    }

    /// Returns whether a read is clogged.
    #[must_use]
    pub fn is_read_clogged(&self, id: ConnectionId) -> bool {
        let inner = self.inner.read();
        inner.network.is_read_clogged(id, inner.scheduler_now())
    }

    pub(crate) fn register_read_clog_waker(&self, id: ConnectionId, waker: &Waker) -> bool {
        self.inner.write().network.register_read_clog(id, waker)
    }

    /// The end-to-end byte window of `id`'s sending direction (see
    /// [`NetworkConfiguration::tcp_send_window_bytes`]).
    #[must_use]
    pub fn send_window_bytes(&self, id: ConnectionId) -> usize {
        self.inner.read().network.send_window_bytes(id)
    }

    /// Bytes `id` has written that its peer's application has not read yet,
    /// wherever they sit: queued locally, in flight, or unread at the peer.
    /// Never exceeds [`send_window_bytes`](Self::send_window_bytes).
    #[must_use]
    pub fn outstanding_send_bytes(&self, id: ConnectionId) -> usize {
        self.inner.read().network.outstanding_send_bytes(id)
    }

    /// Bytes a write on `id` may accept right now: the window minus what is
    /// outstanding. Zero means the next `poll_write` parks until the peer
    /// reads.
    #[must_use]
    pub fn available_send_bytes(&self, id: ConnectionId) -> usize {
        self.inner.read().network.available_send_bytes(id)
    }

    /// Bytes `id` has accepted but not yet put on the wire.
    #[must_use]
    pub fn queued_send_bytes(&self, id: ConnectionId) -> usize {
        self.inner.read().network.queued_send_bytes(id)
    }

    /// Bytes `id` has on the wire: sent, not yet in the peer's receive buffer.
    #[must_use]
    pub fn in_flight_bytes(&self, id: ConnectionId) -> usize {
        self.inner.read().network.in_flight_bytes(id)
    }

    /// Bytes delivered to `id` that its application has not read yet.
    #[must_use]
    pub fn unread_bytes(&self, id: ConnectionId) -> usize {
        self.inner.read().network.unread_bytes(id)
    }

    /// Whether a partition is currently freezing what `id` has in flight.
    #[must_use]
    pub fn is_in_flight_held(&self, id: ConnectionId) -> bool {
        self.inner.read().network.is_in_flight_held(id)
    }

    /// Whether the window of `id` is free enough to wake a writer parked on it.
    pub(crate) fn has_send_room(&self, id: ConnectionId) -> bool {
        self.inner.read().network.has_send_room(id)
    }

    pub(crate) fn register_send_buffer_waker(&self, id: ConnectionId, waker: &Waker) -> bool {
        self.inner.write().network.register_send_buffer(id, waker)
    }

    /// Returns fixed latency for a directed IP pair.
    #[must_use]
    pub fn pair_latency(&self, src: IpAddr, dst: IpAddr) -> Option<Duration> {
        self.inner.read().network.pair_latency(src, dst)
    }

    /// Returns or samples the base latency for a connection.
    #[must_use]
    pub fn connection_base_latency(&self, id: ConnectionId) -> Duration {
        self.inner.write().network.connection_base_latency(id)
    }

    pub(crate) fn connect_delay(&self, id: ConnectionId, delay: Duration) -> Duration {
        self.inner.read().network.connect_delay(id, delay)
    }

    /// Returns whether a connection is closed.
    #[must_use]
    pub fn is_connection_closed(&self, id: ConnectionId) -> bool {
        self.inner.read().network.is_closed(id)
    }

    /// Returns a connection close reason.
    #[must_use]
    pub fn close_reason(&self, id: ConnectionId) -> CloseReason {
        self.inner.read().network.close_reason(id)
    }

    /// Closes a connection as its application does: a FIN behind the queued
    /// bytes, or an RST when received bytes are still unread. From then on
    /// the closed side answers data that reaches it with an RST.
    #[instrument(level = "debug", skip(self))]
    pub fn close_connection(&self, id: ConnectionId) {
        self.network_transition_waking(|inner, now| inner.network.close(id, now));
    }

    /// The application dropped its stream on `id`; the pair leaves the
    /// table once both sides are closed, released and drained.
    pub(crate) fn release_connection(&self, id: ConnectionId) {
        let wakes = self.inner.write().network.release_endpoint(id);
        self.release_wakes(wakes);
    }

    /// Shuts down the send direction of a connection (`shutdown(SHUT_WR)`):
    /// a FIN behind the queued bytes, the receive direction left open.
    #[instrument(level = "debug", skip(self))]
    pub fn shutdown_send(&self, id: ConnectionId) {
        self.network_transition_waking(|inner, now| inner.network.shutdown_send(id, now));
    }

    /// Aborts a connection with RST semantics: this side is reset now, and
    /// the RST reaches the peer through the network, after the link latency
    /// and never across a partition. A connection still in a listener
    /// backlog is reset on both sides at once.
    #[instrument(level = "debug", skip(self))]
    pub fn close_connection_abort(&self, id: ConnectionId) {
        self.network_transition_waking(|inner, now| inner.network.abort_endpoint(id, now));
    }

    /// Closes selected directions of a connection.
    #[instrument(level = "debug", skip(self))]
    pub fn close_connection_asymmetric(
        &self,
        id: ConnectionId,
        close_send: bool,
        close_recv: bool,
    ) {
        let wakes = self
            .inner
            .write()
            .network
            .close_asymmetric(id, close_send, close_recv);
        self.release_wakes(wakes);
    }

    /// Injects a random asymmetric close when configured.
    #[must_use]
    #[instrument(level = "trace", skip(self))]
    pub fn roll_random_close(&self, id: ConnectionId) -> Option<bool> {
        let (result, wakes) = {
            let mut inner = self.inner.write();
            let now = inner.scheduler_now();
            let (result, actions, wakes) = inner.network.roll_random_close(id, now);
            inner.apply_network(actions);
            (result, wakes)
        };
        self.release_wakes(wakes);
        result
    }

    /// Rolls the black-hole coin for one I/O on `id` (see
    /// [`ChaosConfiguration::black_hole_probability`](crate::ChaosConfiguration::black_hole_probability)).
    #[instrument(level = "trace", skip(self))]
    pub fn roll_black_hole(&self, id: ConnectionId) {
        self.network_transition(|inner, now| inner.network.roll_black_hole(id, now));
    }

    /// Black-holes selected directions of a connection: `hole_send` makes this
    /// endpoint's sends vanish, `hole_recv` its peer's. Writes keep succeeding
    /// and the peer's reads never see data or EOF; only an abort still crosses.
    ///
    /// The scripted counterpart of
    /// [`ChaosConfiguration::black_hole_probability`](crate::ChaosConfiguration::black_hole_probability);
    /// it consumes no randomness, and a black hole is permanent for the
    /// connection's lifetime.
    #[instrument(level = "debug", skip(self))]
    pub fn black_hole_connection(&self, id: ConnectionId, hole_send: bool, hole_recv: bool) {
        self.scripted_network_transition(|inner, _| {
            inner.network.black_hole(id, hole_send, hole_recv)
        });
    }

    /// Returns whether `id`'s sends are black-holed.
    #[must_use]
    pub fn is_send_black_holed(&self, id: ConnectionId) -> bool {
        self.inner.read().network.is_send_black_holed(id)
    }

    /// Returns whether the send side is closed.
    #[must_use]
    pub fn is_send_closed(&self, id: ConnectionId) -> bool {
        self.inner.read().network.is_send_closed(id)
    }

    /// Returns whether the receive side is closed.
    #[must_use]
    pub fn is_recv_closed(&self, id: ConnectionId) -> bool {
        self.inner.read().network.is_recv_closed(id)
    }

    /// Returns whether the remote FIN arrived.
    #[must_use]
    pub fn is_remote_fin_received(&self, id: ConnectionId) -> bool {
        self.inner.read().network.remote_fin_received(id)
    }

    /// Creates a directed pair partition.
    #[instrument(level = "debug", skip(self))]
    pub fn partition_pair(&self, from: IpAddr, to: IpAddr, duration: Duration) {
        self.scripted_network_transition(|inner, now| {
            inner.network.partition_pair(from, to, duration, now)
        });
    }

    /// Blocks all sends from an IP.
    #[instrument(level = "debug", skip(self))]
    pub fn partition_send_from(&self, ip: IpAddr, duration: Duration) {
        self.scripted_network_transition(|inner, now| {
            inner.network.insert_send_partition(ip, duration, now)
        });
    }

    /// Blocks all receives to an IP.
    #[instrument(level = "debug", skip(self))]
    pub fn partition_recv_to(&self, ip: IpAddr, duration: Duration) {
        self.scripted_network_transition(|inner, now| {
            inner.network.insert_recv_partition(ip, duration, now)
        });
    }

    /// Restores pair partitions in both directions between two IPs.
    #[instrument(level = "debug", skip(self))]
    pub fn restore_partition(&self, from: IpAddr, to: IpAddr) {
        self.network_transition(|inner, now| inner.network.restore_partition(from, to, now));
    }

    /// Returns whether a directed pair is partitioned.
    #[must_use]
    pub fn is_partitioned(&self, from: IpAddr, to: IpAddr) -> bool {
        let inner = self.inner.read();
        inner
            .network
            .is_partitioned(from, to, inner.scheduler_now())
    }

    /// Bind a UDP socket on `addr` for the process at `owner`.
    pub(crate) fn bind_udp(&self, addr: SocketAddr, owner: IpAddr) -> io::Result<UdpSocketId> {
        self.inner.write().network.bind_udp(addr, owner)
    }

    pub(crate) fn udp_local_addr(&self, id: UdpSocketId) -> io::Result<SocketAddr> {
        self.inner.read().network.udp_local_addr(id)
    }

    pub(crate) fn connect_udp(&self, id: UdpSocketId, peer: SocketAddr) -> io::Result<()> {
        self.inner.write().network.connect_udp(id, peer)
    }

    /// Send one datagram to `to`, or to the peer of the socket.
    pub(crate) fn poll_send_datagram(
        &self,
        id: UdpSocketId,
        bytes: &[u8],
        to: Option<SocketAddr>,
        waiter: UdpWaiter,
        waker: &Waker,
    ) -> Poll<io::Result<usize>> {
        let mut inner = self.inner.write();
        let now = inner.scheduler_now();
        let flow =
            ready!(
                inner
                    .network
                    .poll_datagram_flow(id, bytes.len(), to, waiter, waker, now)
            )?;
        // As for a stream, the datagram leaves after the CPU time of its send.
        inner.cpu_charge_sent(bytes.len());
        let offset = inner.cpu_offset();
        let actions = inner
            .network
            .send_datagram(flow, bytes.to_vec(), now, offset);
        inner.apply_network(actions);
        Poll::Ready(Ok(bytes.len()))
    }

    pub(crate) fn poll_receive_datagram(
        &self,
        id: UdpSocketId,
        buf: &mut [u8],
        waiter: UdpWaiter,
        waker: &Waker,
    ) -> Poll<io::Result<(usize, SocketAddr)>> {
        let mut inner = self.inner.write();
        let now = inner.scheduler_now();
        inner
            .network
            .poll_receive_datagram(id, buf, waiter, waker, now)
    }

    /// A pending async call on socket `id` ended or was dropped.
    pub(crate) fn forget_udp_waiter(&self, id: UdpSocketId, waiter: UdpWaiter) {
        self.inner.write().network.forget_udp_waiter(id, waiter);
    }

    /// Release the port a dropped UDP socket held.
    pub(crate) fn close_udp(&self, id: UdpSocketId) {
        let wakes = self.inner.write().network.close_udp(id);
        self.release_wakes(wakes);
    }

    /// Make the file of a Unix socket at `path` on the disk of `disk`, and
    /// listen behind it for the process at `owner`.
    pub(crate) fn bind_unix(&self, disk: IpAddr, path: &str, owner: IpAddr) -> io::Result<FileId> {
        let mut inner = self.inner.write();
        let socket = inner
            .storage
            .bind_socket(disk, path)
            .map_err(|error| match error {
                StorageError::AlreadyExists { path } => io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("cannot bind {path}: there is a file at this path"),
                ),
                error => error.into(),
            })?;
        inner.network.listen_unix(socket, owner);
        Ok(socket)
    }

    /// Connect the process at `owner` to whoever listens at `path` on the disk
    /// of `disk`.
    pub(crate) fn connect_unix(
        &self,
        disk: IpAddr,
        path: &str,
        owner: IpAddr,
    ) -> io::Result<UnixStreamId> {
        let mut inner = self.inner.write();
        let now = inner.scheduler_now();
        let file = inner.storage.file_at(disk, path)?;
        let (id, actions) = inner.network.connect_unix(file, owner, now)?;
        inner.apply_network(actions);
        Ok(id)
    }

    pub(crate) fn pair_unix(&self, owner: IpAddr) -> (UnixStreamId, UnixStreamId) {
        self.inner.write().network.pair_unix(owner)
    }

    pub(crate) fn poll_accept_unix(
        &self,
        socket: FileId,
        call: u64,
        waker: &Waker,
    ) -> Poll<io::Result<UnixStreamId>> {
        self.inner
            .write()
            .network
            .poll_accept_unix(socket, call, waker)
    }

    /// A pending accept of the listener behind `socket` ended or was dropped.
    pub(crate) fn forget_unix_accept(&self, socket: FileId, call: u64) {
        self.inner.write().network.forget_unix_accept(socket, call);
    }

    pub(crate) fn poll_read_unix(
        &self,
        id: UnixStreamId,
        buf: &mut [u8],
        context_waker: &Waker,
    ) -> Poll<io::Result<usize>> {
        let mut wakes = WakeBatch::default();
        let result = self
            .inner
            .write()
            .network
            .poll_read_unix(id, buf, context_waker, &mut wakes);
        self.release_wakes(wakes);
        result
    }

    pub(crate) fn poll_write_unix(
        &self,
        id: UnixStreamId,
        bytes: &[u8],
        waker: &Waker,
    ) -> Poll<io::Result<usize>> {
        let mut inner = self.inner.write();
        let now = inner.scheduler_now();
        let mut actions = NetworkActions::default();
        let result = inner
            .network
            .poll_write_unix(id, bytes, now, waker, &mut actions);
        if let Poll::Ready(Ok(sent)) = &result {
            // As over TCP, the bytes leave after the CPU time of their send.
            inner.cpu_charge_sent(*sent);
        }
        inner.apply_network(actions);
        result
    }

    pub(crate) fn poll_unix_read_ready(&self, id: UnixStreamId, waker: &Waker) -> Poll<()> {
        self.inner.write().network.poll_unix_read_ready(id, waker)
    }

    pub(crate) fn poll_unix_write_ready(&self, id: UnixStreamId, waker: &Waker) -> Poll<()> {
        self.inner.write().network.poll_unix_write_ready(id, waker)
    }

    /// Shut down the writes of one end of a Unix connection.
    pub(crate) fn shut_down_unix(&self, id: UnixStreamId) {
        let wakes = self.inner.write().network.shut_down_unix(id);
        self.release_wakes(wakes);
    }

    /// Close the end that a dropped Unix stream held.
    pub(crate) fn close_unix_stream(&self, id: UnixStreamId) {
        let wakes = self.inner.write().network.close_unix_stream(id);
        self.release_wakes(wakes);
    }

    /// Stop listening behind the file of a dropped Unix listener.
    pub(crate) fn close_unix_listener(&self, socket: FileId) {
        let wakes = self.inner.write().network.close_unix_listener(socket);
        self.release_wakes(wakes);
    }

    /// The process on `ip` died: each endpoint it owned closes, and its
    /// peers learn of it through the network, as `notice` says. Its
    /// listeners are unbound and its UDP sockets close, which nobody is told. Its
    /// Unix sockets close at once: their peers are on the same host.
    pub fn kill_connections_for_ip(&self, ip: IpAddr, notice: super::DeathNotice) {
        self.network_transition_waking(|inner, now| {
            let (actions, mut wakes) = inner.network.kill_endpoints_for_ip(ip, notice, now);
            wakes.append(inner.network.unbind_listeners_for_ip(ip));
            wakes.append(inner.network.close_udp_for_ip(ip));
            wakes.append(inner.network.close_unix_for_ip(ip));
            (actions, wakes)
        });
    }
}

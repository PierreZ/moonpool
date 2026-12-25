//! UDP sockets, and what a datagram goes through between two of them.
//!
//! ```text
//! application send
//!     |  waits while the interface of the host is clogged
//!     |  lost if the link is cut, or by the loss coin
//! in flight               DatagramNetwork::in_flight
//!     |  twice, or late and out of order, by their coins
//!     |  DatagramArrival event, after the latency of the link
//!     |  lost if the link is cut now, or if the receive queue is full
//! receive queue           UdpSocketState::queue
//!     |  a receive takes one, cut to the buffer of the reader
//! application receive
//! ```
//!
//! Datagrams use the links that streams use, with the same latency, clogs,
//! partitions and bit flips. The difference is that nobody repairs a link for
//! them: a partition holds the bytes of a stream until it heals, and loses a
//! datagram.
//!
//! A datagram for a port that nobody holds sends a refusal back (ICMP "port
//! unreachable"). A socket connected to that port reports it once, as
//! `ConnectionRefused`, from its next call.

use std::{
    collections::{BTreeMap, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    task::{Poll, Waker},
    time::Duration,
};

use crate::{
    assert_reachable,
    chaos::fault_events::SimFaultEvent,
    network::config::{NetworkFaultMask, sample_duration},
    sim::{
        rng::sim_random_bool,
        wakers::{WakeBatch, WakerRegistry},
    },
};

use super::{
    DatagramId, NetworkEvent, UdpSocketId,
    engine::{NetworkActions, NetworkSimulation, allocate_ephemeral_port},
    faults::keep_later_deadline,
    state::FIRST_EPHEMERAL_PORT,
};

/// What each queued datagram takes of the receive buffer on top of its bytes.
/// Linux charges a small datagram 832 bytes in all, so that its default buffer
/// holds 256 of them.
const DATAGRAM_OVERHEAD_BYTES: usize = 832;

/// The longest datagram: what a 16-bit length leaves after the headers of IPv4
/// (20 bytes) and UDP (8 bytes).
const MAX_DATAGRAM_BYTES_V4: usize = 65_507;

/// The same over IPv6, whose length does not count its own header.
const MAX_DATAGRAM_BYTES_V6: usize = 65_527;

/// The way of a datagram: the address it leaves from, and the one it is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DatagramFlow {
    from: SocketAddr,
    to: SocketAddr,
}

impl DatagramFlow {
    fn reversed(self) -> Self {
        Self {
            from: self.to,
            to: self.from,
        }
    }

    /// Whether the datagram stays on its host: no link to lose it.
    fn is_local(self) -> bool {
        self.from.ip() == self.to.ip()
    }

    /// Both addresses, as the fault events write them.
    fn ends(self) -> (String, String) {
        (self.from.to_string(), self.to.to_string())
    }
}

/// What is on the link.
#[derive(Debug, Clone)]
enum Payload {
    /// The bytes of a datagram.
    Data(Vec<u8>),
    /// The answer of a host that has nobody on the port.
    Refusal,
}

/// Who waits on one direction of a socket. The last poll replaces the one
/// before it, and async calls wait side by side: a program that counts on more
/// must hang here as it would in production.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum UdpWaiter {
    /// The last call of a `poll_*` method.
    Poll,
    /// One pending call of an async method.
    Call(u64),
}

#[derive(Debug)]
struct UdpSocketState {
    /// The host it lives on, and the source of what it sends.
    owner: IpAddr,
    /// The address it was bound to: the one of its host, or the unspecified
    /// one.
    bound: SocketAddr,
    /// The only address it hears, once connected.
    peer: Option<SocketAddr>,
    /// Datagrams that arrived, with their source.
    queue: VecDeque<(SocketAddr, Vec<u8>)>,
    /// What the queue takes of `receive_buffer_bytes`.
    queued_bytes: usize,
    receive_buffer_bytes: usize,
    /// The peer refused a datagram, and no call has reported it yet.
    refused: bool,
    readers: WakerRegistry<UdpWaiter>,
    writers: WakerRegistry<UdpWaiter>,
}

impl UdpSocketState {
    /// The flow of a datagram of `len` bytes for `to`, or for the peer.
    /// Refuses what a real socket refuses.
    fn flow(&self, len: usize, to: Option<SocketAddr>) -> io::Result<DatagramFlow> {
        let longest = if self.owner.is_ipv4() {
            MAX_DATAGRAM_BYTES_V4
        } else {
            MAX_DATAGRAM_BYTES_V6
        };
        if len > longest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("message too long: {len} bytes, a datagram has {longest} at most"),
            ));
        }
        let to = match to {
            Some(to) if to.port() == 0 => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("cannot send to {to}: port zero is no destination"),
                ));
            }
            Some(to) => destination(self.owner, to)?,
            None => self.peer.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "destination address required: the socket is not connected",
                )
            })?,
        };
        Ok(DatagramFlow {
            from: SocketAddr::new(self.owner, self.bound.port()),
            to,
        })
    }

    /// Fail with the refusal of the peer, if one waits to be reported.
    fn report_refusal(&mut self) -> io::Result<()> {
        if std::mem::take(&mut self.refused) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "connection refused: nobody is bound to the address of the peer",
            ));
        }
        Ok(())
    }

    fn wake_all(&mut self, wakes: &mut WakeBatch) {
        wakes.extend(self.readers.drain().map(|(_, waker)| waker));
        wakes.extend(self.writers.drain().map(|(_, waker)| waker));
    }
}

/// Until when the interface of a host holds its datagrams, each way.
#[derive(Debug, Default)]
struct HostClog {
    send_until: Duration,
    receive_until: Duration,
}

/// Every UDP socket of the world, and the datagrams between them.
#[derive(Debug)]
pub(super) struct DatagramNetwork {
    sockets: BTreeMap<UdpSocketId, UdpSocketState>,
    /// Who holds each port of each host, whichever address it bound: a socket
    /// on the unspecified address leaves no room for one on the address of the
    /// host.
    ports: BTreeMap<SocketAddr, UdpSocketId>,
    in_flight: BTreeMap<DatagramId, (DatagramFlow, Payload)>,
    /// When the last datagram of each flow lands, among those that keep their
    /// order. The next one lands after it.
    last_arrivals: BTreeMap<DatagramFlow, Duration>,
    clogs: BTreeMap<IpAddr, HostClog>,
    next_socket_id: u64,
    next_datagram_id: u64,
    next_ephemeral_port: u16,
    /// The timeline has the datagram families of the seed.
    families_recorded: bool,
}

impl Default for DatagramNetwork {
    fn default() -> Self {
        Self {
            sockets: BTreeMap::new(),
            ports: BTreeMap::new(),
            in_flight: BTreeMap::new(),
            last_arrivals: BTreeMap::new(),
            clogs: BTreeMap::new(),
            next_socket_id: 0,
            next_datagram_id: 0,
            next_ephemeral_port: FIRST_EPHEMERAL_PORT,
            families_recorded: false,
        }
    }
}

impl DatagramNetwork {
    /// The hosts that have a socket.
    pub(super) fn hosts(&self) -> impl Iterator<Item = IpAddr> + '_ {
        self.sockets.values().map(|socket| socket.owner)
    }

    fn socket(&self, id: UdpSocketId) -> io::Result<&UdpSocketState> {
        self.sockets.get(&id).ok_or_else(closed_socket_error)
    }

    fn socket_mut(&mut self, id: UdpSocketId) -> io::Result<&mut UdpSocketState> {
        self.sockets.get_mut(&id).ok_or_else(closed_socket_error)
    }

    /// The socket on `address`, whoever it hears.
    fn socket_on(&mut self, address: SocketAddr) -> Option<&mut UdpSocketState> {
        let id = self.ports.get(&address)?;
        self.sockets.get_mut(id)
    }

    fn is_send_clogged(&self, ip: IpAddr, now: Duration) -> bool {
        self.clogs
            .get(&ip)
            .is_some_and(|clog| now < clog.send_until)
    }

    fn is_receive_clogged(&self, ip: IpAddr, now: Duration) -> bool {
        self.clogs
            .get(&ip)
            .is_some_and(|clog| now < clog.receive_until)
    }
}

fn closed_socket_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "the socket is closed: its process died, or the simulation is over",
    )
}

/// Where a datagram of `owner` for `to` goes, or why it cannot leave.
fn destination(owner: IpAddr, to: SocketAddr) -> io::Result<SocketAddr> {
    let refuse = |kind, reason| Err(io::Error::new(kind, format!("cannot reach {to}: {reason}")));
    let ip = to.ip();
    if ip.is_ipv4() != owner.is_ipv4() {
        return refuse(
            io::ErrorKind::InvalidInput,
            "the socket is of the other address family",
        );
    }
    if ip == IpAddr::V4(std::net::Ipv4Addr::BROADCAST) {
        return refuse(
            io::ErrorKind::PermissionDenied,
            "the socket has no permission to broadcast",
        );
    }
    if ip.is_multicast() {
        return refuse(
            io::ErrorKind::Unsupported,
            "the simulated network has no multicast",
        );
    }
    // The unspecified address stands for the own host, as on Linux: a program
    // that gives its peers `0.0.0.0` makes them write to themselves.
    let ip = if ip.is_unspecified() { owner } else { ip };
    Ok(SocketAddr::new(ip, to.port()))
}

/// Roll the coin of one family for a datagram. Draws nothing while the family
/// is off, nor for a datagram that stays on its host.
fn strikes(flow: DatagramFlow, probability: f64) -> bool {
    !flow.is_local() && probability > 0.0 && sim_random_bool(probability)
}

impl NetworkSimulation {
    /// Bind a socket for the process at `owner`. A process has one address, so
    /// it binds that one or the unspecified one.
    pub(crate) fn bind_udp(&mut self, addr: SocketAddr, owner: IpAddr) -> io::Result<UdpSocketId> {
        let is_own =
            addr.ip() == owner || (addr.ip().is_unspecified() && addr.is_ipv4() == owner.is_ipv4());
        if !is_own {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("cannot bind {addr}: the address of this process is {owner}"),
            ));
        }
        let ports = &self.datagrams.ports;
        let is_free = |port| !ports.contains_key(&SocketAddr::new(owner, port));
        let port = if addr.port() == 0 {
            allocate_ephemeral_port(&mut self.datagrams.next_ephemeral_port, is_free)
        } else {
            Some(addr.port()).filter(|port| is_free(*port))
        };
        let Some(port) = port else {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("cannot bind {addr}: the address is in use"),
            ));
        };
        let id = UdpSocketId(self.datagrams.next_socket_id);
        self.datagrams.next_socket_id += 1;
        self.datagrams
            .ports
            .insert(SocketAddr::new(owner, port), id);
        self.datagrams.sockets.insert(
            id,
            UdpSocketState {
                owner,
                bound: SocketAddr::new(addr.ip(), port),
                peer: None,
                queue: VecDeque::new(),
                queued_bytes: 0,
                receive_buffer_bytes: self.state.config.udp_receive_buffer_bytes,
                refused: false,
                readers: WakerRegistry::default(),
                writers: WakerRegistry::default(),
            },
        );
        Ok(id)
    }

    pub(crate) fn udp_local_addr(&self, id: UdpSocketId) -> io::Result<SocketAddr> {
        let socket = self.datagrams.socket(id)?;
        Ok(match socket.peer {
            Some(_) => SocketAddr::new(socket.owner, socket.bound.port()),
            None => socket.bound,
        })
    }

    pub(crate) fn connect_udp(&mut self, id: UdpSocketId, peer: SocketAddr) -> io::Result<()> {
        let socket = self.datagrams.socket_mut(id)?;
        socket.peer = Some(destination(socket.owner, peer)?);
        Ok(())
    }

    /// Whether socket `id` can send a datagram of `len` bytes now, to `to` or
    /// to its peer, and the flow it takes. As in Linux, what is wrong with the
    /// call comes first, then a refusal that no call has reported, then the
    /// room to send.
    pub(crate) fn poll_datagram_flow(
        &mut self,
        id: UdpSocketId,
        len: usize,
        to: Option<SocketAddr>,
        waiter: UdpWaiter,
        waker: &Waker,
        now: Duration,
    ) -> Poll<io::Result<DatagramFlow>> {
        let socket = self.datagrams.socket_mut(id)?;
        let flow = socket.flow(len, to)?;
        socket.report_refusal()?;
        if !flow.is_local() && self.datagrams.is_send_clogged(flow.from.ip(), now) {
            self.datagrams
                .socket_mut(id)?
                .writers
                .register(waiter, waker);
            return Poll::Pending;
        }
        Poll::Ready(Ok(flow))
    }

    /// Send one datagram. `offset` is how far the clock of the sending poll is
    /// ahead of `now`: the world adds it to what the engine schedules.
    pub(crate) fn send_datagram(
        &mut self,
        flow: DatagramFlow,
        bytes: Vec<u8>,
        now: Duration,
        offset: Duration,
    ) -> NetworkActions {
        let mut actions = NetworkActions::default();
        self.record_datagram_families(&mut actions);
        self.launch(flow, Payload::Data(bytes), now, offset, &mut actions);
        actions
    }

    /// Say once which datagram families the seed has on, when the first
    /// datagram leaves: the report of a program that sends none must not list
    /// faults that could never strike it.
    fn record_datagram_families(&mut self, actions: &mut NetworkActions) {
        if self.datagrams.families_recorded {
            return;
        }
        let (_, families) = NetworkFaultMask::of(&self.state.config.chaos).split_datagrams();
        if families != NetworkFaultMask::none() {
            self.datagrams.families_recorded = true;
            actions.record(SimFaultEvent::ChaosFamilies {
                network: families.names(),
                storage: String::new(),
            });
        }
    }

    /// Send `payload` over the link, which may lose it, carry it twice, or let
    /// it fall behind.
    fn launch(
        &mut self,
        flow: DatagramFlow,
        payload: Payload,
        now: Duration,
        offset: Duration,
        actions: &mut NetworkActions,
    ) {
        if self.cuts_datagram(flow, now) {
            return;
        }
        let chaos = self.state.config.chaos.datagrams.clone();
        if strikes(flow, chaos.loss_probability) {
            assert_reachable!("network: a datagram is lost");
            let (from, to) = flow.ends();
            actions.record(SimFaultEvent::DatagramLost { from, to });
            return;
        }
        // The first datagram between two hosts fixes the extra latency of
        // their link, as the first connection does.
        self.pair_base_latency(flow.from.ip(), flow.to.ip());
        let quality = self.link_quality_between(Some(flow.from.ip()), Some(flow.to.ip()));
        let departure = now.saturating_add(offset);
        let arrival = departure.saturating_add(self.sample_segment_delay(quality));
        if strikes(flow, chaos.duplication_probability) {
            assert_reachable!("network: a datagram arrives twice");
            let (from, to) = flow.ends();
            actions.record(SimFaultEvent::DatagramDuplicated { from, to });
            let late = departure
                .saturating_add(self.sample_segment_delay(quality))
                .saturating_add(sample_duration(&chaos.lateness));
            self.put_datagram_in_flight(flow, payload.clone(), late, offset, actions);
        }
        let arrival = if strikes(flow, chaos.reordering_probability) {
            assert_reachable!("network: a datagram falls behind");
            let (from, to) = flow.ends();
            actions.record(SimFaultEvent::DatagramReordered { from, to });
            arrival.saturating_add(sample_duration(&chaos.lateness))
        } else {
            let arrival = self
                .datagrams
                .last_arrivals
                .get(&flow)
                .map_or(arrival, |last| {
                    arrival.max(last.saturating_add(Duration::from_nanos(1)))
                });
            self.datagrams.last_arrivals.insert(flow, arrival);
            arrival
        };
        self.put_datagram_in_flight(flow, payload, arrival, offset, actions);
    }

    /// Schedule the landing of `payload` at `arrival`.
    fn put_datagram_in_flight(
        &mut self,
        flow: DatagramFlow,
        payload: Payload,
        arrival: Duration,
        offset: Duration,
        actions: &mut NetworkActions,
    ) {
        let datagram_id = DatagramId(self.datagrams.next_datagram_id);
        self.datagrams.next_datagram_id += 1;
        self.datagrams
            .in_flight
            .insert(datagram_id, (flow, payload));
        actions.schedule_at(
            arrival.saturating_sub(offset),
            NetworkEvent::DatagramArrival { datagram_id },
        );
    }

    /// Whether a partition cuts `flow` now. Judged when a datagram leaves and
    /// again when it lands.
    fn cuts_datagram(&self, flow: DatagramFlow, now: Duration) -> bool {
        let cut = self.state.is_partitioned(flow.from.ip(), flow.to.ip(), now);
        if cut {
            assert_reachable!("network: a partition loses a datagram");
        }
        cut
    }

    pub(super) fn handle_datagram_arrival(
        &mut self,
        id: DatagramId,
        now: Duration,
        actions: &mut NetworkActions,
        wakes: &mut WakeBatch,
    ) {
        let Some((flow, payload)) = self.datagrams.in_flight.remove(&id) else {
            return;
        };
        // No datagram that keeps the order of its flow is still on its way:
        // forget it.
        if self
            .datagrams
            .last_arrivals
            .get(&flow)
            .is_some_and(|last| *last <= now)
        {
            self.datagrams.last_arrivals.remove(&flow);
        }
        if self.cuts_datagram(flow, now) {
            return;
        }
        match payload {
            Payload::Data(bytes) => self.land_datagram(flow, bytes, now, actions, wakes),
            Payload::Refusal => {
                // Only a socket whose peer it is now hears it, as in Linux.
                if let Some(socket) = self.datagrams.socket_on(flow.to)
                    && socket.peer == Some(flow.from)
                {
                    assert_reachable!("network: a socket learns that its peer is not there");
                    socket.refused = true;
                    socket.wake_all(wakes);
                }
            }
        }
    }

    /// Put a datagram in the queue of the socket it is for. If nobody hears it
    /// there, the host answers with a refusal.
    fn land_datagram(
        &mut self,
        flow: DatagramFlow,
        mut bytes: Vec<u8>,
        now: Duration,
        actions: &mut NetworkActions,
        wakes: &mut WakeBatch,
    ) {
        let cost = bytes.len() + DATAGRAM_OVERHEAD_BYTES;
        let hears = |socket: &UdpSocketState| socket.peer.is_none_or(|peer| peer == flow.from);
        let Some(socket) = self
            .datagrams
            .socket_on(flow.to)
            .filter(|socket| hears(socket))
        else {
            let answer = flow.reversed();
            self.launch(answer, Payload::Refusal, now, Duration::ZERO, actions);
            return;
        };
        // As in Linux, an empty queue takes a datagram of any length.
        if !socket.queue.is_empty() && socket.queued_bytes + cost > socket.receive_buffer_bytes {
            assert_reachable!("network: a datagram finds the receive queue full");
            return;
        }
        if let Some(flip_count) = self.maybe_flip_bits(&mut bytes, now) {
            assert_reachable!("network: bits flip in a datagram");
            let (from, to) = flow.ends();
            actions.record(SimFaultEvent::DatagramCorrupted {
                from,
                to,
                flip_count,
            });
        }
        if let Some(socket) = self.datagrams.socket_on(flow.to) {
            socket.queued_bytes += cost;
            socket.queue.push_back((flow.from, bytes));
            wakes.extend(socket.readers.drain().map(|(_, waker)| waker));
        }
    }

    /// Take the oldest datagram that socket `id` can read. While its interface
    /// is clogged, that is one its own host sent.
    pub(crate) fn poll_receive_datagram(
        &mut self,
        id: UdpSocketId,
        buf: &mut [u8],
        waiter: UdpWaiter,
        waker: &Waker,
        now: Duration,
    ) -> Poll<io::Result<(usize, SocketAddr)>> {
        let owner = self.datagrams.socket(id)?.owner;
        let clogged = self.datagrams.is_receive_clogged(owner, now);
        let socket = self.datagrams.socket_mut(id)?;
        socket.report_refusal()?;
        let readable = socket
            .queue
            .iter()
            .position(|(from, _)| !clogged || from.ip() == owner);
        let Some((from, bytes)) = readable.and_then(|index| socket.queue.remove(index)) else {
            socket.readers.register(waiter, waker);
            return Poll::Pending;
        };
        socket.queued_bytes -= bytes.len() + DATAGRAM_OVERHEAD_BYTES;
        let len = bytes.len().min(buf.len());
        buf[..len].copy_from_slice(&bytes[..len]);
        Poll::Ready(Ok((len, from)))
    }

    /// An async call on socket `id` ended or was dropped: it waits no more.
    pub(crate) fn forget_udp_waiter(&mut self, id: UdpSocketId, waiter: UdpWaiter) {
        if let Ok(socket) = self.datagrams.socket_mut(id) {
            socket.readers.take(&waiter);
            socket.writers.take(&waiter);
        }
    }

    /// Close socket `id` and free its port. What it did not read is lost, and
    /// nobody is told.
    pub(crate) fn close_udp(&mut self, id: UdpSocketId) -> WakeBatch {
        let mut wakes = WakeBatch::default();
        if let Some(mut socket) = self.datagrams.sockets.remove(&id) {
            self.datagrams
                .ports
                .remove(&SocketAddr::new(socket.owner, socket.bound.port()));
            socket.wake_all(&mut wakes);
        }
        wakes
    }

    /// Close every socket `ip` owns: what a crash does to them. Datagrams
    /// already on the wire still land.
    pub(crate) fn close_udp_for_ip(&mut self, ip: IpAddr) -> WakeBatch {
        self.close_udp_where(|owner| owner == ip)
    }

    /// Close every socket of the world.
    pub(super) fn close_all_udp(&mut self) -> WakeBatch {
        self.close_udp_where(|_| true)
    }

    fn close_udp_where(&mut self, closes: impl Fn(IpAddr) -> bool) -> WakeBatch {
        let ids: Vec<UdpSocketId> = self
            .datagrams
            .sockets
            .iter()
            .filter(|(_, socket)| closes(socket.owner))
            .map(|(id, _)| *id)
            .collect();
        let mut wakes = WakeBatch::default();
        for id in ids {
            wakes.append(self.close_udp(id));
        }
        wakes
    }

    /// Hold the datagrams that `ip` sends, those it receives, or both, until
    /// `deadline`. A later deadline already in force stays.
    pub(super) fn clog_datagrams_until(
        &mut self,
        ip: IpAddr,
        (send, receive): (bool, bool),
        deadline: Duration,
    ) -> NetworkActions {
        let mut actions = NetworkActions::default();
        if !self.datagrams.hosts().any(|host| host == ip) {
            return actions;
        }
        let clog = self.datagrams.clogs.entry(ip).or_default();
        let send = send && keep_later_deadline(&mut clog.send_until, deadline);
        let receive = receive && keep_later_deadline(&mut clog.receive_until, deadline);
        if send || receive {
            actions.schedule_at(
                deadline,
                NetworkEvent::DatagramClogClear {
                    ip,
                    expected_deadline: deadline,
                },
            );
        }
        actions
    }

    /// The clog of `ip` that ends at `deadline` is over, unless a later one
    /// replaced it on that side: wake whom it held.
    pub(super) fn handle_datagram_clog_clear(
        &mut self,
        ip: IpAddr,
        deadline: Duration,
        now: Duration,
        wakes: &mut WakeBatch,
    ) {
        let Some(clog) = self.datagrams.clogs.get(&ip) else {
            return;
        };
        let sends = clog.send_until == deadline;
        let receives = clog.receive_until == deadline;
        if clog.send_until <= now && clog.receive_until <= now {
            self.datagrams.clogs.remove(&ip);
        }
        for socket in self.datagrams.sockets.values_mut() {
            if socket.owner != ip {
                continue;
            }
            if sends {
                wakes.extend(socket.writers.drain().map(|(_, waker)| waker));
            }
            if receives && !socket.queue.is_empty() {
                wakes.extend(socket.readers.drain().map(|(_, waker)| waker));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::NetworkSimulation;
    use crate::network::NetworkConfiguration;
    use std::{
        io::ErrorKind,
        net::{IpAddr, Ipv4Addr, SocketAddr},
    };

    #[test]
    fn a_host_without_a_free_port_binds_no_other_socket() {
        let mut network = NetworkSimulation::new(NetworkConfiguration::fast_local());
        let owner = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let any_port = SocketAddr::new(owner, 0);
        for _ in 49_152..=u16::MAX {
            network.bind_udp(any_port, owner).expect("a port is free");
        }
        let refused = network.bind_udp(any_port, owner).expect_err("none is left");
        assert_eq!(refused.kind(), ErrorKind::AddrInUse);
    }
}

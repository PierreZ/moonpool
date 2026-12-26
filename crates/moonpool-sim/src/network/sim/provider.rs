use super::delay::NetworkDelay;
use super::stream::{SimTcpListener, SimTcpStream};
use super::udp::SimUdpSocket;
use super::unix_socket::{SimUnixListener, SimUnixStream};
use crate::WeakSimWorld;
use crate::buggify;
use crate::network::{
    ConnectFailureMode, LatencyDistribution, NetworkConfiguration, sample_latency,
};
use crate::sim::rng::sim_random;
use crate::{DatagramProvider, NetworkProvider, SimWorld, UnixSocketProvider, check_unix_path};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tracing::instrument;

use super::{ConnectWaiterId, ConnectionId, PendingPublish};

/// Share of the buggified, unrefused connects that hang until the SYN timeout under
/// `ConnectFailureMode::Probabilistic` (FDB hangs all of them): with buggify's
/// 25% and a 40-60% refusal, about one connect in a hundred hangs, rare
/// enough that a retrying client still reaches its peers.
const CONNECT_HANG_SHARE: f64 = 0.1;

/// How long a hung connect waits before it fails with `TimedOut`: Linux
/// retries an unanswered SYN with `tcp_syn_retries = 6` and gives up with
/// `ETIMEDOUT` after about 127 seconds.
const SYN_TIMEOUT: Duration = Duration::from_secs(127);

/// Share of the refused connects that fail with `HostUnreachable` (an ICMP
/// host unreachable) instead of `ConnectionRefused` (an RST).
const HOST_UNREACHABLE_SHARE: f64 = 0.2;

fn syn_timed_out() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "connection timed out: no answer to the SYN",
    )
}

struct PendingConnectionPair {
    sim: WeakSimWorld,
    client: ConnectionId,
    armed: bool,
}

impl PendingConnectionPair {
    fn new(sim: WeakSimWorld, client: ConnectionId) -> Self {
        Self {
            sim,
            client,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingConnectionPair {
    fn drop(&mut self) {
        if self.armed
            && let Ok(sim) = self.sim.upgrade()
        {
            sim.discard_connection_pair(self.client);
        }
    }
}

/// Cancellation-safe wait for the answer to a SYN: no partition cuts the link,
/// and the bounded accept backlog of a live listener has room.
struct PendingConnect {
    sim: WeakSimWorld,
    addr: String,
    server: ConnectionId,
    waiter_id: ConnectWaiterId,
    /// When the connect started.
    started: Duration,
    /// The end of the SYN retries, while a partition holds the handshake.
    timeout: Option<NetworkDelay>,
}

impl Future for PendingConnect {
    type Output = io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let sim = self
            .sim
            .upgrade()
            .map_err(|_| io::Error::other("simulation shutdown"))?;
        let status = sim.poll_store_pending_connection(
            &self.addr,
            self.server,
            self.waiter_id,
            cx.waker().clone(),
        );
        if status != PendingPublish::Cut {
            self.timeout = None;
        }
        match status {
            PendingPublish::Cut => {
                crate::assert_reachable!("network: a partition holds a connect");
                let timeout = if let Some(timeout) = self.timeout.take() {
                    timeout
                } else {
                    let waited = sim.current_time().saturating_sub(self.started);
                    sim.network_delay(SYN_TIMEOUT.saturating_sub(waited))
                        .map_err(io::Error::other)?
                };
                match Pin::new(self.timeout.insert(timeout)).poll(cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Err(error)) => Poll::Ready(Err(io::Error::other(error))),
                    Poll::Ready(Ok(())) => {
                        crate::assert_reachable!("network: a partition outlasts a connect");
                        Poll::Ready(Err(syn_timed_out()))
                    }
                }
            }
            PendingPublish::Published => Poll::Ready(Ok(())),
            PendingPublish::Full => Poll::Pending,
            PendingPublish::Unbound => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                format!("connection refused: nothing is listening on {}", self.addr),
            ))),
            PendingPublish::Aborted => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "connection aborted while waiting for listener backlog",
            ))),
        }
    }
}

impl Drop for PendingConnect {
    fn drop(&mut self) {
        if let Ok(sim) = self.sim.upgrade() {
            sim.cancel_connect_waiter(&self.addr, self.waiter_id);
        }
    }
}

/// Simulated networking implementation
///
/// Scoped to the IP of the process that owns it: [`connect`](Self::connect)
/// uses this IP as the local address for the connections it initiates, so
/// per-pair chaos (e.g. `max_pair_latency`) can key off the real client IP
/// instead of a placeholder.
#[derive(Debug, Clone)]
pub struct SimNetworkProvider {
    sim: WeakSimWorld,
    /// IP address of the process that owns connections initiated through
    /// this provider.
    local_ip: IpAddr,
    /// IP address of the process on whose disk the paths of its Unix sockets
    /// are.
    disk_ip: IpAddr,
}

impl SimNetworkProvider {
    /// Create a new simulated network provider scoped to a process IP.
    #[must_use]
    pub fn new(sim: WeakSimWorld, local_ip: IpAddr) -> Self {
        Self {
            sim,
            local_ip,
            disk_ip: local_ip,
        }
    }

    /// The same provider for a program on the host of the process at `ip`: the
    /// paths of its Unix sockets are on the disk of that process.
    ///
    /// Two processes of a simulation never share a disk, so none finds the
    /// socket of another. A workload that plays the command line tool of a
    /// server takes this provider to reach it, and outlives the server when a
    /// fault kills it.
    ///
    /// ```rust
    /// # use moonpool_sim::{SimContext, UnixSocketProvider};
    /// # async fn status(ctx: &SimContext, server: std::net::IpAddr) -> std::io::Result<()> {
    /// let on_server = ctx.network().with_disk_of(server);
    /// let stream = on_server.connect_unix("run/server.sock").await?;
    /// # drop(stream);
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn with_disk_of(&self, ip: IpAddr) -> Self {
        Self {
            disk_ip: ip,
            ..self.clone()
        }
    }

    /// Wait out a latency that `of` picks from the configuration.
    async fn wait_latency(
        &self,
        of: impl FnOnce(&NetworkConfiguration) -> &LatencyDistribution,
    ) -> io::Result<SimWorld> {
        let sim = self
            .sim
            .upgrade()
            .map_err(|_| io::Error::other("simulation shutdown"))?;
        let delay = sim.with_network_config(|config| sample_latency(of(config)));
        sim.network_delay(delay)
            .map_err(io::Error::other)?
            .await
            .map_err(io::Error::other)?;
        Ok(sim)
    }
}

impl NetworkProvider for SimNetworkProvider {
    type TcpStream = SimTcpStream;
    type TcpListener = SimTcpListener;

    #[instrument(skip(self))]
    async fn bind(&self, addr: &str) -> io::Result<Self::TcpListener> {
        let sim = self.wait_latency(|config| &config.bind_latency).await?;
        // One live listener per address, as the operating system enforces:
        // a second bind fails with `AddrInUse` until the first is dropped.
        let (id, resolved) = sim
            .bind_listener(addr, self.local_ip)
            .map_err(|kind| io::Error::new(kind, format!("cannot bind {addr}: {kind}")))?;

        let listener = SimTcpListener::new(self.sim.clone(), resolved, id);
        Ok(listener)
    }

    /// Connect to a remote address.
    ///
    /// When chaos is enabled, connection establishment can fail, or hang until the SYN timeout
    /// (127 s) fails it with `TimedOut`, based on the `connect_failure_mode` setting (FDB ref: sim2.actor.cpp:1243-1250):
    /// - Disabled: Normal operation (no failure injection)
    /// - `AlwaysFail`: Always fail with `ConnectionRefused` when buggified
    /// - Probabilistic: a buggified connect is refused with probability
    ///   `connect_failure_probability` (`ConnectionRefused`, or
    ///   `HostUnreachable` for a share of them); a share of the rest hangs
    ///   until the SYN timeout (127 s) and fails with `TimedOut`
    ///
    /// While a partition cuts the link in one direction, no handshake ends: the
    /// connect waits for the heal, and fails with `TimedOut` at the SYN timeout.
    #[instrument(skip(self))]
    async fn connect(&self, addr: &str) -> io::Result<Self::TcpStream> {
        let sim = self
            .sim
            .upgrade()
            .map_err(|_| io::Error::other("simulation shutdown"))?;
        let started = sim.current_time();

        // Check connect failure mode (FDB SIM_CONNECT_ERROR_MODE pattern)
        // FDB ref: sim2.actor.cpp:1243-1250
        let (failure_mode, failure_probability) = sim.with_network_config(|config| {
            (
                config.chaos.connect_failure_mode,
                config.chaos.connect_failure_probability,
            )
        });

        match failure_mode {
            ConnectFailureMode::Disabled => {} // Normal operation
            ConnectFailureMode::AlwaysFail => {
                // Always fail with connection_failed when buggified
                if buggify!() {
                    tracing::debug!(addr = %addr, "Connection establishment failed (AlwaysFail mode)");
                    sim.note_fault(crate::SimFaultEvent::ConnectFailed {
                        from: self.local_ip.to_string(),
                        to: addr.to_string(),
                        error: format!("{:?}", io::ErrorKind::ConnectionRefused),
                    });
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        "Connection establishment failed (AlwaysFail mode)",
                    ));
                }
            }
            ConnectFailureMode::Probabilistic => {
                // Probabilistic - a buggified connect is refused with
                // `failure_probability`. FDB hangs every other buggified
                // connect forever; that starves a client retrying a fixed peer
                // set, so only a small share of the rest hangs here: the hang
                // is still reached, rarely.
                if buggify!() {
                    if sim_random::<f64>() < failure_probability {
                        // An RST, or an ICMP host unreachable.
                        let kind = if sim_random::<f64>() < HOST_UNREACHABLE_SHARE {
                            crate::assert_reachable!("network: a connect fails host unreachable");
                            io::ErrorKind::HostUnreachable
                        } else {
                            crate::assert_reachable!("network: a connect is refused");
                            io::ErrorKind::ConnectionRefused
                        };
                        tracing::debug!(addr = %addr, ?kind, "Connection establishment failed (Probabilistic mode - error)");
                        sim.note_fault(crate::SimFaultEvent::ConnectFailed {
                            from: self.local_ip.to_string(),
                            to: addr.to_string(),
                            error: format!("{kind:?}"),
                        });
                        return Err(io::Error::new(
                            kind,
                            "Connection establishment failed (Probabilistic mode)",
                        ));
                    }
                    if sim_random::<f64>() < CONNECT_HANG_SHARE {
                        // An unanswered SYN: the connect hangs until the SYN
                        // timeout, then fails with `TimedOut`, as on Linux.
                        // This tests timeout handling in connection retry
                        // logic, and the connect still ends in the quiet tail.
                        tracing::debug!(addr = %addr, "Connection hanging until the SYN timeout (Probabilistic mode - hang)");
                        crate::assert_reachable!("network: a connect hangs until the SYN timeout");
                        sim.note_fault(crate::SimFaultEvent::ConnectHang {
                            from: self.local_ip.to_string(),
                            to: addr.to_string(),
                        });
                        drop(sim);
                        if let Ok(sleep) = self.sim.sleep(SYN_TIMEOUT) {
                            let _ = sleep.await;
                        }
                        return Err(syn_timed_out());
                    }
                }
            }
        }

        // Get connect delay from network configuration and schedule connection event
        let delay = sim.with_network_config(|config| sample_latency(&config.connect_latency));

        // Create a connection pair for bidirectional communication, using this
        // process's real IP as the client's local address (port is irrelevant,
        // only the IP is parsed out) so per-pair chaos can key off it.
        let client_addr = SocketAddr::new(self.local_ip, 0).to_string();
        let (client_id, server_id) = sim.create_connection_pair(&client_addr, addr);
        let mut pending_pair = PendingConnectionPair::new(self.sim.clone(), client_id);

        // FDB SimClogging: fix a permanent per-pair latency at first contact, for
        // both directions. No-op (returns ZERO, no RNG) when max_pair_latency is off.
        let _ = sim.connection_base_latency(client_id);
        let _ = sim.connection_base_latency(server_id);

        sim.network_delay(sim.connect_delay(client_id, delay))
            .map_err(io::Error::other)?
            .await
            .map_err(io::Error::other)?;

        // A full listener parks the connect until an accept actually returns
        // and frees a slot. The guard discards the unpublished pair if the
        // connect is canceled or the listener disappears while it waits.
        let waiter_id = sim.allocate_connect_waiter().map_err(io::Error::other)?;
        PendingConnect {
            sim: self.sim.clone(),
            addr: addr.to_string(),
            server: server_id,
            waiter_id,
            started,
            timeout: None,
        }
        .await?;
        pending_pair.disarm();

        let stream = SimTcpStream::new(self.sim.clone(), client_id);
        Ok(stream)
    }
}

impl DatagramProvider for SimNetworkProvider {
    type UdpSocket = SimUdpSocket;

    /// Bind a UDP socket on the IP of this process, or on the unspecified
    /// address. Unlike a listener, which can have a logical name, a socket
    /// needs an IP: each datagram carries the address it came from.
    #[instrument(skip(self))]
    async fn bind_udp(&self, addr: &str) -> io::Result<Self::UdpSocket> {
        let addr: SocketAddr = addr.parse().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("cannot bind {addr}: it is not an IP address with a port"),
            )
        })?;
        let id = self
            .wait_latency(|config| &config.bind_latency)
            .await?
            .bind_udp(addr, self.local_ip)?;
        Ok(SimUdpSocket::new(self.sim.clone(), id))
    }
}

impl UnixSocketProvider for SimNetworkProvider {
    type UnixStream = SimUnixStream;
    type UnixListener = SimUnixListener;

    #[instrument(skip(self))]
    async fn bind_unix(&self, path: &str) -> io::Result<Self::UnixListener> {
        check_unix_path(path)?;
        let sim = self.wait_latency(|config| &config.bind_latency).await?;
        // The file and the listener appear together, in the poll that returns
        // them: a bind that is dropped before leaves nothing.
        let socket = sim.bind_unix(self.disk_ip, path, self.local_ip)?;
        Ok(SimUnixListener::new(self.sim.clone(), socket))
    }

    #[instrument(skip(self))]
    async fn connect_unix(&self, path: &str) -> io::Result<Self::UnixStream> {
        check_unix_path(path)?;
        let sim = self.wait_latency(|config| &config.connect_latency).await?;
        let id = sim.connect_unix(self.disk_ip, path, self.local_ip)?;
        Ok(SimUnixStream::new(self.sim.clone(), id))
    }

    fn pair_unix(&self) -> io::Result<(Self::UnixStream, Self::UnixStream)> {
        let sim = self
            .sim
            .upgrade()
            .map_err(|_| io::Error::other("simulation shutdown"))?;
        let (left, right) = sim.pair_unix(self.local_ip);
        let stream = |id| SimUnixStream::new(self.sim.clone(), id);
        Ok((stream(left), stream(right)))
    }
}

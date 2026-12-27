//! The owned driver: the accept loop, dialing with backoff, and each
//! session's read, write, handshake and liveness futures.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use futures::channel::mpsc;
use futures::future::Either;
use futures::io::{AsyncRead, AsyncWrite};
use futures::stream::FuturesUnordered;
use futures::{AsyncReadExt, StreamExt};
use moonpool_core::{LocalNetworkProvider, LocalTcpListener, LocalTimeProvider, RandomProvider};

use crate::RpcProviders;

use super::connection::{CloseReason, Connection, read_loop, write_loop};
use super::handle::RpcHandle;
use super::peer::jittered;
use super::sessions::pong;
use super::upgrade::{Acceptor, Connector, Plaintext};
use super::wake_set::WakeSet;
use super::{Command, Listener, SessionUpgrade, Shared, Stream};
use crate::config::RpcConfig;
use crate::protocol::{PROTOCOL_VERSION, decode_message_at};
use crate::stats::{Counters, TaskGuard};

/// The owned RPC runtime: poll [`run`](Self::run) to make progress.
///
/// Dropping it (or the `run` future) is the shutdown: listener, connections,
/// registrations and pending calls go with it. `U` upgrades every session
/// ([`Plaintext`] by default).
pub struct RpcDriver<P: RpcProviders, U = Plaintext> {
    shared: Arc<Shared<P>>,
    commands: mpsc::UnboundedReceiver<Command>,
    listener: Option<Listener<P>>,
    upgrade: Arc<U>,
}

impl<P: RpcProviders, U> std::fmt::Debug for RpcDriver<P, U> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcDriver")
            .field("incarnation", &self.shared.incarnation)
            .field("address", &self.shared.address)
            .finish_non_exhaustive()
    }
}

impl<P: RpcProviders> RpcDriver<P> {
    /// Bind `bind_address` and build a plaintext runtime that serves
    /// endpoints there and can call others.
    ///
    /// # Errors
    ///
    /// `InvalidInput` when the configuration does not validate
    /// ([`RpcConfig::validate`]), the listener's bind error, or
    /// `InvalidData` when the bound address is not a resolved `ip:port`.
    pub async fn listen(
        providers: P,
        bind_address: &str,
        config: RpcConfig,
    ) -> io::Result<(Self, RpcHandle<P>)> {
        Self::listen_with(providers, bind_address, config, Plaintext).await
    }

    /// Build a plaintext runtime that only calls others (it cannot
    /// register).
    ///
    /// # Errors
    ///
    /// `InvalidInput` when the configuration does not validate
    /// ([`RpcConfig::validate`]).
    pub fn client_only(providers: P, config: RpcConfig) -> io::Result<(Self, RpcHandle<P>)> {
        Self::client_only_with(providers, config, Plaintext)
    }
}

impl<P: RpcProviders, U: SessionUpgrade<P>> RpcDriver<P, U> {
    fn build(
        providers: P,
        config: RpcConfig,
        address: Option<SocketAddr>,
        upgrade: U,
    ) -> (Self, RpcHandle<P>) {
        let (sender, commands) = mpsc::unbounded();
        let authenticates_server = Connector::<Stream<P>>::authenticates_server(&upgrade);
        let shared = Shared::new(providers, config, address, sender, authenticates_server);
        let handle = RpcHandle::new(&shared);
        (
            Self {
                shared,
                commands,
                listener: None,
                upgrade: Arc::new(upgrade),
            },
            handle,
        )
    }

    /// Like [`RpcDriver::listen`], upgrading every session with `upgrade`.
    ///
    /// # Errors
    ///
    /// `InvalidInput` when the configuration does not validate, the
    /// listener's bind error, or `InvalidData` when the bound address is not
    /// a resolved `ip:port`.
    pub async fn listen_with(
        providers: P,
        bind_address: &str,
        config: RpcConfig,
        upgrade: U,
    ) -> io::Result<(Self, RpcHandle<P>)> {
        validated(&config)?;
        let listener = providers.network().bind(bind_address).await?;
        let address = match config.advertised_address {
            Some(advertised) => advertised,
            None => listener
                .local_addr()?
                .parse::<SocketAddr>()
                .map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("listener address is not a resolved ip:port: {error}"),
                    )
                })?,
        };
        let (mut driver, handle) = Self::build(providers, config, Some(address), upgrade);
        driver.listener = Some(listener);
        Ok((driver, handle))
    }

    /// Like [`RpcDriver::client_only`], upgrading every session with
    /// `upgrade`.
    ///
    /// # Errors
    ///
    /// `InvalidInput` when the configuration does not validate.
    pub fn client_only_with(
        providers: P,
        config: RpcConfig,
        upgrade: U,
    ) -> io::Result<(Self, RpcHandle<P>)> {
        validated(&config)?;
        Ok(Self::build(providers, config, None, upgrade))
    }

    /// A fresh handle to this runtime.
    #[must_use]
    pub fn handle(&self) -> RpcHandle<P> {
        RpcHandle::new(&self.shared)
    }

    /// Drive the runtime; drop it to shut down at once.
    ///
    /// Completes only when the listener fails fatally (see
    /// [`is_transient_accept_error`]), returning that error; transient accept
    /// errors are retried with bounded backoff on provider time. A
    /// client-only runtime never completes. For a graceful shutdown, keep
    /// polling it next to [`RpcHandle::shutdown`] and drop it once that
    /// resolves.
    pub async fn run(self) -> io::Error {
        let Self {
            shared,
            mut commands,
            listener,
            upgrade,
        } = self;
        // No future is boxed as `dyn Future + Send`: the children keep their
        // concrete types, so `run` is `Send` exactly when the providers'
        // streams and futures are (Tokio, simulation) and still runs where
        // they are not (compio).
        let mut children = FuturesUnordered::new();
        let (accepted_sender, mut accepted) = mpsc::unbounded();
        let mut acceptor = listener
            .map(|listener| Box::pin(accept_loop(Arc::clone(&shared), listener, accepted_sender)));
        // Each source has its own waker, so a session that wakes does not
        // re-poll the listener and the queues: a pass polls only the
        // sources that were woken.
        let wakes = WakeSet::new(4);
        futures::future::poll_fn(|cx| {
            let ready = wakes.begin(cx);
            if ready.has(0)
                && let Some(accepting) = acceptor.as_mut()
                && let Poll::Ready(error) = accepting.as_mut().poll(&mut wakes.context(0))
            {
                acceptor = None;
                return Poll::Ready(error);
            }
            // New work first, so a connection queued by a caller is polled in
            // this same pass.
            let pushed = children.len();
            while ready.has(1)
                && let Poll::Ready(Some(command)) = commands.poll_next_unpin(&mut wakes.context(1))
            {
                match command {
                    Command::Connect(connection, address) => {
                        children.push(Box::pin(Either::Left(drive_outbound(
                            Arc::clone(&shared),
                            Arc::clone(&upgrade),
                            connection,
                            address,
                        ))));
                    }
                    Command::StopAccepting => {
                        // A graceful shutdown began: close the listener.
                        acceptor = None;
                    }
                }
            }
            while ready.has(2)
                && let Poll::Ready(Some((connection, stream))) =
                    accepted.poll_next_unpin(&mut wakes.context(2))
            {
                children.push(Box::pin(Either::Right(drive_inbound(
                    Arc::clone(&shared),
                    Arc::clone(&upgrade),
                    connection,
                    stream,
                ))));
            }
            // Returns Pending once every child is parked (or after its
            // cooperative budget, having scheduled a re-poll). A child pushed
            // in this pass is polled now: pushing one wakes nothing.
            if ready.has(3) || children.len() != pushed {
                while let Poll::Ready(Some(())) = children.poll_next_unpin(&mut wakes.context(3)) {}
            }
            Poll::Pending
        })
        .await
    }
}

/// Whether an accept error is worth retrying.
///
/// Per-connection failures (an aborted or reset handshake), interruptions
/// and resource exhaustion (`EMFILE`/`ENFILE`/`ENOBUFS`, which std reports as
/// uncategorised or `OutOfMemory`) pass: the listener itself is fine, and
/// retrying after a pause is what servers do. A listener that is invalid,
/// unsupported, denied or otherwise broken in a way that will not heal is
/// fatal.
#[must_use]
pub fn is_transient_accept_error(error: &io::Error) -> bool {
    !matches!(
        error.kind(),
        io::ErrorKind::InvalidInput
            | io::ErrorKind::InvalidData
            | io::ErrorKind::Unsupported
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::NotConnected
            | io::ErrorKind::AddrNotAvailable
            | io::ErrorKind::AddrInUse
            | io::ErrorKind::NotFound
    )
}

/// First pause after a transient accept error; doubles up to the maximum.
const ACCEPT_BACKOFF_MIN: Duration = Duration::from_millis(5);
/// Longest pause between accept retries.
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(1);

fn validated(config: &RpcConfig) -> io::Result<()> {
    config
        .validate()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

/// Accept until the listener fails fatally; every admitted stream goes to
/// the driver through `accepted`.
async fn accept_loop<P: RpcProviders>(
    shared: Arc<Shared<P>>,
    listener: Listener<P>,
    accepted: mpsc::UnboundedSender<(Arc<Connection>, Stream<P>)>,
) -> io::Error {
    let _task = TaskGuard::new(&shared.counters);
    let mut backoff = ACCEPT_BACKOFF_MIN;
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                backoff = ACCEPT_BACKOFF_MIN;
                if let Some(connection) = shared.accept(peer) {
                    // The receiver lives in the driver that runs this loop.
                    let _ = accepted.unbounded_send((connection, stream));
                }
            }
            Err(error) if is_transient_accept_error(&error) => {
                Counters::bump(&shared.counters.accept_errors);
                tracing::warn!(%error, ?backoff, "rpc accept failed, retrying");
                // Existing sessions keep running while the listener waits.
                let _ = shared.time().sleep(backoff).await;
                backoff = (backoff * 2).min(ACCEPT_BACKOFF_MAX);
            }
            Err(error) => {
                Counters::bump(&shared.counters.accept_errors);
                tracing::error!(%error, "rpc listener failed fatally");
                return error;
            }
        }
    }
}

async fn drive_outbound<P: RpcProviders, U: SessionUpgrade<P>>(
    shared: Arc<Shared<P>>,
    upgrade: Arc<U>,
    connection: Arc<Connection>,
    address: SocketAddr,
) {
    let _task = TaskGuard::new(&shared.counters);
    // Pace dials to this peer (the reconnect backoff). Calls queue on the
    // connection meanwhile and can still be withdrawn untransmitted.
    let wait = shared.dial_delay(address);
    if !wait.is_zero() {
        Counters::bump(&shared.counters.reconnect_waits);
        let _ = shared.time().sleep(wait).await;
    }
    if connection.is_closed() {
        // Replaced (an accepted session was adopted) while waiting.
        shared.close_connection(&connection, CloseReason::Replaced);
        return;
    }
    Counters::bump(&shared.counters.dials);
    let peer = address.to_string();
    let connect = async {
        let stream = shared.providers.network().connect(&peer).await?;
        Connector::connect(upgrade.as_ref(), stream, &peer).await
    };
    let reason = match shared
        .time()
        .timeout(shared.config.connect_timeout, connect)
        .await
    {
        Ok(Ok((stream, context))) => {
            connection.set_peer_context(context);
            run_session(&shared, &connection, stream).await
        }
        Ok(Err(error)) => CloseReason::ConnectFailed(error.to_string()),
        Err(_) => CloseReason::ConnectFailed("connect timed out".into()),
    };
    shared.close_connection(&connection, reason);
}

async fn drive_inbound<P: RpcProviders, U: SessionUpgrade<P>>(
    shared: Arc<Shared<P>>,
    upgrade: Arc<U>,
    connection: Arc<Connection>,
    stream: Stream<P>,
) {
    let _task = TaskGuard::new(&shared.counters);
    let accept = Acceptor::accept(upgrade.as_ref(), stream, connection.peer());
    let reason = match shared
        .time()
        .timeout(shared.config.handshake_timeout, accept)
        .await
    {
        Ok(Ok((stream, context))) => {
            connection.set_peer_context(context);
            run_session(&shared, &connection, stream).await
        }
        Ok(Err(error)) => CloseReason::Protocol(format!("upgrade failed: {error}")),
        Err(_) => CloseReason::HandshakeTimeout("upgrade"),
    };
    shared.close_connection(&connection, reason);
}

impl<P: RpcProviders> Shared<P> {
    /// The jittered pause before dialing `address` now, recorded as that
    /// peer's latest dial.
    fn dial_delay(&self, address: SocketAddr) -> Duration {
        let draw = self.random().random_ratio();
        let now = self.now();
        let mut state = self.lock();
        state
            .peers
            .get_mut(&address)
            .map_or(Duration::ZERO, |peer| {
                peer.next_dial(now, &self.config.peer, draw)
            })
    }

    fn jitter(&self, duration: Duration) -> Duration {
        jittered(
            duration,
            self.config.peer.jitter_percent,
            self.random().random_ratio(),
        )
    }
}

/// Run the framed session until either direction ends, the peer fails to
/// complete its handshake in time, or the liveness monitor gives up.
async fn run_session<P, S>(
    shared: &Arc<Shared<P>>,
    connection: &Arc<Connection>,
    stream: S,
) -> CloseReason
where
    P: RpcProviders,
    S: AsyncRead + AsyncWrite + Unpin,
{
    Counters::bump(&shared.counters.connections_opened);
    let (reader, writer) = stream.split();
    let batch = shared.config.limits.max_frames_per_batch;
    let mut arrivals = Arrivals::default();
    let read = read_loop(
        connection,
        reader,
        shared.config.max_frame_bytes,
        shared.config.read_chunk_bytes,
        batch,
        |bytes| arrivals.note(shared, connection, bytes),
        |payload| {
            // Before the handshake only a Hello is valid, whose layout every
            // version shares; after it, the negotiated version decides.
            let version = connection
                .peer_hello()
                .map_or(PROTOCOL_VERSION, |hello| hello.version);
            let message = decode_message_at(&payload, version)
                .map_err(|error| CloseReason::Protocol(format!("bad envelope: {error}")))?;
            shared.on_message(connection, message)
        },
    );
    let write = write_loop(
        connection,
        writer,
        batch,
        |call_id, frame| shared.admit_transmit(connection, call_id, frame),
        |bytes| connection.note_sent(shared.now(), bytes),
        // A session closed from this side closes its stream (a TLS
        // close_notify), for at most the handshake budget.
        || async {
            let _ = shared.time().sleep(shared.config.handshake_timeout).await;
        },
    );
    let deadline = handshake_deadline(shared, connection, shared.config.handshake_timeout);
    let liveness = monitor(shared, connection);
    futures::pin_mut!(read, write, deadline, liveness);
    // Each branch has its own waker, so a pass polls only the branches that
    // were woken: a frame that arrives does not re-poll the writer and both
    // timers. Poll the writer first: its first frame is this side's
    // `Hello`, which must leave before the reader can judge the peer's and
    // end the session (every side sends a `Hello`, so both sides see and
    // count a refusal).
    let wakes = WakeSet::new(4);
    futures::future::poll_fn(|cx| {
        let ready = wakes.begin(cx);
        if ready.has(0)
            && let Poll::Ready(reason) = write.as_mut().poll(&mut wakes.context(0))
        {
            return Poll::Ready(reason);
        }
        if ready.has(1)
            && let Poll::Ready(reason) = read.as_mut().poll(&mut wakes.context(1))
        {
            return Poll::Ready(reason);
        }
        if ready.has(2)
            && let Poll::Ready(reason) = deadline.as_mut().poll(&mut wakes.context(2))
        {
            return Poll::Ready(reason);
        }
        if ready.has(3)
            && let Poll::Ready(reason) = liveness.as_mut().poll(&mut wakes.context(3))
        {
            return Poll::Ready(reason);
        }
        Poll::Pending
    })
    .await
}

/// The bytes that bring no unasked pong when no more than these arrive in a
/// ping interval. Pings and pongs alone stay far below it, so two idle
/// runtimes do not answer each other's pongs.
const QUIET_BYTES: usize = 1024;

/// What the reader does for liveness on both sides of the session.
///
/// Every byte that arrives proves the peer alive to this side. The peer
/// needs the same proof while *it* sends: its ping waits behind the bytes
/// that it already gave to the socket, so nothing answers it before a slow
/// link has carried them all. So while a peer sends more than
/// [`QUIET_BYTES`] per `ping_interval`, it gets one pong per interval that it
/// did not ask for. (`FoundationDB` counts the received bytes in the same
/// way, `Peer::bytesReceived`, and has no answer for the sending side.)
#[derive(Default)]
struct Arrivals {
    /// When the current interval began.
    since: Duration,
    /// The bytes that arrived in it.
    bytes: usize,
}

impl Arrivals {
    fn note<P: RpcProviders>(&mut self, shared: &Shared<P>, connection: &Connection, bytes: usize) {
        let now = shared.now();
        connection.note_received(now, bytes);
        self.bytes = self.bytes.saturating_add(bytes);
        if now.saturating_sub(self.since) < shared.config.peer.ping_interval {
            return;
        }
        if self.bytes > QUIET_BYTES && connection.is_established() {
            pong(connection, 0);
        }
        *self = Self {
            since: now,
            bytes: 0,
        };
    }
}

/// Resolves only if the peer's `Hello` has not arrived within `timeout`.
async fn handshake_deadline<P: RpcProviders>(
    shared: &Arc<Shared<P>>,
    connection: &Arc<Connection>,
    timeout: Duration,
) -> CloseReason {
    let _ = shared.time().sleep(timeout).await;
    if !connection.is_established() {
        return CloseReason::HandshakeTimeout("hello");
    }
    futures::future::pending().await
}

/// The session's liveness and idleness (`FoundationDB`'s
/// `connectionMonitor`): every jittered ping interval, close the session
/// if it sat idle long enough; on a selected connection, send a ping and
/// fail the session if not one byte arrives within the ping timeout. A
/// frame larger than the link carries in that time keeps its session: its
/// bytes count as they arrive.
async fn monitor<P: RpcProviders>(
    shared: &Arc<Shared<P>>,
    connection: &Arc<Connection>,
) -> CloseReason {
    let policy = &shared.config.peer;
    loop {
        let _ = shared
            .time()
            .sleep(shared.jitter(policy.ping_interval))
            .await;
        if connection.is_closed() {
            return closed_from_this_side(shared, CloseReason::Local).await;
        }
        if !connection.is_established() {
            continue;
        }
        if shared.close_if_idle(connection) {
            return closed_from_this_side(shared, CloseReason::Idle).await;
        }
        if connection.peer_address().is_none()
            && connection.silent_for(shared.now()) < policy.inbound_idle_timeout
        {
            // Served only: the dialer pings us, and idleness reaps it once
            // nothing is owed. But a dialer silent for the inbound idle
            // timeout while replies or streams are still owed to it has
            // vanished behind a half-open session: probe it ourselves and
            // fail the session if nothing answers (`FoundationDB`'s
            // `connectionMonitor` for incoming connections), so the work
            // owed to it is released instead of waiting forever.
            continue;
        }
        if moonpool_buggify::buggify_with_prob!(0.1) {
            // A wakeup with nothing changed: every failure-monitor wait
            // re-checks its condition, so none may resolve on it.
            Counters::bump(&shared.counters.injected_spurious_wakeups);
            shared.watch().notify();
        }
        let before = connection.received();
        shared.ping(connection);
        let _ = shared.time().sleep(policy.ping_timeout).await;
        if connection.is_closed() {
            return closed_from_this_side(shared, CloseReason::Local).await;
        }
        if connection.received() == before {
            tracing::debug!(peer = %connection.peer(), "rpc ping timed out");
            return CloseReason::PingTimeout;
        }
    }
}

/// The session was closed from this side (idle, replaced, shutdown): the
/// writer sees it, closes the stream in order (a TLS `close_notify`) and
/// ends the session. This waits for that, and ends the session as `reason`
/// only if the writer is stuck past the handshake budget, the bound the
/// writer itself gives the close. The connection keeps the reason recorded
/// first either way.
async fn closed_from_this_side<P: RpcProviders>(
    shared: &Arc<Shared<P>>,
    reason: CloseReason,
) -> CloseReason {
    let _ = shared.time().sleep(shared.config.handshake_timeout).await;
    reason
}

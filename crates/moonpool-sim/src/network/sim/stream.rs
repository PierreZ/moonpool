use super::{
    AcceptWaiterId, CloseReason, NetworkDelay,
    types::{ConnectionId, ListenerId},
};
use crate::{StreamReadiness, TcpListenerTrait, WeakSimWorld};
use futures::io::{AsyncRead, AsyncWrite};
use std::{
    future::Future,
    io::{self, IoSlice},
    pin::Pin,
    task::{Context, Poll},
};
use tracing::instrument;

/// Create an `io::Error` for simulation shutdown.
///
/// Used when the simulation world has been dropped but socket operations are still attempted.
pub(super) fn sim_shutdown_error() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "simulation shutdown")
}

/// Create an `io::Error` for random connection failure (chaos injection).
fn random_connection_failure_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionReset,
        "Random connection failure (explicit)",
    )
}

/// Create an `io::Error` for aborted connection (RST).
fn connection_aborted_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionReset,
        "Connection was aborted (RST)",
    )
}

/// Simulated TCP stream that implements async read/write operations.
///
/// `SimTcpStream` provides a realistic simulation of TCP socket behavior by implementing
/// the `AsyncRead` and `AsyncWrite` traits. It interfaces with the simulation event system
/// to provide ordered, reliable data delivery with configurable network delays.
///
/// ## Architecture Overview
///
/// Each `SimTcpStream` represents one endpoint of a TCP connection:
///
/// ```text
/// Application Layer          SimTcpStream Layer          Simulation Layer
/// ─────────────────          ──────────────────          ─────────────────
///                                                        
/// stream.write_all(data) ──► poll_write(data) ────────► buffer_send(data)
///                                                        └─► ProcessSendBuffer event
///                                                            └─► in-flight queue
///                                                                └─► Delivery event
///                                                                    └─► peer receive_buffer
///
/// stream.read(buf) ◄────── poll_read(buf) ◄──────────── receive_buffer
///                          │                           └─► waker registration
///                          └─► Poll::Pending/Ready
/// ```
///
/// ## TCP Semantics Implemented
///
/// This implementation provides the core TCP guarantees required for realistic simulation:
///
/// ### 1. Reliable Delivery
/// - All written data will eventually be delivered to the paired connection
/// - No data loss (unless explicitly simulated via fault injection)
/// - Delivery confirmation through the event system
///
/// ### 2. Ordered Delivery (FIFO)
/// - Messages written first will arrive first at the destination
/// - Achieved through per-connection send buffering
/// - Critical for protocols that depend on message ordering
///
/// ### 3. Flow Control
/// - Read operations block (`Poll::Pending`) when no data is available
/// - Each direction has an end-to-end byte window
///   ([`NetworkConfiguration::tcp_send_window_bytes`](crate::NetworkConfiguration::tcp_send_window_bytes)):
///   a write accepts at most what the window has left (a short write when
///   some room remains) and parks when it has none
/// - The window is taken when the write is accepted and returned only when
///   the *peer's application reads* the bytes, so a slow reader backs the
///   writer up through the send queue, the flight and the peer's receive
///   buffer alike; a direction that stops delivering (partition, black hole)
///   fills its window and blocks instead of accepting data forever
/// - A parked writer is woken by the peer's read, or by the connection
///   failing (an abort wakes it to the error; it is never left waiting on a
///   destroyed connection)
///
/// ## Usage Examples
///
/// Provides async read/write operations for client and server connections.
///
/// ## Performance Characteristics
///
/// - **Write Latency**: O(1) while the window has room
/// - **Read Latency**: `O(network_delay)` - depends on simulation configuration
/// - **Memory Usage**: `O(buffered_data)` - proportional to unread data
/// - **CPU Overhead**: Minimal - leverages efficient event system
///
/// ## Connection Lifecycle
///
/// 1. **Creation**: Stream created with reference to simulation and connection ID
/// 2. **Active Phase**: Read/write operations interact with simulation buffers
/// 3. **Data Transfer**: Asynchronous event processing handles network simulation
/// 4. **Termination**: Stream dropped when connection ends (automatic cleanup)
///
/// ## Thread Safety
///
/// `SimTcpStream` is `Send + Sync + Unpin + 'static` via its `Arc<RwLock<…>>`
/// backed `WeakSimWorld` handle. The simulation runtime itself runs on a
/// single OS thread (`new_current_thread().build()`), but the stream type
/// satisfies Send-bounded traits so it composes naturally with
/// `tokio::spawn`, hyper/reqwest connectors, and customer code that uses
/// `Arc<RwLock<…>>` / `DashMap` / `Arc<AtomicBool>`.
pub struct SimTcpStream {
    /// Weak reference to the simulation world.
    ///
    /// Uses `WeakSimWorld` to avoid circular references while allowing the stream
    /// to detect if the simulation has been dropped. Operations return errors
    /// gracefully if the simulation is no longer available.
    sim: WeakSimWorld,

    /// Unique identifier for this connection within the simulation.
    ///
    /// This ID corresponds to a `ConnectionState` entry in the simulation's
    /// connection table. Used to route read/write operations to the correct
    /// connection buffers and waker registrations.
    connection_id: ConnectionId,

    /// Whether the last read waited, or found fewer bytes than it asked for.
    /// Until then the stream claims to be ready to read, see
    /// [`StreamReadiness`].
    drained: bool,

    /// Whether a write found the window too small for its bytes. The stream is
    /// then ready to write again once the window is free enough.
    window_filled: bool,
}

impl SimTcpStream {
    /// Create a new simulated TCP stream
    pub(crate) fn new(sim: WeakSimWorld, connection_id: ConnectionId) -> Self {
        Self {
            sim,
            connection_id,
            drained: false,
            window_filled: false,
        }
    }

    /// Get the connection ID (for test introspection and chaos injection)
    #[must_use]
    pub fn connection_id(&self) -> ConnectionId {
        self.connection_id
    }

    /// Returns `true`: `SimTcpStream` implements an efficient vectored write that
    /// records each `IoSlice` as its own ordered delivery event, so the chaos pack
    /// can act on individual segments.
    #[must_use]
    pub fn is_write_vectored(&self) -> bool {
        true
    }

    /// Run the closure checks that precede backpressure for a write.
    ///
    /// Returns `Some(poll)` to short-circuit, `None` to proceed.
    fn write_guard_pre_backpressure(
        &self,
        sim: &crate::sim::SimWorld,
    ) -> Option<Poll<Result<usize, io::Error>>> {
        // A reset also shuts the send side, so it is asked first: a kernel
        // reports the reset, not the shutdown. (A reset behind the peer's FIN
        // shuts the send side alone, and reads as `BrokenPipe` below.)
        if sim.close_reason(self.connection_id) == CloseReason::Aborted {
            return Some(Poll::Ready(Err(connection_aborted_error())));
        }

        // The application shut the send side or closed the connection, or a
        // cut took the send side.
        if sim.is_send_closed(self.connection_id) {
            return Some(Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Connection send side closed",
            ))));
        }

        None
    }

    /// Note whether a write filled the window, for
    /// [`StreamReadiness::poll_write_ready`].
    fn note_window(&mut self, sim: &crate::sim::SimWorld, filled: bool) {
        let still_filled = self.window_filled && !sim.has_send_room(self.connection_id);
        self.window_filled = still_filled || filled;
    }

    /// Run the write-clog checks after the backpressure decision and before
    /// any chaos roll: a clogged write is a no-progress poll and draws
    /// nothing.
    ///
    /// Returns `Some(poll)` to short-circuit, `None` to proceed.
    fn write_guard_clog(
        &self,
        sim: &crate::sim::SimWorld,
        cx: &mut Context<'_>,
    ) -> Option<Poll<Result<usize, io::Error>>> {
        if sim.is_write_clogged(self.connection_id) {
            // Already clogged, register waker and return Pending
            if !sim.register_clog_waker(self.connection_id, cx.waker()) {
                return Some(Poll::Ready(Err(sim_shutdown_error())));
            }
            return Some(Poll::Pending);
        }

        None
    }
}

impl Drop for SimTcpStream {
    fn drop(&mut self) {
        if let Ok(sim) = self.sim.upgrade() {
            tracing::debug!(
                "SimTcpStream dropping, closing connection {}",
                self.connection_id.0
            );
            sim.close_connection(self.connection_id);
            sim.release_connection(self.connection_id);
        }
    }
}

impl AsyncRead for SimTcpStream {
    #[instrument(level = "trace", skip(self, cx, buf))]
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        tracing::trace!(
            "SimTcpStream::poll_read called on connection_id={}",
            self.connection_id.0
        );
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        self.drained = true;

        let sim = self.sim.upgrade().map_err(|_| sim_shutdown_error())?;

        // `is_recv_closed` includes fully closed connections. Preserve the
        // stronger RST signal before treating an asymmetrically closed receive
        // side as EOF.
        if sim.is_connection_closed(self.connection_id)
            && sim.close_reason(self.connection_id) == CloseReason::Aborted
        {
            return Poll::Ready(Err(connection_aborted_error()));
        }

        // A receive side that a random close cut is reset: the unread bytes
        // are gone, so the read is an error, never an EOF that would let a
        // protocol framing by EOF take a cut message as complete.
        if let Some(result) = Self::recv_closed_result(&sim, self.connection_id) {
            return Poll::Ready(result);
        }

        // Check for read clogging (symmetric with write clogging)
        if sim.is_read_clogged(self.connection_id) {
            // Already clogged, register waker and return Pending
            if !sim.register_read_clog_waker(self.connection_id, cx.waker()) {
                return Poll::Ready(Err(sim_shutdown_error()));
            }
            return Poll::Pending;
        }

        // A parked read is not an I/O operation yet. In particular, do not
        // consume simulation entropy merely because an executor polls h2 again
        // while the socket still has no data. Poll counts are not semantic and
        // may vary independently of the simulated execution.
        if !sim.has_readable_data(self.connection_id) {
            return Self::poll_read_no_data(&sim, self.connection_id, cx, buf);
        }

        // Random close chaos injection (FDB rollRandomClose pattern). Sample
        // only once the read can make progress, so a no-data `Poll::Pending`
        // cannot shift the global simulation RNG stream.
        if let Some(true) = sim.roll_random_close(self.connection_id) {
            return Poll::Ready(Err(random_connection_failure_error()));
        }
        // The black hole rolls beside the close, under the same progress
        // rule, on its own coin. It changes nothing about this operation.
        sim.roll_black_hole(self.connection_id);
        if sim.is_connection_closed(self.connection_id)
            && sim.close_reason(self.connection_id) == CloseReason::Aborted
        {
            return Poll::Ready(Err(connection_aborted_error()));
        }
        if let Some(result) = Self::recv_closed_result(&sim, self.connection_id) {
            return Poll::Ready(result);
        }

        // Try to read from connection's receive buffer first
        // We should be able to read buffered data even if connection is currently cut
        let bytes_read = sim
            .read_from_connection(self.connection_id, buf)
            .map_err(|e| io::Error::other(format!("read error: {e}")))?;

        tracing::trace!(
            "SimTcpStream::poll_read connection_id={} read {} bytes",
            self.connection_id.0,
            bytes_read
        );

        debug_assert!(bytes_read > 0, "readable connection returned no bytes");
        self.drained = bytes_read < buf.len();
        tracing::trace!(
            "SimTcpStream::poll_read connection_id={} returning data: '{}'",
            self.connection_id.0,
            String::from_utf8_lossy(&buf[..bytes_read.min(20)])
        );
        Poll::Ready(Ok(bytes_read))
    }
}

impl SimTcpStream {
    /// Handle the `poll_read` branch where no buffered data is currently
    /// available. Checks for graceful FIN or abort, then registers a
    /// read waker and rechecks the buffer to avoid races.
    fn poll_read_no_data(
        sim: &crate::sim::SimWorld,
        connection_id: crate::network::sim::ConnectionId,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        // No data available - check if connection has received FIN or is closed.
        if let Some(result) = Self::read_terminal_result(sim, connection_id) {
            return Poll::Ready(result);
        }
        // Register for notification when data arrives, then re-check for race.
        tracing::trace!(
            "SimTcpStream::poll_read connection_id={} no data, registering waker",
            connection_id.0
        );
        if !sim.register_read_waker(connection_id, cx.waker()) {
            return Poll::Ready(Err(sim_shutdown_error()));
        }

        let bytes_read = sim
            .read_from_connection(connection_id, buf)
            .map_err(|e| io::Error::other(format!("recheck read error: {e}")))?;

        if bytes_read > 0 {
            return Poll::Ready(Ok(bytes_read));
        }

        // Final check after waker registration.
        if let Some(result) = Self::read_terminal_result(sim, connection_id) {
            return Poll::Ready(result);
        }
        Poll::Pending
    }

    /// The read result of a closed receive side: `Ok(0)` after this side's
    /// own close, `ConnectionReset` when a random close cut the receive side
    /// (its unread bytes were discarded, as an RST does), `None` when the
    /// receive side is open.
    fn recv_closed_result(
        sim: &crate::sim::SimWorld,
        connection_id: ConnectionId,
    ) -> Option<io::Result<usize>> {
        if !sim.is_recv_closed(connection_id) {
            return None;
        }
        if sim.is_connection_closed(connection_id) {
            return Some(Ok(0));
        }
        crate::assert_reachable!("network: a read meets a receive side that a random close reset");
        Some(Err(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "Random connection failure: receive side reset",
        )))
    }

    /// Return the result of a terminal receive state, if the connection reached one.
    fn read_terminal_result(
        sim: &crate::sim::SimWorld,
        connection_id: ConnectionId,
    ) -> Option<io::Result<usize>> {
        if sim.is_remote_fin_received(connection_id) {
            tracing::info!(
                "SimTcpStream::poll_read connection_id={} remote FIN received, returning EOF",
                connection_id.0
            );
            return Some(Ok(0));
        }
        if !sim.is_connection_closed(connection_id) {
            return None;
        }
        if sim.close_reason(connection_id) == CloseReason::Aborted {
            tracing::info!(
                "SimTcpStream::poll_read connection_id={} was aborted (RST)",
                connection_id.0
            );
            return Some(Err(connection_aborted_error()));
        }
        tracing::info!(
            "SimTcpStream::poll_read connection_id={} closed gracefully (FIN)",
            connection_id.0
        );
        Some(Ok(0))
    }
}

impl AsyncWrite for SimTcpStream {
    #[instrument(level = "trace", skip(self, cx, buf))]
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        let sim = self.sim.upgrade().map_err(|_| sim_shutdown_error())?;

        if let Some(poll) = self.write_guard_pre_backpressure(&sim) {
            return poll;
        }

        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        // Match write(2): accept a short write when some window remains and
        // park only when the window has no room at all. The window is
        // end-to-end (queued + in flight + unread at the peer), so this is
        // where a slow reader shows up as backpressure.
        let available = sim.available_send_bytes(self.connection_id);
        self.note_window(&sim, buf.len() > available);
        if available == 0 {
            tracing::debug!(
                "SimTcpStream::poll_write connection_id={} window full (needed={}), waiting",
                self.connection_id.0,
                buf.len()
            );
            if !sim.register_send_buffer_waker(self.connection_id, cx.waker()) {
                return Poll::Ready(Err(sim_shutdown_error()));
            }
            return Poll::Pending;
        }

        // A full window or a write clog makes this a no-progress poll, not
        // a fresh I/O operation. Roll random-close chaos only once the write
        // can make progress, so repolls (a `select!` loop, a parked writer)
        // cannot perturb deterministic replay.
        if let Some(poll) = self.write_guard_clog(&sim, cx) {
            return poll;
        }
        if let Some(true) = sim.roll_random_close(self.connection_id) {
            return Poll::Ready(Err(random_connection_failure_error()));
        }
        // The black hole rolls beside the close, under the same progress
        // rule, on its own coin. It changes nothing about this operation.
        sim.roll_black_hole(self.connection_id);
        if let Some(poll) = self.write_guard_pre_backpressure(&sim) {
            return poll;
        }

        // Use buffered send to maintain TCP ordering.
        let accepted = buf.len().min(available);
        let accepted_data = &buf[..accepted];
        tracing::trace!(
            "SimTcpStream::poll_write buffering {} bytes: '{}' for ordered delivery",
            accepted,
            String::from_utf8_lossy(&accepted_data[..accepted.min(20)])
        );

        // Buffer the data for ordered processing instead of direct event scheduling
        sim.buffer_send(self.connection_id, accepted_data.to_vec())
            .map_err(|e| io::Error::other(format!("buffer send error: {e}")))?;

        Poll::Ready(Ok(accepted))
    }

    #[instrument(level = "trace", skip(self, cx, bufs))]
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<Result<usize, io::Error>> {
        let sim = self.sim.upgrade().map_err(|_| sim_shutdown_error())?;

        if let Some(poll) = self.write_guard_pre_backpressure(&sim) {
            return poll;
        }

        let total: usize = bufs.iter().map(|slice| slice.len()).sum();
        if total == 0 {
            return Poll::Ready(Ok(0));
        }

        // writev(2) partial-accept semantics: if there's SOME room, accept what
        // fits and report a short count; only block when there is NO room at all.
        let available = sim.available_send_bytes(self.connection_id);
        self.note_window(&sim, available == 0);
        if available == 0 {
            if !sim.register_send_buffer_waker(self.connection_id, cx.waker()) {
                return Poll::Ready(Err(sim_shutdown_error()));
            }
            return Poll::Pending;
        }

        // Same progress rule as `poll_write`: a clogged write draws nothing.
        if let Some(poll) = self.write_guard_clog(&sim, cx) {
            return poll;
        }
        if let Some(true) = sim.roll_random_close(self.connection_id) {
            return Poll::Ready(Err(random_connection_failure_error()));
        }
        // The black hole rolls beside the close, under the same progress
        // rule, on its own coin. It changes nothing about this operation.
        sim.roll_black_hole(self.connection_id);
        if let Some(poll) = self.write_guard_pre_backpressure(&sim) {
            return poll;
        }

        let accepted = total.min(available);

        // Buffer each IoSlice as its own ordered delivery event, truncating the
        // boundary slice when `accepted < total`. Skip empty slices so they do not
        // create empty delivery events.
        let mut remaining = accepted;
        for slice in bufs {
            if remaining == 0 {
                break;
            }
            if slice.is_empty() {
                continue;
            }
            let take = remaining.min(slice.len());
            sim.buffer_send(self.connection_id, slice[..take].to_vec())
                .map_err(|e| io::Error::other(format!("buffer send error: {e}")))?;
            remaining -= take;
        }

        Poll::Ready(Ok(accepted))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        let sim = self.sim.upgrade().map_err(|_| sim_shutdown_error())?;

        // `AsyncWrite::close` is a *write* shutdown, as the production
        // provider's compat wrapper maps it onto tokio's `poll_shutdown`
        // (`shutdown(SHUT_WR)`): the FIN goes out behind the queued bytes and
        // the read half stays open, so an EOF-delimited request still gets
        // its reply. Dropping the stream is what closes the connection.
        tracing::debug!(
            "SimTcpStream::poll_close shutting down the send side of connection {}",
            self.connection_id.0
        );
        sim.shutdown_send(self.connection_id);

        Poll::Ready(Ok(()))
    }
}

/// Answers from the conditions that `poll_read` and `poll_write` check, in the
/// same order, but it is not an I/O operation: it takes no byte and rolls no
/// chaos, so polling it more or less often does not change what a seed does.
///
/// Both answers follow Tokio 1.55 on Linux where they differ from what the
/// operation would do, because code that takes the answer for a promise must
/// break here too:
///
/// - A stream says that it is ready to read until a read waits, or finds fewer
///   bytes than it asked for. A new stream says so with nothing to read, and so
///   does one whose last read filled its buffer.
/// - A window that a write found too small is ready to write again once a third
///   of it is free, the mark at which `epoll` reports the socket and a parked
///   writer wakes. A write tried before that still takes what fits. A vectored
///   write that is cut short does not count: only one that waits does.
impl StreamReadiness for SimTcpStream {
    fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let id = self.connection_id;
        let sim = self.sim.upgrade().map_err(|_| sim_shutdown_error())?;
        // Whatever closed the receive side, a read says so at once.
        if !self.drained || sim.is_recv_closed(id) {
            return Poll::Ready(Ok(()));
        }
        if sim.is_read_clogged(id) {
            if !sim.register_read_clog_waker(id, cx.waker()) {
                return Poll::Ready(Err(sim_shutdown_error()));
            }
            return Poll::Pending;
        }
        if sim.has_readable_data(id) || sim.is_remote_fin_received(id) {
            return Poll::Ready(Ok(()));
        }
        if !sim.register_read_waker(id, cx.waker()) {
            return Poll::Ready(Err(sim_shutdown_error()));
        }
        Poll::Pending
    }

    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let id = self.connection_id;
        let sim = self.sim.upgrade().map_err(|_| sim_shutdown_error())?;
        if sim.is_send_closed(id) {
            return Poll::Ready(Ok(()));
        }
        if self.window_filled && !sim.has_send_room(id) {
            if !sim.register_send_buffer_waker(id, cx.waker()) {
                return Poll::Ready(Err(sim_shutdown_error()));
            }
            return Poll::Pending;
        }
        if sim.is_write_clogged(id) {
            if !sim.register_clog_waker(id, cx.waker()) {
                return Poll::Ready(Err(sim_shutdown_error()));
            }
            return Poll::Pending;
        }
        Poll::Ready(Ok(()))
    }
}

/// Future representing an accept operation
pub struct AcceptFuture {
    sim: WeakSimWorld,
    local_addr: String,
    listener_id: ListenerId,
    reserved: Option<ConnectionId>,
    delay: Option<NetworkDelay>,
    waiter_id: Option<AcceptWaiterId>,
}

impl Future for AcceptFuture {
    type Output = io::Result<(SimTcpStream, String)>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Ok(sim) = self.sim.upgrade() else {
            return Poll::Ready(Err(sim_shutdown_error()));
        };
        if !sim.listener_matches(&self.local_addr, self.listener_id) {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "listener closed before accept completed",
            )));
        }
        if self.waiter_id.is_none() {
            let id = match sim.allocate_accept_waiter() {
                Ok(id) => id,
                Err(error) => return Poll::Ready(Err(io::Error::other(error))),
            };
            self.waiter_id = Some(id);
        }
        if self.reserved.is_none() {
            let Some(waiter_id) = self.waiter_id else {
                return Poll::Ready(Err(io::Error::other("accept waiter missing")));
            };
            let connection_id =
                match sim.poll_accept(&self.local_addr, waiter_id, cx.waker().clone()) {
                    Ok(Some(connection_id)) => connection_id,
                    Ok(None) => return Poll::Pending,
                    Err(error) => return Poll::Ready(Err(io::Error::other(error))),
                };
            // The latency was drawn when the connection entered the
            // backlog; wait out only what is left of it, so an accept that a
            // `select!` drops and re-creates never restarts the clock (#210).
            let remaining = sim.accept_remaining(connection_id);
            if !remaining.is_zero() {
                match sim.network_delay(remaining) {
                    Ok(operation) => self.delay = Some(operation),
                    Err(error) => return Poll::Ready(Err(io::Error::other(error))),
                }
            }
            self.reserved = Some(connection_id);
        }

        if let Some(waiter_id) = self.waiter_id {
            sim.refresh_accept_reservation_waker(waiter_id, cx.waker().clone());
        }

        if self.reserved.is_some_and(|id| sim.is_connection_closed(id)) {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "pending connection aborted before accept completed",
            )));
        }

        if let Some(delay) = self.delay.as_mut() {
            match Pin::new(delay).poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(io::Error::other(error))),
                Poll::Ready(Ok(())) => {}
            }
            self.delay.take();
        }
        let Some(connection_id) = self.reserved.take() else {
            return Poll::Ready(Err(io::Error::other("accept reservation missing")));
        };
        if sim.is_connection_closed(connection_id) {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "listener or pending connection closed before accept completed",
            )));
        }
        let Some(waiter_id) = self.waiter_id else {
            return Poll::Ready(Err(io::Error::other("accept waiter missing")));
        };
        sim.complete_accept(waiter_id);

        // FDB Pattern (sim2.actor.cpp:1149-1175):
        // Return the synthesized ephemeral peer address, not the client's real address.
        // This simulates real TCP where servers see client ephemeral ports.
        let peer_addr = sim
            .connection_peer_address(connection_id)
            .unwrap_or_else(|| "unknown:0".to_string());

        let stream = SimTcpStream::new(self.sim.clone(), connection_id);
        Poll::Ready(Ok((stream, peer_addr)))
    }
}

impl Drop for AcceptFuture {
    fn drop(&mut self) {
        self.delay.take();
        if let Ok(sim) = self.sim.upgrade()
            && let Some(waiter_id) = self.waiter_id.take()
        {
            sim.cancel_accept(&self.local_addr, waiter_id);
        }
    }
}

/// Simulated TCP listener
pub struct SimTcpListener {
    sim: WeakSimWorld,
    local_addr: String,
    id: ListenerId,
}

impl SimTcpListener {
    /// Create a new simulated TCP listener
    pub(crate) fn new(sim: WeakSimWorld, local_addr: String, id: ListenerId) -> Self {
        Self {
            sim,
            local_addr,
            id,
        }
    }
}

impl Drop for SimTcpListener {
    fn drop(&mut self) {
        // Dropping the socket releases the address: later binds succeed and
        // later connects are refused, as with a real listener.
        if let Ok(sim) = self.sim.upgrade() {
            sim.unbind_listener(self.id);
        }
    }
}

impl TcpListenerTrait for SimTcpListener {
    type TcpStream = SimTcpStream;

    #[instrument(skip(self))]
    async fn accept(&self) -> io::Result<(Self::TcpStream, String)> {
        AcceptFuture {
            sim: self.sim.clone(),
            local_addr: self.local_addr.clone(),
            listener_id: self.id,
            reserved: None,
            delay: None,
            waiter_id: None,
        }
        .await
    }

    fn local_addr(&self) -> io::Result<String> {
        Ok(self.local_addr.clone())
    }
}

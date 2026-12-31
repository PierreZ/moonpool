//! Networking: [`NetworkProvider`] and [`TcpListenerTrait`], with
//! [`TokioNetworkProvider`] for production, and their local (non-`Send`)
//! forms [`LocalNetworkProvider`] and [`LocalTcpListener`] for
//! thread-per-core runtimes.
//!
//! Streams implement the runtime-neutral `futures::io::AsyncRead` and
//! `AsyncWrite` traits, so protocol code (and hyper, tonic and moonpool-rpc
//! on top of it) never names a runtime. In simulation,
//! `moonpool_sim::SimNetworkProvider` delivers bytes through a simulated
//! network with latency, partitions, clogs, bit flips, random closes and
//! connect failures, all drawn from the seed.
//!
//! ```rust
//! use moonpool_core::{NetworkProvider, TcpListenerTrait};
//!
//! /// Accept one connection and return the peer's address.
//! async fn accept_one<N: NetworkProvider>(network: &N, addr: &str) -> std::io::Result<String> {
//!     let listener = network.bind(addr).await?;
//!     let (_stream, peer) = listener.accept().await?;
//!     Ok(peer)
//! }
//! ```

use futures::io::{AsyncRead, AsyncWrite};
use std::io;
use std::task::{Context, Poll};
#[cfg(feature = "tokio-providers")]
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt};

/// Provider trait for creating TCP connections and listeners.
///
/// Addresses are `host:port` strings. Production uses
/// [`TokioNetworkProvider`]. Simulation uses `moonpool_sim::SimNetworkProvider`,
/// where each simulated process has its own IP. The provider is cheap to
/// clone and share between components.
///
/// A `write` that returned may still wait in a buffer of the stream: call
/// `flush` before you wait for the answer.
pub trait NetworkProvider: Clone + Send + Sync + 'static {
    /// The TCP stream type for this provider.
    type TcpStream: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    /// The TCP listener type for this provider.
    type TcpListener: TcpListenerTrait<TcpStream = Self::TcpStream> + 'static;

    /// Create a TCP listener bound to the given address.
    fn bind(
        &self,
        addr: &str,
    ) -> impl std::future::Future<Output = io::Result<Self::TcpListener>> + Send;

    /// Connect to a remote address.
    fn connect(
        &self,
        addr: &str,
    ) -> impl std::future::Future<Output = io::Result<Self::TcpStream>> + Send;
}

/// Trait for TCP listeners that can accept connections.
pub trait TcpListenerTrait: Send + Sync + 'static {
    /// The TCP stream type that this listener produces.
    type TcpStream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// Accept a single incoming connection.
    fn accept(
        &self,
    ) -> impl std::future::Future<Output = io::Result<(Self::TcpStream, String)>> + Send;

    /// Get the local address this listener is bound to.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if the local address cannot be retrieved
    /// from the underlying listener.
    fn local_addr(&self) -> io::Result<String>;
}

/// Local (non-`Send`) form of [`NetworkProvider`], for thread-per-core
/// runtimes whose sockets and futures cannot leave their thread.
///
/// The same contract as [`NetworkProvider`] without any `Send` or `Sync`
/// bound: not on the provider, not on its stream type, not on the futures
/// [`bind`](Self::bind) and [`connect`](Self::connect) return. Every
/// [`NetworkProvider`] implements it through a blanket impl, so the Tokio and
/// simulated providers get it for free; a thread-per-core backend implements
/// only this trait.
///
/// Code generic over this trait runs on every backend, and when the backend
/// is `Send` (Tokio, the simulator) the futures it builds are `Send` too:
/// the auto traits of the concrete future leak through the generic code.
///
/// A concrete [`NetworkProvider`] has both traits' methods under the same
/// names. With both traits in scope, `network.bind(..)` is ambiguous: import
/// one trait per module, or call `LocalNetworkProvider::bind(&network, ..)`.
pub trait LocalNetworkProvider: Clone + 'static {
    /// The TCP stream type for this provider.
    type TcpStream: AsyncRead + AsyncWrite + Unpin + 'static;
    /// The TCP listener type for this provider.
    type TcpListener: LocalTcpListener<TcpStream = Self::TcpStream> + 'static;

    /// Create a TCP listener bound to the given address. See
    /// [`NetworkProvider::bind`].
    fn bind(&self, addr: &str) -> impl std::future::Future<Output = io::Result<Self::TcpListener>>;

    /// Connect to a remote address. See [`NetworkProvider::connect`].
    fn connect(&self, addr: &str)
    -> impl std::future::Future<Output = io::Result<Self::TcpStream>>;
}

/// Local (non-`Send`) form of [`TcpListenerTrait`].
///
/// The same contract without any `Send` or `Sync` bound. Every
/// [`TcpListenerTrait`] implements it through a blanket impl. As with
/// [`LocalNetworkProvider`], a concrete listener has both traits' methods
/// under the same names: import one trait per module, or call
/// `LocalTcpListener::accept(&listener)`.
pub trait LocalTcpListener: 'static {
    /// The TCP stream type that this listener produces.
    type TcpStream: AsyncRead + AsyncWrite + Unpin + 'static;

    /// Accept a single incoming connection. See [`TcpListenerTrait::accept`].
    fn accept(&self) -> impl std::future::Future<Output = io::Result<(Self::TcpStream, String)>>;

    /// Get the local address this listener is bound to. See
    /// [`TcpListenerTrait::local_addr`].
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if the local address cannot be retrieved
    /// from the underlying listener.
    fn local_addr(&self) -> io::Result<String>;
}

impl<N: NetworkProvider> LocalNetworkProvider for N {
    type TcpStream = N::TcpStream;
    type TcpListener = N::TcpListener;

    fn bind(&self, addr: &str) -> impl std::future::Future<Output = io::Result<Self::TcpListener>> {
        NetworkProvider::bind(self, addr)
    }

    fn connect(
        &self,
        addr: &str,
    ) -> impl std::future::Future<Output = io::Result<Self::TcpStream>> {
        NetworkProvider::connect(self, addr)
    }
}

impl<L: TcpListenerTrait> LocalTcpListener for L {
    type TcpStream = L::TcpStream;

    fn accept(&self) -> impl std::future::Future<Output = io::Result<(Self::TcpStream, String)>> {
        TcpListenerTrait::accept(self)
    }

    fn local_addr(&self) -> io::Result<String> {
        TcpListenerTrait::local_addr(self)
    }
}

/// Whether a stream is ready, asked without moving a byte.
///
/// Code that runs its own loop over many sockets, the way a reactor runs over
/// `epoll`, first learns which of them can make progress and moves the bytes
/// later, once it has room for them. `poll_read` cannot tell it: it takes the
/// bytes, or answers at once when the buffer is empty. Reading ahead into a
/// buffer of its own would hide from the network that the application has not
/// read yet: the window of the peer opens too early, and a stream dropped with
/// unread bytes no longer resets its connection.
///
/// `Ready(Ok(()))` says that the next read or write is worth a try, not that it
/// moves a byte: it may still answer `Pending`, and it is the one that reports
/// an end of stream or a reset. A stream stays ready until a read or a write
/// waits or comes back short, so one read to its last byte may still claim to be
/// ready, and a new one may do so before anything arrived.
///
/// As for `poll_read` and `poll_write`, only the waker of the last poll of each
/// direction is woken: poll one direction of a stream from one task.
///
/// ```
/// use moonpool_core::StreamReadiness;
/// use std::{future::poll_fn, task::Poll};
///
/// /// Wait until a read of one of `streams` is worth a try. Which one?
/// async fn first_readable<S: StreamReadiness>(streams: &[S]) -> usize {
///     poll_fn(|cx| {
///         let ready = |stream: &S| stream.poll_read_ready(cx).is_ready();
///         streams.iter().position(ready).map_or(Poll::Pending, Poll::Ready)
///     })
///     .await
/// }
/// ```
///
/// The Tokio and the simulated streams implement it, over TCP and over Unix
/// sockets, so generic code asks for it with `where N::TcpStream:
/// StreamReadiness`, or the same of a `UnixStream`. compio, which completes
/// operations, has no readiness to report and does not implement it.
pub trait StreamReadiness {
    /// Ready when a read has something to say: bytes, the end of the stream or
    /// an error.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] when the runtime that drives the stream is gone.
    fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;

    /// Ready when a write has something to say: room for bytes, or an error. A
    /// kernel may wait for more room than one byte before it says so.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] when the runtime that drives the stream is gone.
    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
}

/// Real Tokio networking implementation.
///
/// Wraps `tokio::net::TcpStream` with `tokio_util::compat::Compat` so it
/// implements the runtime-agnostic `futures::io::AsyncRead + AsyncWrite` traits
/// required by [`NetworkProvider`].
///
/// Every connected and accepted stream has Nagle's algorithm disabled
/// (`TCP_NODELAY`), as `FoundationDB`'s `Net2` does for every connection
/// (`Connection::init`, knob `FLOW_TCP_NODELAY`, default on): request/reply
/// protocols (moonpool-rpc, hyper, tonic) write a small frame and wait for
/// its answer, and Nagle would hold that frame back until the previous
/// segment is acknowledged — up to a delayed-ACK timeout of added latency.
/// Protocols that batch their own writes lose nothing. The setting is
/// best-effort: a platform that refuses it (macOS answers `EINVAL` on a
/// socket its peer already reset) leaves the connection as it is, and the
/// next read or write reports the real error. The simulator models no Nagle
/// delay, so simulated and production timing agree on this point.
#[cfg(feature = "tokio-providers")]
#[derive(Debug, Clone, Default)]
pub struct TokioNetworkProvider;

#[cfg(feature = "tokio-providers")]
impl TokioNetworkProvider {
    /// Create a Tokio network provider.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[cfg(feature = "tokio-providers")]
impl NetworkProvider for TokioNetworkProvider {
    type TcpStream = Compat<tokio::net::TcpStream>;
    type TcpListener = TokioTcpListener;

    #[tracing::instrument(skip(self))]
    async fn bind(&self, addr: &str) -> io::Result<Self::TcpListener> {
        let listener = tokio::net::TcpListener::bind(addr).await?;
        Ok(TokioTcpListener { inner: listener })
    }

    #[tracing::instrument(skip(self))]
    async fn connect(&self, addr: &str) -> io::Result<Self::TcpStream> {
        let stream = tokio::net::TcpStream::connect(addr).await?;
        disable_nagle(&stream);
        Ok(stream.compat())
    }
}

/// Disable Nagle's algorithm on `stream`, best-effort (see
/// [`TokioNetworkProvider`]).
#[cfg(feature = "tokio-providers")]
fn disable_nagle(stream: &tokio::net::TcpStream) {
    if let Err(error) = stream.set_nodelay(true) {
        tracing::debug!(%error, "TCP_NODELAY not set; the connection is used as it is");
    }
}

#[cfg(feature = "tokio-providers")]
impl StreamReadiness for Compat<tokio::net::TcpStream> {
    fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_ref().poll_read_ready(cx)
    }

    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_ref().poll_write_ready(cx)
    }
}

/// The listener [`TokioNetworkProvider::bind`](NetworkProvider::bind) returns: a
/// Tokio `TcpListener` whose accepted streams have `TCP_NODELAY` set.
#[cfg(feature = "tokio-providers")]
#[derive(Debug)]
pub struct TokioTcpListener {
    inner: tokio::net::TcpListener,
}

#[cfg(feature = "tokio-providers")]
impl TcpListenerTrait for TokioTcpListener {
    type TcpStream = Compat<tokio::net::TcpStream>;

    #[tracing::instrument(skip(self))]
    async fn accept(&self) -> io::Result<(Self::TcpStream, String)> {
        let (stream, addr) = self.inner.accept().await?;
        disable_nagle(&stream);
        Ok((stream.compat(), addr.to_string()))
    }

    fn local_addr(&self) -> io::Result<String> {
        Ok(self.inner.local_addr()?.to_string())
    }
}

/// Compio networking: TCP over compio's completion-based sockets (`io_uring` on
/// Linux, IOCP on Windows, polling elsewhere).
///
/// It implements [`LocalNetworkProvider`] only: compio's sockets live on the
/// thread's runtime and are not `Send`. Streams are wrapped in compio's
/// `AsyncStream` adapter, which implements `futures::io::AsyncRead` and
/// `AsyncWrite` over compio's owned-buffer I/O. The adapter copies through
/// its own buffer and keeps the in-flight operation inside the stream, so a
/// dropped `read` loses no bytes.
///
/// As [`TokioNetworkProvider`] does, every connected and accepted stream has
/// Nagle's algorithm disabled (`TCP_NODELAY`), best-effort.
#[cfg(feature = "compio-providers")]
#[derive(Debug, Clone, Default)]
pub struct CompioNetworkProvider;

#[cfg(feature = "compio-providers")]
impl CompioNetworkProvider {
    /// Create a compio network provider.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

/// The stream type of [`CompioNetworkProvider`]: a compio `TcpStream` behind
/// compio's `AsyncStream` adapter, boxed so that the stream is `Unpin`.
#[cfg(feature = "compio-providers")]
#[derive(Debug)]
pub struct CompioTcpStream(
    std::pin::Pin<Box<compio::io::compat::AsyncStream<compio::net::TcpStream>>>,
);

#[cfg(feature = "compio-providers")]
fn compio_stream(stream: compio::net::TcpStream) -> CompioTcpStream {
    if let Err(error) = stream.set_nodelay(true) {
        tracing::debug!(%error, "TCP_NODELAY not set; the connection is used as it is");
    }
    CompioTcpStream(Box::pin(compio::io::compat::AsyncStream::new(stream)))
}

#[cfg(feature = "compio-providers")]
impl AsyncRead for CompioTcpStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        self.0.as_mut().poll_read(cx, buf)
    }
}

#[cfg(feature = "compio-providers")]
impl AsyncWrite for CompioTcpStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.0.as_mut().poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        self.0.as_mut().poll_flush(cx)
    }

    fn poll_close(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        self.0.as_mut().poll_close(cx)
    }
}

#[cfg(feature = "compio-providers")]
impl LocalNetworkProvider for CompioNetworkProvider {
    type TcpStream = CompioTcpStream;
    type TcpListener = CompioTcpListener;

    async fn bind(&self, addr: &str) -> io::Result<Self::TcpListener> {
        let listener = compio::net::TcpListener::bind(addr).await?;
        Ok(CompioTcpListener {
            pending: futures::lock::Mutex::new(None),
            inner: listener,
        })
    }

    async fn connect(&self, addr: &str) -> io::Result<Self::TcpStream> {
        let stream = compio::net::TcpStream::connect(addr).await?;
        Ok(compio_stream(stream))
    }
}

/// The listener [`CompioNetworkProvider::bind`](LocalNetworkProvider::bind)
/// returns: a compio `TcpListener` whose accepted streams have `TCP_NODELAY`
/// set.
///
/// A dropped `accept` loses no connection, as with Tokio. On `io_uring` the
/// kernel can take a connection for an accept that its caller drops, for
/// example in a `select!` against a timer. The listener therefore owns the
/// operation in flight, and the next `accept` takes its result. Accepts that
/// wait at the same time take turns.
#[cfg(feature = "compio-providers")]
#[derive(Debug)]
pub struct CompioTcpListener {
    /// The accept in flight, from the call that started it to the call that
    /// takes its result.
    pending: futures::lock::Mutex<Option<PendingAccept>>,
    inner: compio::net::TcpListener,
}

#[cfg(feature = "compio-providers")]
type PendingAccept = std::pin::Pin<
    Box<dyn Future<Output = io::Result<(compio::net::TcpStream, std::net::SocketAddr)>>>,
>;

#[cfg(feature = "compio-providers")]
impl LocalTcpListener for CompioTcpListener {
    type TcpStream = CompioTcpStream;

    async fn accept(&self) -> io::Result<(Self::TcpStream, String)> {
        let mut pending = self.pending.lock().await;
        let accept = pending.get_or_insert_with(|| {
            let listener = self.inner.clone();
            Box::pin(async move { listener.accept().await })
        });
        // A caller that stops here leaves the operation in the listener.
        let accepted = accept.await;
        *pending = None;
        let (stream, addr) = accepted?;
        Ok((compio_stream(stream), addr.to_string()))
    }

    fn local_addr(&self) -> io::Result<String> {
        Ok(self.inner.local_addr()?.to_string())
    }
}

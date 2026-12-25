//! Datagrams: [`DatagramProvider`] and [`DatagramSocket`], with
//! `TokioUdpSocket` for production. [`LocalDatagramProvider`] and
//! [`LocalDatagramSocket`] are their local forms, for compio.
//!
//! The contract of most applications starts at a TCP byte stream, and
//! [`NetworkProvider`](crate::NetworkProvider) serves them. For DNS, QUIC,
//! statsd, gossip membership or a UDP proxy it starts at a datagram. The Tokio
//! and the simulated network providers implement both traits. In simulation,
//! datagrams use the links that streams use, and nobody repairs a loss for
//! them, drops a second copy or puts them back in order.
//!
//! ```rust
//! use moonpool_core::{DatagramProvider, DatagramSocket};
//!
//! /// Send one datagram back to whoever sent it.
//! async fn echo_one<N: DatagramProvider>(network: &N, addr: &str) -> std::io::Result<()> {
//!     let socket = network.bind_udp(addr).await?;
//!     let mut buf = [0; 1500];
//!     let (len, from) = socket.recv_from(&mut buf).await?;
//!     socket.send_to(&buf[..len], from).await?;
//!     Ok(())
//! }
//! ```

use std::future::Future;
use std::io;
use std::net::SocketAddr;
#[cfg(feature = "tokio-providers")]
use std::pin::Pin;
#[cfg(feature = "tokio-providers")]
use std::sync::{Arc, Mutex};
#[cfg(feature = "tokio-providers")]
use std::task::ready;
use std::task::{Context, Poll};

/// Provider trait for creating datagram (UDP) sockets.
///
/// It stands next to [`NetworkProvider`](crate::NetworkProvider) and is no
/// bound of it, so a network provider without datagrams stays valid. Code that
/// takes a bundle asks for it with `where P::Network: DatagramProvider`.
///
/// Production uses [`TokioNetworkProvider`](crate::TokioNetworkProvider).
/// Simulation uses `moonpool_sim::SimNetworkProvider`.
pub trait DatagramProvider: Clone + Send + Sync + 'static {
    /// The socket type for this provider.
    type UdpSocket: DatagramSocket;

    /// Create a socket bound to `addr`, a `host:port` string. Port zero takes a
    /// free port, which [`DatagramSocket::local_addr`] returns.
    fn bind_udp(&self, addr: &str) -> impl Future<Output = io::Result<Self::UdpSocket>> + Send;
}

/// A UDP socket. It sends and receives whole datagrams.
///
/// A datagram arrives whole or not at all. It may arrive twice, or after one
/// that was sent later. The sender is not told: a send that returned `Ok` means
/// that the datagram was accepted here, not that it arrived. On the side of the
/// receiver:
///
/// - A datagram longer than the buffer of the reader is cut, and the rest of it
///   is lost.
/// - The receive queue is bounded. A datagram that finds it full is lost.
/// - A [connected](Self::connect) socket hears its peer only.
///
/// A connected socket also learns that nobody is bound to the address it wrote
/// to. The next call, whichever it is, fails once with `ConnectionRefused` and
/// does nothing else: a send that reports it did not send. The socket stays
/// usable. A socket that is not connected never learns it.
///
/// Every method takes `&self`, so tasks can share a socket, and calls of the
/// async methods can wait side by side. The `poll_*` methods are for code that
/// runs its own loop over many sockets. As with Tokio's, only the waker of the
/// last poll of each direction is woken: poll one direction of a socket from
/// one task.
pub trait DatagramSocket: Send + Sync + 'static {
    /// The address this socket is bound to. A socket bound to the unspecified
    /// address (`0.0.0.0`, `[::]`) has the IP of its host once it is connected.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if the local address cannot be retrieved from
    /// the underlying socket.
    fn local_addr(&self) -> io::Result<SocketAddr>;

    /// Send to `peer` from now on with [`send`](Self::send), and hear nobody
    /// else.
    ///
    /// It puts nothing on the wire, and its future ends at the first poll.
    /// Datagrams that were already received stay in the queue, whoever sent
    /// them. A socket can connect again, to another peer.
    fn connect(&self, peer: SocketAddr) -> impl Future<Output = io::Result<()>> + Send;

    /// Send one datagram to the connected peer. Returns the length of `buf`: a
    /// datagram is never sent in part.
    ///
    /// Fails when the socket is not connected, and when `buf` is longer than a
    /// datagram can be: 65,507 bytes over IPv4, and 9,216 on macOS unless its
    /// `net.inet.udp.maxdgram` was raised.
    fn send(&self, buf: &[u8]) -> impl Future<Output = io::Result<usize>> + Send;

    /// Send one datagram to `to`. Returns the length of `buf`.
    ///
    /// Fails as [`send`](Self::send) does. A connected socket uses `send`:
    /// macOS and the BSDs refuse this call on one, even toward its peer.
    ///
    /// Linux and the simulation also refuse an address that no datagram can
    /// reach: port zero, or one of the other IP version. macOS accepts a
    /// datagram for port zero, and loses it.
    fn send_to(&self, buf: &[u8], to: SocketAddr)
    -> impl Future<Output = io::Result<usize>> + Send;

    /// Receive one datagram. Returns its length, or the length of `buf` if the
    /// datagram was longer, and the address it came from.
    ///
    /// A call dropped before it returned has taken no datagram, so it can stand
    /// in a [`select!`](crate::select).
    fn recv_from(
        &self,
        buf: &mut [u8],
    ) -> impl Future<Output = io::Result<(usize, SocketAddr)>> + Send;

    /// [`send`](Self::send) as a poll.
    fn poll_send(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>>;

    /// [`send_to`](Self::send_to) as a poll.
    fn poll_send_to(
        &self,
        cx: &mut Context<'_>,
        buf: &[u8],
        to: SocketAddr,
    ) -> Poll<io::Result<usize>>;

    /// [`recv_from`](Self::recv_from) as a poll.
    fn poll_recv_from(
        &self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<(usize, SocketAddr)>>;
}

/// The local (non-`Send`) form of [`DatagramProvider`], for thread-per-core
/// runtimes.
///
/// Same methods and contracts as [`DatagramProvider`], with no `Send` or
/// `Sync` bounds. Every [`DatagramProvider`] implements it through a blanket
/// impl; the compio backend implements only this one.
pub trait LocalDatagramProvider: Clone + 'static {
    /// See [`DatagramProvider::UdpSocket`].
    type UdpSocket: LocalDatagramSocket;

    /// See [`DatagramProvider::bind_udp`].
    fn bind_udp(&self, addr: &str) -> impl Future<Output = io::Result<Self::UdpSocket>>;
}

/// The local (non-`Send`) form of [`DatagramSocket`].
pub trait LocalDatagramSocket: 'static {
    /// See [`DatagramSocket::local_addr`].
    ///
    /// # Errors
    ///
    /// See [`DatagramSocket::local_addr`].
    fn local_addr(&self) -> io::Result<SocketAddr>;

    /// See [`DatagramSocket::connect`].
    fn connect(&self, peer: SocketAddr) -> impl Future<Output = io::Result<()>>;

    /// See [`DatagramSocket::send`].
    fn send(&self, buf: &[u8]) -> impl Future<Output = io::Result<usize>>;

    /// See [`DatagramSocket::send_to`].
    fn send_to(&self, buf: &[u8], to: SocketAddr) -> impl Future<Output = io::Result<usize>>;

    /// See [`DatagramSocket::recv_from`].
    fn recv_from(&self, buf: &mut [u8]) -> impl Future<Output = io::Result<(usize, SocketAddr)>>;

    /// See [`DatagramSocket::poll_send`].
    fn poll_send(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>>;

    /// See [`DatagramSocket::poll_send_to`].
    fn poll_send_to(
        &self,
        cx: &mut Context<'_>,
        buf: &[u8],
        to: SocketAddr,
    ) -> Poll<io::Result<usize>>;

    /// See [`DatagramSocket::poll_recv_from`].
    fn poll_recv_from(
        &self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<(usize, SocketAddr)>>;
}

impl<N: DatagramProvider> LocalDatagramProvider for N {
    type UdpSocket = N::UdpSocket;

    fn bind_udp(&self, addr: &str) -> impl Future<Output = io::Result<Self::UdpSocket>> {
        DatagramProvider::bind_udp(self, addr)
    }
}

impl<S: DatagramSocket> LocalDatagramSocket for S {
    fn local_addr(&self) -> io::Result<SocketAddr> {
        DatagramSocket::local_addr(self)
    }

    fn connect(&self, peer: SocketAddr) -> impl Future<Output = io::Result<()>> {
        DatagramSocket::connect(self, peer)
    }

    fn send(&self, buf: &[u8]) -> impl Future<Output = io::Result<usize>> {
        DatagramSocket::send(self, buf)
    }

    fn send_to(&self, buf: &[u8], to: SocketAddr) -> impl Future<Output = io::Result<usize>> {
        DatagramSocket::send_to(self, buf, to)
    }

    fn recv_from(&self, buf: &mut [u8]) -> impl Future<Output = io::Result<(usize, SocketAddr)>> {
        DatagramSocket::recv_from(self, buf)
    }

    fn poll_send(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        DatagramSocket::poll_send(self, cx, buf)
    }

    fn poll_send_to(
        &self,
        cx: &mut Context<'_>,
        buf: &[u8],
        to: SocketAddr,
    ) -> Poll<io::Result<usize>> {
        DatagramSocket::poll_send_to(self, cx, buf, to)
    }

    fn poll_recv_from(
        &self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<(usize, SocketAddr)>> {
        DatagramSocket::poll_recv_from(self, cx, buf)
    }
}

#[cfg(feature = "tokio-providers")]
impl DatagramProvider for crate::TokioNetworkProvider {
    type UdpSocket = TokioUdpSocket;

    #[tracing::instrument(skip(self))]
    async fn bind_udp(&self, addr: &str) -> io::Result<Self::UdpSocket> {
        let socket = tokio::net::UdpSocket::bind(addr).await?;
        Ok(TokioUdpSocket {
            socket: Arc::new(socket),
            errors: Mutex::new(None),
        })
    }
}

/// The socket [`TokioNetworkProvider`](crate::TokioNetworkProvider) binds: a
/// Tokio `UdpSocket`.
///
/// Its [`poll_recv_from`](DatagramSocket::poll_recv_from) also watches the
/// errors of the socket. Tokio's own wakes its task for a datagram only, so a
/// refused reader would wait for good, where Tokio's async `recv_from` returns
/// `ConnectionRefused`.
#[cfg(feature = "tokio-providers")]
pub struct TokioUdpSocket {
    socket: Arc<tokio::net::UdpSocket>,
    /// Made by the first `poll_recv_from`: the async calls do not need it.
    errors: Mutex<Option<ErrorWatch>>,
}

/// Ends when the kernel reports an error on the socket, or fails when the
/// runtime that drives the socket is gone.
#[cfg(feature = "tokio-providers")]
type ErrorWatch = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;

#[cfg(feature = "tokio-providers")]
impl std::fmt::Debug for TokioUdpSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TokioUdpSocket").field(&self.socket).finish()
    }
}

#[cfg(feature = "tokio-providers")]
impl TokioUdpSocket {
    fn watch_errors(&self) -> ErrorWatch {
        let socket = Arc::clone(&self.socket);
        Box::pin(async move { socket.ready(tokio::io::Interest::ERROR).await.map(drop) })
    }

    /// Take the error the kernel holds for this socket. If there is none, the
    /// next one wakes the task of `cx`.
    fn poll_error(&self, cx: &mut Context<'_>) -> Poll<io::Error> {
        let mut errors = self
            .errors
            .lock()
            .expect("Mutex poisoned: prior task panicked");
        let watch = errors.get_or_insert_with(|| self.watch_errors());
        loop {
            if let Err(gone) = ready!(watch.as_mut().poll(cx)) {
                return Poll::Ready(gone);
            }
            *watch = self.watch_errors();
            // Tokio lowers its error flag only after an operation that would
            // block. Lower it before the error is taken: one that comes in
            // between raises it again.
            let _ = self.socket.try_io(tokio::io::Interest::ERROR, || {
                Err::<(), _>(io::ErrorKind::WouldBlock.into())
            });
            match self.socket.take_error() {
                Ok(Some(error)) | Err(error) => return Poll::Ready(error),
                // A send has reported it already.
                Ok(None) => {}
            }
        }
    }
}

#[cfg(feature = "tokio-providers")]
impl DatagramSocket for TokioUdpSocket {
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    async fn connect(&self, peer: SocketAddr) -> io::Result<()> {
        self.socket.connect(peer).await
    }

    async fn send(&self, buf: &[u8]) -> io::Result<usize> {
        self.socket.send(buf).await
    }

    async fn send_to(&self, buf: &[u8], to: SocketAddr) -> io::Result<usize> {
        self.socket.send_to(buf, to).await
    }

    async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.socket.recv_from(buf).await
    }

    fn poll_send(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.socket.poll_send(cx, buf)
    }

    fn poll_send_to(
        &self,
        cx: &mut Context<'_>,
        buf: &[u8],
        to: SocketAddr,
    ) -> Poll<io::Result<usize>> {
        self.socket.poll_send_to(cx, buf, to)
    }

    fn poll_recv_from(
        &self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<(usize, SocketAddr)>> {
        if let Poll::Ready(error) = self.poll_error(cx) {
            return Poll::Ready(Err(error));
        }
        let mut buf = tokio::io::ReadBuf::new(buf);
        let from = ready!(self.socket.poll_recv_from(cx, &mut buf))?;
        Poll::Ready(Ok((buf.filled().len(), from)))
    }
}

#[cfg(feature = "compio-providers")]
mod compio_backend {
    use super::{LocalDatagramProvider, LocalDatagramSocket};
    use crate::{CompioResolver, Resolver};
    use compio::{driver::SharedFd, runtime::fd::PollFd};
    use futures::lock::Mutex;
    use std::{
        future::{Future, poll_fn, ready},
        io,
        net::{SocketAddr, UdpSocket},
        task::{Context, Poll},
    };

    /// The socket [`CompioNetworkProvider`](crate::CompioNetworkProvider)
    /// binds: a non-blocking UDP socket that compio waits on.
    ///
    /// A socket dropped while a call waits closes, and frees its port, once the
    /// runtime has taken that wait back, at its next turn.
    #[derive(Debug)]
    pub struct CompioUdpSocket {
        /// Async calls that wait in one direction take turns, because a
        /// `PollFd` wakes one task per direction.
        receives: Mutex<()>,
        sends: Mutex<()>,
        calls: PollFd<UdpSocket>,
        /// The same socket for the `poll_*` methods, so that a poll never takes
        /// the wake of an async call.
        polls: PollFd<UdpSocket>,
    }

    impl CompioUdpSocket {
        fn new(socket: UdpSocket) -> io::Result<Self> {
            socket.set_nonblocking(true)?;
            let socket = SharedFd::new(socket);
            Ok(Self {
                receives: Mutex::new(()),
                sends: Mutex::new(()),
                calls: PollFd::from_shared_fd(socket.clone())?,
                polls: PollFd::from_shared_fd(socket)?,
            })
        }
    }

    impl LocalDatagramSocket for CompioUdpSocket {
        fn local_addr(&self) -> io::Result<SocketAddr> {
            self.calls.local_addr()
        }

        fn connect(&self, peer: SocketAddr) -> impl Future<Output = io::Result<()>> {
            ready(self.calls.connect(peer))
        }

        async fn send(&self, buf: &[u8]) -> io::Result<usize> {
            let _turn = self.sends.lock().await;
            poll_fn(|cx| self.calls.poll_write_with(cx, |socket| socket.send(buf))).await
        }

        async fn send_to(&self, buf: &[u8], to: SocketAddr) -> io::Result<usize> {
            let _turn = self.sends.lock().await;
            let send = |socket: &UdpSocket| socket.send_to(buf, to);
            poll_fn(|cx| self.calls.poll_write_with(cx, send)).await
        }

        async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
            let _turn = self.receives.lock().await;
            poll_fn(|cx| {
                let receive = |socket: &UdpSocket| socket.recv_from(buf);
                self.calls.poll_read_with(cx, receive)
            })
            .await
        }

        fn poll_send(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
            self.polls.poll_write_with(cx, |socket| socket.send(buf))
        }

        fn poll_send_to(
            &self,
            cx: &mut Context<'_>,
            buf: &[u8],
            to: SocketAddr,
        ) -> Poll<io::Result<usize>> {
            let send = |socket: &UdpSocket| socket.send_to(buf, to);
            self.polls.poll_write_with(cx, send)
        }

        fn poll_recv_from(
            &self,
            cx: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<io::Result<(usize, SocketAddr)>> {
            let receive = |socket: &UdpSocket| socket.recv_from(buf);
            self.polls.poll_read_with(cx, receive)
        }
    }

    impl LocalDatagramProvider for crate::CompioNetworkProvider {
        type UdpSocket = CompioUdpSocket;

        async fn bind_udp(&self, addr: &str) -> io::Result<CompioUdpSocket> {
            let addrs = CompioResolver::new().resolve(addr).await?;
            CompioUdpSocket::new(UdpSocket::bind(addrs.as_slice())?)
        }
    }
}
#[cfg(feature = "compio-providers")]
pub use compio_backend::CompioUdpSocket;

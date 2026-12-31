//! Unix stream sockets: [`UnixSocketProvider`] and [`UnixListenerTrait`], with
//! `TokioUnixListener` for production. [`LocalUnixSocketProvider`] and
//! [`LocalUnixListener`] are their local forms, for compio.
//!
//! Many servers take their orders on a Unix socket, from the programs of their
//! own host. Its bytes are those of a stream, and its address is a file. That
//! file outlives the listener. After a crash the program finds it there, and
//! has to delete it before it can listen again. The Tokio and the simulated
//! network providers implement both traits. In simulation the file is on the
//! simulated disk, where `StorageProvider` finds it.
//!
//! ```rust
//! use moonpool_core::{StorageProvider, UnixSocketProvider};
//! use std::io;
//!
//! /// Listen on `path`, also when the last run crashed and left its file there.
//! async fn listen<N: UnixSocketProvider, S: StorageProvider>(
//!     network: &N,
//!     storage: &S,
//!     path: &str,
//! ) -> io::Result<N::UnixListener> {
//!     match network.connect_unix(path).await {
//!         // The file is there, and nobody is behind it.
//!         Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
//!             storage.delete(path).await?;
//!         }
//!         _ => {}
//!     }
//!     network.bind_unix(path).await
//! }
//! ```

#[cfg(all(feature = "tokio-providers", unix))]
use crate::StreamReadiness;
use futures::io::{AsyncRead, AsyncWrite};
use std::future::Future;
use std::io;
#[cfg(all(feature = "tokio-providers", unix))]
use std::task::{Context, Poll};
#[cfg(all(feature = "tokio-providers", unix))]
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt};

/// Provider trait for creating Unix stream sockets.
///
/// It stands next to [`NetworkProvider`](crate::NetworkProvider) and is no
/// bound of it, so a network provider without Unix sockets stays valid. Code
/// that takes a bundle asks for it with `where P::Network: UnixSocketProvider`.
///
/// Production uses `TokioNetworkProvider`, on Unix systems. Simulation uses
/// `moonpool_sim::SimNetworkProvider`.
///
/// A path names the file of a socket. It has at most 107 bytes, the limit of
/// Linux ([`check_unix_path`]). What happens to the file decides who can
/// connect:
///
/// - [`bind_unix`](Self::bind_unix) makes the file. Only the program deletes
///   it, with [`StorageProvider::delete`](crate::StorageProvider::delete). The
///   drop of the listener leaves it, and so does the death of the process.
/// - While anything is at the path, a second bind there fails with
///   `AddrInUse`.
/// - A connect to a file that nobody listens behind fails with
///   `ConnectionRefused`, and a connect to no file with `NotFound`.
/// - A file deleted or renamed under a live listener takes its path along. The
///   listener keeps the connections it has, and no new one finds it at the old
///   path.
pub trait UnixSocketProvider: Clone + Send + Sync + 'static {
    /// The stream type for this provider.
    ///
    /// A peer that closed is found out at once by a write, which fails with
    /// `BrokenPipe`. A read still returns what the peer wrote before. Then it
    /// returns the end of the stream, or fails once with `ConnectionReset`
    /// when the peer closed on bytes that it did not read.
    type UnixStream: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    /// The listener type for this provider.
    type UnixListener: UnixListenerTrait<UnixStream = Self::UnixStream>;

    /// Create a listener bound to `path`, and the file of its socket there.
    fn bind_unix(&self, path: &str) -> impl Future<Output = io::Result<Self::UnixListener>> + Send;

    /// Connect to the listener bound to `path`.
    ///
    /// The connection is made as soon as the listener has it in its queue, so
    /// it can take bytes before it is accepted. A full queue is not waited
    /// for: the call fails with `WouldBlock`.
    fn connect_unix(&self, path: &str)
    -> impl Future<Output = io::Result<Self::UnixStream>> + Send;

    /// Create two streams connected to each other, with no path
    /// (`socketpair(2)`).
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if the system has no socket left to give.
    fn pair_unix(&self) -> io::Result<(Self::UnixStream, Self::UnixStream)>;
}

/// Trait for Unix listeners that can accept connections.
pub trait UnixListenerTrait: Send + Sync + 'static {
    /// The stream type that this listener produces.
    type UnixStream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// Accept a single incoming connection. It comes with no address: only a
    /// listener has a path.
    ///
    /// A call dropped before it returned has taken no connection, so it can
    /// stand in a [`select!`](crate::select). A connection that is still in the
    /// queue when the listener is dropped is reset.
    fn accept(&self) -> impl Future<Output = io::Result<Self::UnixStream>> + Send;
}

/// Local (non-`Send`) form of [`UnixSocketProvider`], for thread-per-core
/// runtimes whose sockets and futures cannot leave their thread.
///
/// The same contract without any `Send` or `Sync` bound. Every
/// [`UnixSocketProvider`] implements it through a blanket impl, so the Tokio and
/// simulated providers get it for free. `CompioNetworkProvider` implements only
/// this one. As with [`LocalNetworkProvider`](crate::LocalNetworkProvider), a
/// concrete provider can have both traits' methods under the same names: import
/// one trait per module.
pub trait LocalUnixSocketProvider: Clone + 'static {
    /// The stream type for this provider. See
    /// [`UnixSocketProvider::UnixStream`].
    type UnixStream: AsyncRead + AsyncWrite + Unpin + 'static;
    /// The listener type for this provider.
    type UnixListener: LocalUnixListener<UnixStream = Self::UnixStream>;

    /// Create a listener bound to `path`, and the file of its socket there. See
    /// [`UnixSocketProvider::bind_unix`].
    fn bind_unix(&self, path: &str) -> impl Future<Output = io::Result<Self::UnixListener>>;

    /// Connect to the listener bound to `path`. See
    /// [`UnixSocketProvider::connect_unix`].
    fn connect_unix(&self, path: &str) -> impl Future<Output = io::Result<Self::UnixStream>>;

    /// Create two streams connected to each other, with no path. See
    /// [`UnixSocketProvider::pair_unix`].
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if the system has no socket left to give.
    fn pair_unix(&self) -> io::Result<(Self::UnixStream, Self::UnixStream)>;
}

/// Local (non-`Send`) form of [`UnixListenerTrait`]. Every
/// [`UnixListenerTrait`] implements it through a blanket impl.
pub trait LocalUnixListener: 'static {
    /// The stream type that this listener produces.
    type UnixStream: AsyncRead + AsyncWrite + Unpin + 'static;

    /// Accept a single incoming connection. See [`UnixListenerTrait::accept`].
    fn accept(&self) -> impl Future<Output = io::Result<Self::UnixStream>>;
}

impl<N: UnixSocketProvider> LocalUnixSocketProvider for N {
    type UnixStream = N::UnixStream;
    type UnixListener = N::UnixListener;

    fn bind_unix(&self, path: &str) -> impl Future<Output = io::Result<Self::UnixListener>> {
        UnixSocketProvider::bind_unix(self, path)
    }

    fn connect_unix(&self, path: &str) -> impl Future<Output = io::Result<Self::UnixStream>> {
        UnixSocketProvider::connect_unix(self, path)
    }

    fn pair_unix(&self) -> io::Result<(Self::UnixStream, Self::UnixStream)> {
        UnixSocketProvider::pair_unix(self)
    }
}

impl<L: UnixListenerTrait> LocalUnixListener for L {
    type UnixStream = L::UnixStream;

    fn accept(&self) -> impl Future<Output = io::Result<Self::UnixStream>> {
        UnixListenerTrait::accept(self)
    }
}

/// Refuse a `path` that cannot name the file of a socket: an empty one, one
/// with a zero byte, or one longer than 107 bytes, the most that Linux takes.
///
/// Every backend asks it before a bind and a connect, so that a path the
/// simulation accepts works in production. Linux gives a meaning of its own to
/// an empty path and to a leading zero byte: a name with no file. No provider
/// offers it.
///
/// # Errors
///
/// `InvalidInput` for such a path.
pub fn check_unix_path(path: &str) -> io::Result<()> {
    const MAX_BYTES: usize = 107;
    let reason = if path.is_empty() {
        "it is empty"
    } else if path.contains('\0') {
        "it has a zero byte"
    } else if path.len() > MAX_BYTES {
        "it is longer than 107 bytes"
    } else {
        return Ok(());
    };
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{path:?} is no path for a Unix socket: {reason}"),
    ))
}

#[cfg(all(feature = "tokio-providers", unix))]
impl UnixSocketProvider for crate::TokioNetworkProvider {
    type UnixStream = Compat<tokio::net::UnixStream>;
    type UnixListener = TokioUnixListener;

    fn bind_unix(&self, path: &str) -> impl Future<Output = io::Result<Self::UnixListener>> + Send {
        std::future::ready(
            check_unix_path(path)
                .and_then(|()| tokio::net::UnixListener::bind(path))
                .map(|inner| TokioUnixListener { inner }),
        )
    }

    async fn connect_unix(&self, path: &str) -> io::Result<Self::UnixStream> {
        check_unix_path(path)?;
        Ok(tokio::net::UnixStream::connect(path).await?.compat())
    }

    fn pair_unix(&self) -> io::Result<(Self::UnixStream, Self::UnixStream)> {
        let (left, right) = tokio::net::UnixStream::pair()?;
        Ok((left.compat(), right.compat()))
    }
}

#[cfg(all(feature = "tokio-providers", unix))]
impl StreamReadiness for Compat<tokio::net::UnixStream> {
    fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_ref().poll_read_ready(cx)
    }

    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_ref().poll_write_ready(cx)
    }
}

/// The listener that
/// [`TokioNetworkProvider`](crate::TokioNetworkProvider) binds to a path.
#[cfg(all(feature = "tokio-providers", unix))]
#[derive(Debug)]
pub struct TokioUnixListener {
    inner: tokio::net::UnixListener,
}

#[cfg(all(feature = "tokio-providers", unix))]
impl UnixListenerTrait for TokioUnixListener {
    type UnixStream = Compat<tokio::net::UnixStream>;

    async fn accept(&self) -> io::Result<Self::UnixStream> {
        let (stream, _) = self.inner.accept().await?;
        Ok(stream.compat())
    }
}

/// The compio backend. The sockets are non-blocking ones, and compio only waits
/// for them to be ready. Its `AsyncStream` adapter, which the TCP streams use,
/// keeps written bytes in a buffer of its own: a write to a peer that closed
/// would succeed there, and [`UnixSocketProvider`] promises `BrokenPipe`.
#[cfg(all(feature = "compio-providers", unix))]
mod compio_backend {
    use super::{LocalUnixListener, LocalUnixSocketProvider, check_unix_path};
    use compio::runtime::fd::PollFd;
    use futures::io::{AsyncRead, AsyncWrite};
    use socket2::{Domain, SockAddr, Socket, Type};
    use std::{
        future::{Future, poll_fn, ready},
        io,
        os::unix::net,
        pin::Pin,
        task::{Context, Poll},
    };

    /// The Unix stream type of
    /// [`CompioNetworkProvider`](crate::CompioNetworkProvider).
    ///
    /// A stream dropped while a read or a write waits closes once the runtime
    /// has taken that wait back, at its next turn.
    #[derive(Debug)]
    pub struct CompioUnixStream(PollFd<net::UnixStream>);

    impl CompioUnixStream {
        fn new(stream: net::UnixStream) -> io::Result<Self> {
            stream.set_nonblocking(true)?;
            PollFd::new(stream).map(Self)
        }

        /// The connect of `std` holds the thread while the queue of the
        /// listener is full. This one fails with `WouldBlock`.
        fn connect(path: &str) -> io::Result<Self> {
            check_unix_path(path)?;
            let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
            socket.set_nonblocking(true)?;
            socket.connect(&SockAddr::unix(path)?)?;
            Self::new(socket.into())
        }
    }

    impl AsyncRead for CompioUnixStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for CompioUnixStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }

        fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_close(cx)
        }
    }

    /// The listener that
    /// [`CompioNetworkProvider`](crate::CompioNetworkProvider) binds to a path.
    ///
    /// Accepts that wait at the same time take turns, because compio wakes one
    /// task per socket. As a stream does, a listener dropped while an accept
    /// waits closes at the next turn of the runtime.
    #[derive(Debug)]
    pub struct CompioUnixListener {
        turn: futures::lock::Mutex<()>,
        inner: PollFd<net::UnixListener>,
    }

    impl CompioUnixListener {
        fn bind(path: &str) -> io::Result<Self> {
            check_unix_path(path)?;
            let listener = net::UnixListener::bind(path)?;
            listener.set_nonblocking(true)?;
            Ok(Self {
                turn: futures::lock::Mutex::new(()),
                inner: PollFd::new(listener)?,
            })
        }
    }

    impl LocalUnixListener for CompioUnixListener {
        type UnixStream = CompioUnixStream;

        async fn accept(&self) -> io::Result<CompioUnixStream> {
            let _turn = self.turn.lock().await;
            let accept = |listener: &net::UnixListener| listener.accept();
            let (stream, _) = poll_fn(|cx| self.inner.poll_accept_with(cx, accept)).await?;
            CompioUnixStream::new(stream)
        }
    }

    impl LocalUnixSocketProvider for crate::CompioNetworkProvider {
        type UnixStream = CompioUnixStream;
        type UnixListener = CompioUnixListener;

        fn bind_unix(&self, path: &str) -> impl Future<Output = io::Result<CompioUnixListener>> {
            ready(CompioUnixListener::bind(path))
        }

        fn connect_unix(&self, path: &str) -> impl Future<Output = io::Result<CompioUnixStream>> {
            ready(CompioUnixStream::connect(path))
        }

        fn pair_unix(&self) -> io::Result<(CompioUnixStream, CompioUnixStream)> {
            let (left, right) = net::UnixStream::pair()?;
            Ok((CompioUnixStream::new(left)?, CompioUnixStream::new(right)?))
        }
    }
}
#[cfg(all(feature = "compio-providers", unix))]
pub use compio_backend::{CompioUnixListener, CompioUnixStream};

#[cfg(test)]
mod tests {
    use super::check_unix_path;
    use std::io::ErrorKind;

    #[test]
    fn a_path_has_1_to_107_bytes_and_no_zero_byte() {
        for path in ["s", "run/server.sock", &"p".repeat(107)] {
            check_unix_path(path).expect("a path for a socket");
        }
        for path in ["", "\0name", "run/\0", &"p".repeat(108)] {
            let error = check_unix_path(path).expect_err("no path for a socket");
            assert_eq!(error.kind(), ErrorKind::InvalidInput, "{path:?}");
        }
    }
}

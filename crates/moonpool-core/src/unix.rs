//! Unix stream sockets: [`UnixSocketProvider`] and [`UnixListenerTrait`], with
//! `TokioUnixListener` for production.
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

use futures::io::{AsyncRead, AsyncWrite};
use std::future::Future;
use std::io;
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

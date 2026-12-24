//! The Unix sockets an application holds.

use std::{
    future::poll_fn,
    io,
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
    task::{Context, Poll},
};

use futures::io::{AsyncRead, AsyncWrite};

use super::{UnixStreamId, stream::sim_shutdown_error};
use crate::{StreamReadiness, UnixListenerTrait, WeakSimWorld, storage::sim::FileId};

/// A simulated Unix stream.
///
/// [`SimNetworkProvider`](super::SimNetworkProvider) hands it out, with
/// [`UnixSocketProvider`](crate::UnixSocketProvider). Bytes take a write latency
/// to land, and arrive whole and in order. Its buffer holds what a buffer of
/// Linux holds: a write that finds too little room for its bytes is short, and
/// the next one waits until the peer read most of them. Dropping it closes it.
#[derive(Debug)]
pub struct SimUnixStream {
    sim: WeakSimWorld,
    id: UnixStreamId,
    /// Whether the last read waited, or found fewer bytes than it asked for, see
    /// [`StreamReadiness`].
    drained: bool,
}

impl SimUnixStream {
    pub(crate) fn new(sim: WeakSimWorld, id: UnixStreamId) -> Self {
        Self {
            sim,
            id,
            drained: false,
        }
    }
}

impl AsyncRead for SimUnixStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let sim = self.sim.upgrade().map_err(|_| sim_shutdown_error())?;
        let read = sim.poll_read_unix(self.id, buf, cx.waker());
        self.drained = !matches!(read, Poll::Ready(Ok(taken)) if taken == buf.len());
        read
    }
}

impl AsyncWrite for SimUnixStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let sim = self.sim.upgrade().map_err(|_| sim_shutdown_error())?;
        sim.poll_write_unix(self.id, buf, cx.waker())
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    /// Shut the writes down, as `shutdown(SHUT_WR)`: this end can still read.
    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let sim = self.sim.upgrade().map_err(|_| sim_shutdown_error())?;
        sim.shut_down_unix(self.id);
        Poll::Ready(Ok(()))
    }
}

/// Answers as a TCP stream of the simulation does: it takes no byte and draws
/// nothing, and it says that it is ready to read until a read waits or finds
/// fewer bytes than it asked for. After a write that found too little room, it
/// waits until the buffer is a quarter full, the mark at which `epoll` reports a
/// Unix socket of Linux.
impl StreamReadiness for SimUnixStream {
    fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let sim = self.sim.upgrade().map_err(|_| sim_shutdown_error())?;
        if !self.drained {
            return Poll::Ready(Ok(()));
        }
        sim.poll_unix_read_ready(self.id, cx.waker()).map(Ok)
    }

    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let sim = self.sim.upgrade().map_err(|_| sim_shutdown_error())?;
        sim.poll_unix_write_ready(self.id, cx.waker()).map(Ok)
    }
}

impl Drop for SimUnixStream {
    fn drop(&mut self) {
        if let Ok(sim) = self.sim.upgrade() {
            sim.close_unix_stream(self.id);
        }
    }
}

/// A simulated Unix listener.
///
/// Dropping it resets the connections that nobody accepted, and leaves its file
/// on the disk.
#[derive(Debug)]
pub struct SimUnixListener {
    sim: WeakSimWorld,
    /// The file of its socket.
    socket: FileId,
    /// Numbers the accepts, so that they wait side by side.
    next_call: AtomicU64,
}

impl SimUnixListener {
    pub(crate) fn new(sim: WeakSimWorld, socket: FileId) -> Self {
        Self {
            sim,
            socket,
            next_call: AtomicU64::new(0),
        }
    }
}

/// One pending accept. Its waker leaves the listener with it.
struct PendingAccept<'a> {
    listener: &'a SimUnixListener,
    call: u64,
}

impl Drop for PendingAccept<'_> {
    fn drop(&mut self) {
        if let Ok(sim) = self.listener.sim.upgrade() {
            sim.forget_unix_accept(self.listener.socket, self.call);
        }
    }
}

impl UnixListenerTrait for SimUnixListener {
    type UnixStream = SimUnixStream;

    async fn accept(&self) -> io::Result<SimUnixStream> {
        let accept = PendingAccept {
            listener: self,
            call: self.next_call.fetch_add(1, Ordering::Relaxed),
        };
        let id = poll_fn(|cx| {
            let sim = self.sim.upgrade().map_err(|_| sim_shutdown_error())?;
            sim.poll_accept_unix(self.socket, accept.call, cx.waker())
        })
        .await?;
        Ok(SimUnixStream::new(self.sim.clone(), id))
    }
}

impl Drop for SimUnixListener {
    fn drop(&mut self) {
        if let Ok(sim) = self.sim.upgrade() {
            sim.close_unix_listener(self.socket);
        }
    }
}

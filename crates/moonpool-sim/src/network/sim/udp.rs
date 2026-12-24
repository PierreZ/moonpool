//! The UDP socket an application holds.

use std::{
    future::{Future, poll_fn, ready},
    io,
    net::SocketAddr,
    sync::atomic::{AtomicU64, Ordering},
    task::{Context, Poll},
};

use super::{UdpSocketId, datagram::UdpWaiter, stream::sim_shutdown_error};
use crate::{DatagramSocket, WeakSimWorld};

/// A simulated UDP socket.
///
/// [`SimNetworkProvider`](super::SimNetworkProvider) binds it for one process.
/// It behaves as a socket of Linux does: see [`DatagramSocket`] for what it
/// shows, and [`DatagramChaos`](crate::network::DatagramChaos) for what the
/// network does to its datagrams. Dropping it frees its port and loses what it
/// did not read.
#[derive(Debug)]
pub struct SimUdpSocket {
    sim: WeakSimWorld,
    id: UdpSocketId,
    /// Numbers the async calls, so that they wait side by side.
    next_call: AtomicU64,
}

impl SimUdpSocket {
    pub(crate) fn new(sim: WeakSimWorld, id: UdpSocketId) -> Self {
        Self {
            sim,
            id,
            next_call: AtomicU64::new(0),
        }
    }

    fn send_as(
        &self,
        waiter: UdpWaiter,
        cx: &mut Context<'_>,
        buf: &[u8],
        to: Option<SocketAddr>,
    ) -> Poll<io::Result<usize>> {
        let sim = self.sim.upgrade().map_err(|_| sim_shutdown_error())?;
        sim.poll_send_datagram(self.id, buf, to, waiter, cx.waker())
    }

    fn receive_as(
        &self,
        waiter: UdpWaiter,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<(usize, SocketAddr)>> {
        let sim = self.sim.upgrade().map_err(|_| sim_shutdown_error())?;
        sim.poll_receive_datagram(self.id, buf, waiter, cx.waker())
    }

    fn call(&self) -> PendingCall<'_> {
        PendingCall {
            socket: self,
            waiter: UdpWaiter::Call(self.next_call.fetch_add(1, Ordering::Relaxed)),
        }
    }
}

/// One async call. Its waker leaves the socket with it.
struct PendingCall<'a> {
    socket: &'a SimUdpSocket,
    waiter: UdpWaiter,
}

impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        if let Ok(sim) = self.socket.sim.upgrade() {
            sim.forget_udp_waiter(self.socket.id, self.waiter);
        }
    }
}

impl DatagramSocket for SimUdpSocket {
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.sim
            .upgrade()
            .map_err(|_| sim_shutdown_error())?
            .udp_local_addr(self.id)
    }

    fn connect(&self, peer: SocketAddr) -> impl Future<Output = io::Result<()>> + Send {
        ready(
            self.sim
                .upgrade()
                .map_err(|_| sim_shutdown_error())
                .and_then(|sim| sim.connect_udp(self.id, peer)),
        )
    }

    async fn send(&self, buf: &[u8]) -> io::Result<usize> {
        let call = self.call();
        poll_fn(|cx| self.send_as(call.waiter, cx, buf, None)).await
    }

    async fn send_to(&self, buf: &[u8], to: SocketAddr) -> io::Result<usize> {
        let call = self.call();
        poll_fn(|cx| self.send_as(call.waiter, cx, buf, Some(to))).await
    }

    async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let call = self.call();
        poll_fn(|cx| self.receive_as(call.waiter, cx, buf)).await
    }

    fn poll_send(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.send_as(UdpWaiter::Poll, cx, buf, None)
    }

    fn poll_send_to(
        &self,
        cx: &mut Context<'_>,
        buf: &[u8],
        to: SocketAddr,
    ) -> Poll<io::Result<usize>> {
        self.send_as(UdpWaiter::Poll, cx, buf, Some(to))
    }

    fn poll_recv_from(
        &self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<(usize, SocketAddr)>> {
        self.receive_as(UdpWaiter::Poll, cx, buf)
    }
}

impl Drop for SimUdpSocket {
    fn drop(&mut self) {
        if let Ok(sim) = self.sim.upgrade() {
            sim.close_udp(self.id);
        }
    }
}

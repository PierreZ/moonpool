//! Datagram provider contract: what a UDP socket shows its application,
//! whether a kernel or the simulation is behind it.
//!
//! The contract is written against the async calls. [`ThroughPolls`] makes
//! the async calls of a socket out of its `poll_*` methods, so that the same
//! body checks both.

use crate::fixtures::Fixtures;
use futures::future::{join, join3};
use moonpool_core::{LocalDatagramProvider, LocalDatagramSocket};
use std::{
    future::poll_fn,
    io::{self, ErrorKind},
    net::SocketAddr,
    pin::pin,
    task::{Context, Poll},
};

/// A provider or a socket whose async calls are its polls.
#[derive(Clone)]
struct ThroughPolls<T>(T);

impl<N: LocalDatagramProvider> LocalDatagramProvider for ThroughPolls<N> {
    type UdpSocket = ThroughPolls<N::UdpSocket>;

    async fn bind_udp(&self, addr: &str) -> io::Result<Self::UdpSocket> {
        self.0.bind_udp(addr).await.map(ThroughPolls)
    }
}

impl<S: LocalDatagramSocket> LocalDatagramSocket for ThroughPolls<S> {
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }

    async fn connect(&self, peer: SocketAddr) -> io::Result<()> {
        self.0.connect(peer).await
    }

    async fn send(&self, buf: &[u8]) -> io::Result<usize> {
        poll_fn(|cx| self.poll_send(cx, buf)).await
    }

    async fn send_to(&self, buf: &[u8], to: SocketAddr) -> io::Result<usize> {
        poll_fn(|cx| self.poll_send_to(cx, buf, to)).await
    }

    async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        poll_fn(|cx| self.poll_recv_from(cx, buf)).await
    }

    fn poll_send(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.0.poll_send(cx, buf)
    }

    fn poll_send_to(
        &self,
        cx: &mut Context<'_>,
        buf: &[u8],
        to: SocketAddr,
    ) -> Poll<io::Result<usize>> {
        self.0.poll_send_to(cx, buf, to)
    }

    fn poll_recv_from(
        &self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<(usize, SocketAddr)>> {
        self.0.poll_recv_from(cx, buf)
    }
}

/// Assert everything the documentation of `DatagramSocket` says, on the
/// loopback of one host.
pub(crate) async fn datagram_contract<N: LocalDatagramProvider, F: Fixtures>(
    net: &N,
    fixtures: &F,
) {
    let polls = ThroughPolls(net.clone());
    ports_are_exclusive(net, fixtures).await;
    datagrams_keep_their_bounds(net, fixtures).await;
    datagrams_keep_their_bounds(&polls, fixtures).await;
    a_connected_socket_hears_its_peer_only(net, fixtures).await;
    a_connected_socket_hears_its_peer_only(&polls, fixtures).await;
    a_refusal_is_reported_once(net, fixtures).await;
    a_refusal_is_reported_once(&polls, fixtures).await;
    impossible_sends_fail(net, fixtures).await;
    impossible_sends_fail(&polls, fixtures).await;
    calls_wait_side_by_side(net, fixtures).await;
}

async fn bind<N: LocalDatagramProvider, F: Fixtures>(
    net: &N,
    fixtures: &F,
) -> (N::UdpSocket, SocketAddr) {
    let socket = net.bind_udp(&fixtures.bind_addr()).await.expect("bind");
    let addr = socket.local_addr().expect("local_addr");
    (socket, addr)
}

/// An address that nobody holds.
async fn unused_addr<N: LocalDatagramProvider, F: Fixtures>(net: &N, fixtures: &F) -> SocketAddr {
    bind(net, fixtures).await.1
}

/// Receive one datagram in a buffer of `room` bytes.
async fn receive<S: LocalDatagramSocket>(
    socket: &S,
    room: usize,
) -> io::Result<(Vec<u8>, SocketAddr)> {
    let mut buf = vec![0; room];
    let (len, from) = socket.recv_from(&mut buf).await?;
    buf.truncate(len);
    Ok((buf, from))
}

fn kind<T>(result: io::Result<T>) -> Option<ErrorKind> {
    result.err().map(|error| error.kind())
}

async fn ports_are_exclusive<N: LocalDatagramProvider, F: Fixtures>(net: &N, fixtures: &F) {
    let (first, addr) = bind(net, fixtures).await;
    let (_second, other) = bind(net, fixtures).await;
    assert_ne!(addr.port(), 0, "port zero takes a real port");
    assert_ne!(addr, other, "two sockets have two ports");

    let wildcard = format!("0.0.0.0:{}", addr.port());
    for taken in [addr.to_string(), wildcard] {
        let refused = net.bind_udp(&taken).await;
        assert_eq!(kind(refused), Some(ErrorKind::AddrInUse), "{taken}");
    }
    drop(first);
    let again = net.bind_udp(&addr.to_string()).await;
    again.expect("a dropped socket frees its port");

    let foreign = net.bind_udp("192.0.2.1:0").await;
    assert_eq!(kind(foreign), Some(ErrorKind::AddrNotAvailable));
}

async fn datagrams_keep_their_bounds<N: LocalDatagramProvider, F: Fixtures>(net: &N, fixtures: &F) {
    let (sender, from) = bind(net, fixtures).await;
    let (receiver, to) = bind(net, fixtures).await;
    for datagram in [b"first".as_slice(), b"", b"a longer one", b"last"] {
        let sent = sender.send_to(datagram, to).await.expect("send_to");
        assert_eq!(sent, datagram.len());
    }
    let mut arrived = Vec::new();
    for room in [16, 16, 8, 4] {
        let (bytes, source) = receive(&receiver, room).await.expect("recv_from");
        assert_eq!(source, from);
        arrived.push(bytes);
    }
    assert_eq!(
        arrived,
        [b"first".as_slice(), b"", b"a longer", b"last"],
        "one read takes one datagram, and what its buffer cannot hold is lost"
    );

    sender.send_to(b"me", from).await.expect("send_to itself");
    let own = receive(&sender, 16).await.expect("recv_from itself");
    assert_eq!(own, (b"me".to_vec(), from));
}

async fn a_connected_socket_hears_its_peer_only<N: LocalDatagramProvider, F: Fixtures>(
    net: &N,
    fixtures: &F,
) {
    let (peer, peer_addr) = bind(net, fixtures).await;
    let (stranger, _) = bind(net, fixtures).await;
    let socket = net.bind_udp("0.0.0.0:0").await.expect("bind");
    let wildcard = socket.local_addr().expect("local_addr");
    assert!(wildcard.ip().is_unspecified());

    // What came before the connect stays, whoever sent it.
    let addr = SocketAddr::new(peer_addr.ip(), wildcard.port());
    stranger.send_to(b"early", addr).await.expect("send_to");
    peer.send_to(b"hello", addr).await.expect("send_to");
    let mut early = [
        receive(&socket, 16).await.expect("recv_from"),
        receive(&socket, 16).await.expect("recv_from"),
    ];
    early.sort();
    assert_eq!(early[0].0, b"early");
    assert_eq!(early[1], (b"hello".to_vec(), peer_addr));

    socket.connect(peer_addr).await.expect("connect");
    assert_eq!(
        socket.local_addr().expect("local_addr"),
        addr,
        "a connected socket has the address of its host"
    );
    // A stranger is refused, as if nobody were there.
    stranger.connect(addr).await.expect("connect");
    stranger.send(b"late").await.expect("send");
    let refused = receive(&stranger, 16).await;
    assert_eq!(kind(refused), Some(ErrorKind::ConnectionRefused));
    peer.send_to(b"answer", addr).await.expect("send_to");
    let heard = receive(&socket, 16).await.expect("recv_from");
    assert_eq!(heard, (b"answer".to_vec(), peer_addr));

    assert_eq!(socket.send(b"question").await.expect("send"), 8);
    let heard = receive(&peer, 16).await.expect("recv_from");
    assert_eq!(heard, (b"question".to_vec(), addr));
}

async fn a_refusal_is_reported_once<N: LocalDatagramProvider, F: Fixtures>(net: &N, fixtures: &F) {
    // A socket that is not connected never learns it.
    let (unconnected, addr) = bind(net, fixtures).await;
    let nobody = unused_addr(net, fixtures).await;
    unconnected.send_to(b"lost", nobody).await.expect("send_to");
    unconnected.send_to(b"kept", addr).await.expect("send_to");
    let kept = receive(&unconnected, 16).await.expect("recv_from");
    assert_eq!(kept, (b"kept".to_vec(), addr));

    // On another port: the datagram above can still be on its way, and lands
    // at whoever holds its port by then.
    let (socket, addr) = bind(net, fixtures).await;
    let nobody = unused_addr(net, fixtures).await;
    socket.connect(nobody).await.expect("connect");
    // The reader waits before the refusal exists.
    let (refused, sent) = join(receive(&socket, 16), socket.send(b"lost")).await;
    sent.expect("the send itself succeeds");
    assert_eq!(kind(refused), Some(ErrorKind::ConnectionRefused));

    let peer = net.bind_udp(&nobody.to_string()).await.expect("bind");
    socket.send(b"found").await.expect("the refusal is spent");
    let heard = receive(&peer, 16).await.expect("recv_from");
    assert_eq!(heard, (b"found".to_vec(), addr));
}

async fn impossible_sends_fail<N: LocalDatagramProvider, F: Fixtures>(net: &N, fixtures: &F) {
    let (socket, addr) = bind(net, fixtures).await;
    let no_peer = socket.send(b"nobody").await;
    no_peer.expect_err("the socket is not connected");
    let too_long = socket.send_to(&vec![0; 65_508], addr).await;
    too_long.expect_err("a datagram has 65,507 bytes at most");
    let port_zero = SocketAddr::new(addr.ip(), 0);
    let other_version = ([0, 0, 0, 0, 0, 0, 0, 1], 9).into();
    for nowhere in [port_zero, other_version] {
        let sent = socket.send_to(b"x", nowhere).await;
        if fixtures.refuses_impossible_destinations() {
            sent.expect_err("no datagram can reach this address");
        }
    }

    // None of them left anything behind.
    socket.send_to(b"fine", addr).await.expect("send_to");
    assert_eq!(receive(&socket, 16).await.expect("recv_from").0, b"fine");
}

/// Several calls can wait on one socket, and a call that is dropped takes no
/// datagram with it. The polls promise neither: they have one waker.
async fn calls_wait_side_by_side<N: LocalDatagramProvider, F: Fixtures>(net: &N, fixtures: &F) {
    let (sender, _) = bind(net, fixtures).await;
    let (receiver, to) = bind(net, fixtures).await;
    {
        let mut dropped = pin!(receive(&receiver, 16));
        let first = poll_fn(|cx| Poll::Ready(dropped.as_mut().poll(cx).is_pending())).await;
        assert!(first, "nothing was sent yet");
    }
    let (one, other, ()) = join3(receive(&receiver, 16), receive(&receiver, 16), async {
        sender.send_to(b"1", to).await.expect("send_to");
        sender.send_to(b"2", to).await.expect("send_to");
    })
    .await;
    let mut both = [one.expect("recv_from").0, other.expect("recv_from").0];
    both.sort();
    assert_eq!(both, [b"1", b"2"]);
}

//! Network provider contract: the invariants any drop-in for `tokio::net` must hold.
//!
//! Note the `futures::io` extension traits — the Tokio streams are wrapped in
//! `tokio_util::compat::Compat`, so I/O goes through `futures::io`, not
//! `tokio::io`. This mirrors exactly what migrating code must import.

use crate::fixtures::Fixtures;
use futures::future::poll_fn;
use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use moonpool_core::{
    NetworkProvider, Providers, StreamReadiness, TcpListenerTrait, UnixSocketProvider,
};
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::Poll;

/// Assert the [`NetworkProvider`] binds usable ephemeral listeners, connects,
/// echoes bytes, reports EOF, and refuses an unbound target.
///
/// Written single-task (connect before accept) so it drives the simulation
/// event loop correctly.
pub(crate) async fn network_contract<P: Providers, F: Fixtures>(p: &P, fixtures: &F) {
    let net = p.network();

    let listener = net.bind(&fixtures.bind_addr()).await.expect("bind failed");
    let local = listener.local_addr().expect("local_addr failed");
    assert!(!local.is_empty(), "local_addr() must be non-empty");
    let local_socket: SocketAddr = local.parse().expect("local_addr must be a socket address");
    assert_ne!(
        local_socket.port(),
        0,
        "port-zero bind must resolve a usable port"
    );

    let second_listener = net
        .bind(&fixtures.bind_addr())
        .await
        .expect("second port-zero bind failed");
    let second_local = second_listener
        .local_addr()
        .expect("second local_addr failed");
    let second_socket: SocketAddr = second_local
        .parse()
        .expect("second local_addr must be a socket address");
    assert_ne!(
        second_socket.port(),
        0,
        "second port-zero bind must resolve a usable port"
    );
    assert_ne!(
        local_socket.port(),
        second_socket.port(),
        "concurrent port-zero listeners must have distinct ports"
    );
    drop(second_listener);

    // Connect before accept: the handshake completes via the listen backlog,
    // and (in sim) the pending connection is queued before accept polls.
    let mut client = net
        .connect(&fixtures.connect_addr(&local))
        .await
        .expect("connect failed");
    let (mut server, _peer) = listener.accept().await.expect("accept failed");

    // Byte-for-byte echo round-trip: client -> server -> client.
    client
        .write_all(b"ping")
        .await
        .expect("client write failed");
    let mut received = [0u8; 4];
    server
        .read_exact(&mut received)
        .await
        .expect("server read failed");
    assert_eq!(&received, b"ping", "server must receive exact bytes");

    server
        .write_all(&received)
        .await
        .expect("server write failed");
    let mut echoed = [0u8; 4];
    client
        .read_exact(&mut echoed)
        .await
        .expect("client read failed");
    assert_eq!(&echoed, b"ping", "client must receive its bytes back");

    // Half-close: after the client closes its write half, the server reads EOF.
    client.close().await.expect("client close failed");
    let mut tail = [0u8; 8];
    let n = server
        .read(&mut tail)
        .await
        .expect("server read after FIN failed");
    assert_eq!(n, 0, "server must observe EOF after peer half-closes");

    // Connecting to an unbound address fails (where the runtime rejects it).
    if let Some(unbound) = fixtures.unbound_addr() {
        assert!(
            net.connect(&unbound).await.is_err(),
            "connect to an unbound address must fail"
        );
    }
}

/// Assert that a TCP stream says when a read or a write is worth a try, and
/// takes no byte to say it.
pub(crate) async fn readiness_contract<P: Providers, F: Fixtures>(p: &P, fixtures: &F)
where
    <P::Network as NetworkProvider>::TcpStream: StreamReadiness,
{
    let net = p.network();
    let listener = net.bind(&fixtures.bind_addr()).await.expect("bind failed");
    let local = listener.local_addr().expect("local_addr failed");
    let client = net
        .connect(&fixtures.connect_addr(&local))
        .await
        .expect("connect failed");
    let (server, _peer) = listener.accept().await.expect("accept failed");
    streams_say_when_they_are_ready(client, server).await;
}

/// The same of a Unix stream.
pub(crate) async fn unix_readiness_contract<P: Providers>(p: &P)
where
    P::Network: UnixSocketProvider<UnixStream: StreamReadiness>,
{
    let (left, right) = p.network().pair_unix().expect("pair_unix failed");
    streams_say_when_they_are_ready(left, right).await;
}

/// `client` and `server` are the two ends of a new connection.
async fn streams_say_when_they_are_ready<S>(mut client: S, mut server: S)
where
    S: AsyncRead + AsyncWrite + StreamReadiness + Unpin,
{
    let write_ready = poll_fn(|cx| client.poll_write_ready(cx)).await;
    assert!(write_ready.is_ok(), "a new connection has room");
    // Nothing was sent, but a new stream may claim to be ready until a read.
    let mut received = [0u8; 8];
    let waits = poll_fn(|cx| {
        let read = Pin::new(&mut server).poll_read(cx, &mut received);
        Poll::Ready(read.is_pending() && server.poll_read_ready(cx).is_pending())
    });
    assert!(waits.await, "a read that waits says that it is not");

    client.write_all(b"ping").await.expect("write failed");
    for _ in 0..2 {
        let read_ready = poll_fn(|cx| server.poll_read_ready(cx)).await;
        assert!(read_ready.is_ok(), "the bytes that arrive make it ready");
    }
    let n = server.read(&mut received).await.expect("read failed");
    assert_eq!(&received[..n], b"ping", "asking twice took none of them");
    let drained = poll_fn(|cx| Poll::Ready(server.poll_read_ready(cx).is_pending())).await;
    assert!(drained, "a read that came back short emptied the stream");

    // Fill the connection: chunks this large take few polls, so Tokio's budget
    // of operations per poll is not what makes a write wait.
    let chunk = vec![0x5a; 1 << 20];
    let mut sent = 0;
    let waits = poll_fn(|cx| {
        while let Poll::Ready(written) = Pin::new(&mut client).poll_write(cx, &chunk) {
            sent += written.expect("write failed");
        }
        Poll::Ready(client.poll_write_ready(cx).is_pending())
    });
    assert!(waits.await, "a write that waits says that it is not");
    let mut received = vec![0; sent];
    server.read_exact(&mut received).await.expect("read failed");
    let write_ready = poll_fn(|cx| client.poll_write_ready(cx)).await;
    assert!(write_ready.is_ok(), "the peer that reads makes room");

    client.close().await.expect("close failed");
    let read_ready = poll_fn(|cx| server.poll_read_ready(cx)).await;
    assert!(read_ready.is_ok(), "the end of the stream makes it ready");
    let n = server.read(&mut received).await.expect("read failed");
    assert_eq!(n, 0, "and the read is what reports it");
}

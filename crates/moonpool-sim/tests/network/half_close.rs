//! `AsyncWrite::close` is a write shutdown, not a connection close.
//!
//! The production provider wraps `tokio::net::TcpStream` in a compat layer
//! that maps `poll_close` onto tokio's `poll_shutdown`, i.e. `shutdown(SHUT_WR)`:
//! a FIN behind the queued bytes, the read half left open. The simulated
//! stream used to close the whole connection instead — marking the endpoint
//! closed and discarding its receive buffer — so an EOF-delimited
//! request/response protocol that works in production lost its reply in
//! simulation.

use crate::poll_io::{poll_read_once, poll_write_once};
use crate::sync_drive::drive;
use crate::wakes::counting_waker;
use futures::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use moonpool_sim::{
    NetworkConfiguration, NetworkProvider, SimWorld, TcpListenerTrait, buggify_reset,
    network::sim::{CloseReason, SimTcpStream},
};
use std::{
    io,
    net::IpAddr,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

fn client_ip() -> IpAddr {
    "10.0.1.1".parse().expect("valid test IP")
}

fn server_ip() -> IpAddr {
    "10.0.1.2".parse().expect("valid test IP")
}

/// An established, settled connection between `10.0.1.1` and `10.0.1.2`.
pub(crate) fn connected() -> (SimWorld, SimTcpStream, SimTcpStream) {
    buggify_reset();
    let mut sim =
        SimWorld::new_with_network_config_and_seed(NetworkConfiguration::fast_local(), 20_260_911);
    let server_provider = sim.network_provider(server_ip());
    let listener = drive(&mut sim, server_provider.bind("10.0.1.2:8080")).expect("bind");
    let client_provider = sim.network_provider(client_ip());
    let client = drive(&mut sim, client_provider.connect("10.0.1.2:8080")).expect("connect");
    let (server, _) = drive(&mut sim, listener.accept()).expect("accept");
    sim.run_until_empty();
    assert_eq!(sim.pending_event_count(), 0, "the handshake has settled");
    (sim, client, server)
}

/// The EOF-delimited protocol: the client sends its request and shuts down
/// its write side; the server reads to EOF, answers, and closes; the client
/// reads the whole answer.
#[test]
fn a_write_shutdown_keeps_the_read_half_open_for_the_reply() {
    const REQUEST: &[u8] = b"GET /the-thing";
    const REPLY: &[u8] = b"here is the thing";
    let (mut sim, mut client, mut server) = connected();

    drive(&mut sim, client.write_all(REQUEST)).expect("request accepted");
    drive(&mut sim, client.close()).expect("write shutdown succeeds");

    let mut request = Vec::new();
    drive(&mut sim, server.read_to_end(&mut request)).expect("the server reads to EOF");
    assert_eq!(request, REQUEST, "the request lands whole, then EOF");

    drive(&mut sim, server.write_all(REPLY)).expect("the reply is accepted after the peer's FIN");
    drop(server);

    let mut reply = Vec::new();
    drive(&mut sim, client.read_to_end(&mut reply)).expect("the client reads to EOF");
    assert_eq!(
        reply, REPLY,
        "the reply must survive the client's own write shutdown"
    );
}

/// After the shutdown the send side is shut, exactly as after `SHUT_WR`.
#[test]
fn a_write_after_the_shutdown_is_refused() {
    let (mut sim, mut client, mut server) = connected();
    drive(&mut sim, client.close()).expect("write shutdown succeeds");

    let error = match poll_write_once(&mut client, b"late") {
        Poll::Ready(Err(error)) => error,
        other => panic!("a write after shutdown must fail, got {other:?}"),
    };
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);

    // The peer still sees exactly one EOF, and can still write back.
    let mut byte = [0_u8; 1];
    assert_eq!(drive(&mut sim, server.read(&mut byte)).expect("EOF"), 0);
    drive(&mut sim, server.write_all(b"still open this way")).expect("peer writes back");
    let mut reply = vec![0_u8; 19];
    drive(&mut sim, client.read_exact(&mut reply)).expect("and the client still reads");
    assert_eq!(&reply, b"still open this way");
}

/// A writer learns of the shutdown of its own side at once, whether it waits for
/// room or for the end of a clog: `shutdown(SHUT_WR)` makes a socket writable.
#[test]
fn the_shutdown_wakes_a_writer_that_waits() {
    for clogged in [false, true] {
        let (mut sim, mut client, _server) = connected();
        let id = client.connection_id();
        if clogged {
            let mut config = NetworkConfiguration::fast_local();
            config.chaos.clog_duration = Duration::from_secs(1)..Duration::from_secs(2);
            sim.set_network_config(config);
            sim.clog_write(id);
        } else {
            let window = vec![0; sim.send_window_bytes(id)];
            drive(&mut sim, client.write_all(&window)).expect("the window takes it");
        }
        let (count, waker) = counting_waker();
        let cx = &mut Context::from_waker(&waker);
        assert!(Pin::new(&mut client).poll_write(cx, b"parked").is_pending());

        drive(&mut sim, client.close()).expect("write shutdown succeeds");
        assert_eq!(count.get(), 1, "clogged: {clogged}");
        assert!(matches!(
            poll_write_once(&mut client, b"late"),
            Poll::Ready(Err(_))
        ));
    }
}

/// Dropping a stream whose send side is already shut completes the close:
/// the connection is closed, and no second FIN reaches the peer.
#[test]
fn dropping_after_the_shutdown_closes_the_connection_once() {
    let (mut sim, mut client, mut server) = connected();
    let id = client.connection_id();
    drive(&mut sim, client.close()).expect("write shutdown succeeds");
    assert!(
        !sim.is_connection_closed(id),
        "a write shutdown leaves the connection open"
    );

    drop(client);
    assert!(
        sim.is_connection_closed(id),
        "the drop closes the connection"
    );
    sim.run_until_empty();

    let mut byte = [0_u8; 1];
    assert_eq!(drive(&mut sim, server.read(&mut byte)).expect("EOF"), 0);
    assert!(
        matches!(poll_read_once(&mut server, &mut byte), Poll::Ready(Ok(0))),
        "EOF is sticky, never a second event"
    );
}

#[test]
fn dropping_with_unread_received_bytes_resets_the_peer() {
    let (mut sim, client, mut server) = connected();
    drive(&mut sim, server.write_all(b"unread")).expect("write accepted");
    sim.run_until_empty();

    drop(client);
    // The RST crosses the link like data.
    sim.run_until_empty();
    let mut byte = [0_u8; 1];
    let error = match poll_read_once(&mut server, &mut byte) {
        Poll::Ready(Err(error)) => error,
        other => panic!("unread-data drop must reset the peer, got {other:?}"),
    };
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
}

#[test]
fn dropping_after_received_bytes_are_drained_remains_graceful() {
    let (mut sim, mut client, mut server) = connected();
    drive(&mut sim, server.write_all(b"read")).expect("write accepted");
    let mut bytes = [0_u8; 4];
    drive(&mut sim, client.read_exact(&mut bytes)).expect("client drains received bytes");
    assert_eq!(&bytes, b"read");

    drop(client);
    let mut byte = [0_u8; 1];
    assert_eq!(
        drive(&mut sim, server.read(&mut byte)).expect("graceful EOF"),
        0
    );
}

/// A cut of the send side loses the bytes that a partition held back. The
/// FIN of the write shutdown waited behind them, and must not go out: the
/// peer would take the cut stream as complete.
#[test]
fn a_cut_behind_a_write_shutdown_never_ends_the_stream_cleanly() {
    let (mut sim, mut client, mut server) = connected();
    let id = client.connection_id();
    sim.partition_pair(client_ip(), server_ip(), Duration::from_millis(100));
    drive(&mut sim, client.write_all(b"0123456789")).expect("queued under the partition");
    drive(&mut sim, client.close()).expect("write shutdown");
    // What a random close does when the client's next read draws one.
    sim.close_connection_asymmetric(id, true, false);
    drop(client);
    let mut got = Vec::new();
    let error = drive(&mut sim, server.read_to_end(&mut got)).expect_err("a cut stream");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
    assert!(got.is_empty(), "{got:?}");
}

/// The server answers and drops its stream; the client writes again after
/// the FIN landed. The closed socket answers with an RST: the client's first
/// write is accepted, and the next one fails. The reset came behind a FIN, so
/// the error is `BrokenPipe` and the reader still sees the EOF, as on Linux.
#[test]
fn a_write_to_a_closed_peer_draws_a_reset() {
    let (mut sim, mut client, mut server) = connected();
    drive(&mut sim, server.write_all(b"reply")).expect("reply accepted");
    drop(server);
    let mut reply = Vec::new();
    drive(&mut sim, client.read_to_end(&mut reply)).expect("the reply, then EOF");
    assert_eq!(reply, b"reply");

    drive(&mut sim, client.write_all(b"late")).expect("the client cannot know yet");
    sim.run_until_empty();
    let error = match poll_write_once(&mut client, b"later") {
        Poll::Ready(Err(error)) => error,
        other => panic!("a write to a closed peer must fail, got {other:?}"),
    };
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    let mut byte = [0_u8; 1];
    assert!(matches!(
        poll_read_once(&mut client, &mut byte),
        Poll::Ready(Ok(0))
    ));
}

/// The reply landed, and the client writes before it reads: the reset that
/// the write draws does not take the reply away.
#[test]
fn a_reset_behind_a_fin_keeps_the_unread_reply() {
    let (mut sim, mut client, mut server) = connected();
    drive(&mut sim, server.write_all(b"reply")).expect("reply accepted");
    drop(server);
    sim.run_until_empty();
    drive(&mut sim, client.write_all(b"late")).expect("the client cannot know yet");
    sim.run_until_empty();
    let error = drive(&mut sim, client.write(b"later")).expect_err("the reset landed");
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    let mut reply = Vec::new();
    drive(&mut sim, client.read_to_end(&mut reply)).expect("the reply, then EOF");
    assert_eq!(reply, b"reply");
}

/// A client that fills its window towards a closed peer parks, and wakes to
/// the reset: the dropped bytes give it no room to write more.
#[test]
fn a_writer_parked_on_a_closed_peer_wakes_to_the_reset() {
    let (mut sim, mut client, server) = connected();
    drop(server);
    let window = sim.send_window_bytes(client.connection_id());
    let flood = vec![7_u8; 2 * window];
    assert!(
        matches!(poll_write_once(&mut client, &flood), Poll::Ready(Ok(taken)) if taken == window),
        "one write takes the whole window"
    );
    let error = drive(&mut sim, client.write(&flood)).expect_err("the parked write fails");
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
}

/// Several chunks reach the closed socket: it is reset once.
#[test]
fn a_closed_socket_answers_with_one_reset() {
    let (mut sim, mut client, server) = connected();
    let closed = server.connection_id();
    drop(server);
    for _ in 0..3 {
        assert!(matches!(
            poll_write_once(&mut client, b"chunk"),
            Poll::Ready(Ok(5))
        ));
    }
    while sim.close_reason(closed) != CloseReason::Aborted {
        assert!(sim.step(), "a chunk reaches the closed socket");
    }
    assert!(
        sim.in_flight_bytes(client.connection_id()) > 0,
        "more chunks are behind the first"
    );
    // The one RST is on the wire: from here on, each step only lands.
    while sim.pending_event_count() > 0 {
        let before = sim.pending_event_count();
        sim.step();
        assert!(sim.pending_event_count() < before, "a second RST");
    }
    assert!(sim.is_send_closed(client.connection_id()));
    assert_eq!(sim.in_flight_bytes(client.connection_id()), 0);
    assert_eq!(sim.pending_event_count(), 0);
}

/// A receive side that is cut, on a stream that is not closed, still
/// discards what arrives and lets the writer go on.
#[test]
fn a_receive_shut_peer_discards_without_a_reset() {
    let (mut sim, mut client, _server) = connected();
    sim.close_connection_asymmetric(client.connection_id(), false, true);
    for _ in 0..3 {
        drive(&mut sim, client.write_all(b"chunk")).expect("write accepted");
        sim.run_until_empty();
    }
    assert_eq!(sim.outstanding_send_bytes(client.connection_id()), 0);
    assert_eq!(sim.close_reason(client.connection_id()), CloseReason::None);
}

/// The scripted close follows the same rule as a drop: unread bytes make it
/// a reset.
#[test]
fn a_scripted_close_with_unread_bytes_resets_the_peer() {
    let (mut sim, client, mut server) = connected();
    drive(&mut sim, server.write_all(b"unread")).expect("write accepted");
    sim.run_until_empty();
    sim.close_connection(client.connection_id());
    let mut byte = [0_u8; 1];
    let error = drive(&mut sim, server.read(&mut byte)).expect_err("the close resets the peer");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
    let error = drive(&mut sim, server.write(b"more")).expect_err("and its writes");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
}

/// A close after a send-side cut is a reset, so data that lands later draws
/// no second RST.
#[test]
fn a_close_after_a_cut_is_a_reset() {
    let (mut sim, client, mut server) = connected();
    assert!(matches!(
        poll_write_once(&mut server, b"reply"),
        Poll::Ready(Ok(5))
    ));
    let closed = client.connection_id();
    sim.close_connection_asymmetric(closed, true, false);
    drop(client);
    assert_eq!(sim.close_reason(closed), CloseReason::Aborted);
    let mut byte = [0_u8; 1];
    let error = drive(&mut sim, server.read(&mut byte)).expect_err("the cut stream is reset");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
}

/// The closer's sends are black-holed: its FIN is lost, and so is the RST
/// that a late write draws. The writer fills its window and waits.
#[test]
fn a_black_hole_swallows_the_reset_of_a_closed_socket() {
    let (mut sim, mut client, server) = connected();
    sim.black_hole_connection(server.connection_id(), true, false);
    drop(server);
    let flood = vec![7_u8; sim.send_window_bytes(client.connection_id())];
    drive(&mut sim, client.write_all(&flood)).expect("the window takes it");
    sim.run_until_empty();
    assert!(poll_write_once(&mut client, b"more").is_pending());
    let mut byte = [0_u8; 1];
    assert!(poll_read_once(&mut client, &mut byte).is_pending());
}

/// A socket that its peer reset sends nothing when it is dropped, with or
/// without unread bytes: no RST waits on the wire, and the pair is gone.
#[test]
fn a_drop_after_a_reset_behind_a_fin_is_silent() {
    for reply in [&b""[..], &b"unread"[..]] {
        let (mut sim, mut client, mut server) = connected();
        drive(&mut sim, server.write_all(reply)).expect("reply accepted");
        drop(server);
        drive(&mut sim, client.write_all(b"late")).expect("the client cannot know yet");
        sim.run_until_empty();
        assert!(sim.is_send_closed(client.connection_id()));
        drop(client);
        assert_eq!(sim.pending_event_count(), 0, "nothing goes on the wire");
    }
}

/// A partition holds the closer's reply and FIN, and the late bytes reach it
/// first: the closed socket drops what it had queued, so the writer sees a
/// reset with no FIN before it.
#[test]
fn a_reset_that_overtakes_the_fin_loses_the_queued_reply() {
    let (mut sim, mut client, mut server) = connected();
    sim.partition_pair(server_ip(), client_ip(), Duration::from_secs(5));
    assert!(matches!(
        poll_write_once(&mut server, b"reply"),
        Poll::Ready(Ok(5))
    ));
    assert!(sim.step(), "the reply stalls under the cut");
    drop(server);
    drive(&mut sim, client.write_all(b"late")).expect("the client cannot know yet");
    let mut byte = [0_u8; 1];
    let error = drive(&mut sim, client.read(&mut byte)).expect_err("the reply is gone");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
}

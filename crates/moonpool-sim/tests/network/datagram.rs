//! UDP between simulated hosts: how long a datagram takes, what loses it, what
//! holds it back, and what a crash leaves of a socket.
//!
//! What a socket shows its application on one host is the contract of
//! `tests/conformance/contract_datagram.rs`, which the Tokio socket meets too.
//! The faults that only datagrams meet are in `tests/chaos/datagram.rs`.

use crate::{wakes::counting_waker, woken_drive::drive};
use futures::future::join;
use moonpool_sim::{
    DatagramProvider, DatagramSocket, DeathNotice, Event, LatencyDistribution,
    NetworkConfiguration, NetworkEvent, PartitionStrategy, SimFaultEvent, SimWorld, Slowness,
    TimeProvider, network::sim::SimUdpSocket,
};
use std::{
    collections::BTreeSet,
    io::{self, ErrorKind},
    net::{IpAddr, SocketAddr},
    task::{Context, Poll, Waker},
    time::Duration,
};

const SEED: u64 = 20_261_224;

fn ip(last_octet: u8) -> IpAddr {
    [10, 0, 1, last_octet].into()
}

/// A network without faults, whose datagrams all take `latency`.
fn quiet(latency: Duration) -> NetworkConfiguration {
    let mut config = NetworkConfiguration::fast_local();
    config.write_latency = LatencyDistribution::Uniform {
        start: latency,
        end: latency,
    };
    config
}

fn world(config: NetworkConfiguration) -> SimWorld {
    SimWorld::new_with_network_config_and_seed(config, SEED)
}

fn try_bind(sim: &mut SimWorld, host: IpAddr, addr: &str) -> io::Result<SimUdpSocket> {
    let network = sim.network_provider(host);
    drive(sim, network.bind_udp(addr))
}

/// A socket on a free port of `host`.
fn bind(sim: &mut SimWorld, host: IpAddr) -> (SimUdpSocket, SocketAddr) {
    let socket = try_bind(sim, host, &SocketAddr::new(host, 0).to_string()).expect("bind");
    let addr = socket.local_addr().expect("local_addr");
    (socket, addr)
}

/// Send one datagram now: nothing holds it back.
fn send(socket: &SimUdpSocket, bytes: &[u8], to: SocketAddr) {
    let sent = socket.poll_send_to(&mut Context::from_waker(Waker::noop()), bytes, to);
    assert!(
        matches!(sent, Poll::Ready(Ok(len)) if len == bytes.len()),
        "{sent:?}"
    );
}

/// Take one datagram, if there is one now.
fn poll_receive(socket: &SimUdpSocket, waker: &Waker) -> Poll<io::Result<Vec<u8>>> {
    let mut buf = vec![0; 65_536];
    socket
        .poll_recv_from(&mut Context::from_waker(waker), &mut buf)
        .map_ok(|(len, _)| buf[..len].to_vec())
}

/// Every datagram that reaches `socket` until the world is quiet.
fn receive_all(sim: &mut SimWorld, socket: &SimUdpSocket) -> Vec<Vec<u8>> {
    sim.run_until_empty();
    std::iter::from_fn(|| match poll_receive(socket, Waker::noop()) {
        Poll::Ready(datagram) => Some(datagram.expect("recv_from")),
        Poll::Pending => None,
    })
    .collect()
}

async fn receive(socket: &SimUdpSocket) -> io::Result<Vec<u8>> {
    let mut buf = vec![0; 65_536];
    let (len, _) = socket.recv_from(&mut buf).await?;
    buf.truncate(len);
    Ok(buf)
}

fn error_kind<T>(answer: Poll<io::Result<T>>) -> Option<ErrorKind> {
    match answer {
        Poll::Ready(Err(error)) => Some(error.kind()),
        Poll::Ready(Ok(_)) | Poll::Pending => None,
    }
}

/// A datagram takes the time a segment of a stream takes: the latency of its
/// write and the one of the pair, times the gray failure of the slower end.
#[test]
fn a_datagram_takes_the_latency_of_its_link() {
    let mut config = quiet(Duration::from_millis(3));
    let pair = Duration::from_millis(10);
    config.chaos.max_pair_latency = pair..pair;
    let mut sim = world(config);
    let (sender, _) = bind(&mut sim, ip(1));
    let (receiver, to) = bind(&mut sim, ip(2));
    for (network, expected) in [(1, 13), (4, 52)] {
        let slowness = Slowness {
            network,
            ..Slowness::HEALTHY
        };
        sim.set_slowness(ip(2), slowness);
        let sent_at = sim.current_time();
        send(&sender, b"x", to);
        drive(&mut sim, receive(&receiver)).expect("recv_from");
        assert_eq!(
            sim.current_time(),
            sent_at + Duration::from_millis(expected)
        );
    }
    assert_eq!(
        sim.pair_latency(ip(1), ip(2)),
        Some(pair),
        "a stream between the two hosts has the same extra latency"
    );
}

/// Each datagram draws its own latency, and a link still keeps the order of
/// those that one address sends to another. Those of two senders overtake each
/// other.
#[test]
fn a_link_keeps_the_order_of_a_flow() {
    let mut config = NetworkConfiguration::fast_local();
    config.write_latency = LatencyDistribution::Uniform {
        start: Duration::from_millis(1),
        end: Duration::from_millis(50),
    };
    let mut sim = world(config);
    let senders = [bind(&mut sim, ip(1)).0, bind(&mut sim, ip(3)).0];
    let (receiver, to) = bind(&mut sim, ip(2));
    for number in 0..64 {
        send(&senders[usize::from(number % 2)], &[number], to);
    }
    let arrived = receive_all(&mut sim, &receiver).concat();
    let (even, odd): (Vec<u8>, Vec<u8>) = arrived.iter().partition(|number| *number % 2 == 0);
    assert_eq!((even.len(), odd.len()), (32, 32));
    assert!(even.is_sorted() && odd.is_sorted(), "{arrived:?}");
    assert!(!arrived.is_sorted(), "the two flows never met");
}

/// A partition holds the bytes of a stream until it heals. It loses a datagram:
/// one that leaves while the link is cut, and one it finds on its way. The
/// other direction works.
#[test]
fn a_partition_loses_datagrams() {
    let cuts: [fn(&SimWorld, Duration); 3] = [
        |sim, duration| sim.partition_pair(ip(1), ip(2), duration),
        |sim, duration| sim.partition_send_from(ip(1), duration),
        |sim, duration| sim.partition_recv_to(ip(2), duration),
    ];
    let latency = Duration::from_millis(10);
    for cut in cuts {
        let mut sim = world(quiet(latency));
        let (near, near_addr) = bind(&mut sim, ip(1));
        let (far, far_addr) = bind(&mut sim, ip(2));

        send(&near, b"on its way", far_addr);
        cut(&sim, latency * 2);
        send(&far, b"back", near_addr);
        assert!(receive_all(&mut sim, &far).is_empty(), "nothing comes late");
        assert_eq!(receive_all(&mut sim, &near), [b"back"]);

        // This link heals before the datagram would land.
        cut(&sim, latency / 2);
        send(&near, b"into the cut", far_addr);
        assert!(receive_all(&mut sim, &far).is_empty(), "nothing comes late");

        send(&near, b"after", far_addr);
        assert_eq!(receive_all(&mut sim, &far), [b"after"]);
    }
}

/// A host answers for a port that nobody holds. The answer takes the way back,
/// so a partition can lose it too, and the sender then learns nothing.
#[test]
fn a_refusal_crosses_the_link() {
    let mut sim = world(quiet(Duration::from_millis(10)));
    let (socket, _) = bind(&mut sim, ip(1));
    drive(&mut sim, socket.connect((ip(2), 53).into())).expect("connect");

    let sent_at = sim.current_time();
    let (answer, sent) = drive(&mut sim, join(receive(&socket), socket.send(b"question")));
    sent.expect("the send itself succeeds");
    assert_eq!(
        answer.expect_err("nobody is there").kind(),
        ErrorKind::ConnectionRefused
    );
    let round_trip = Duration::from_millis(20);
    assert_eq!(sim.current_time(), sent_at + round_trip);

    sim.partition_pair(ip(2), ip(1), Duration::from_secs(5));
    drive(&mut sim, socket.send(b"again")).expect("send");
    let answers = receive_all(&mut sim, &socket);
    assert!(answers.is_empty(), "the link lost the refusal");
}

/// A refusal overtakes the datagrams that wait in the queue, as on Linux.
#[test]
fn a_refusal_comes_before_the_queue() {
    let mut sim = world(quiet(Duration::ZERO));
    let (client, client_addr) = bind(&mut sim, ip(1));
    let (server, server_addr) = bind(&mut sim, ip(2));
    drive(&mut sim, client.connect(server_addr)).expect("connect");
    send(&server, b"last words", client_addr);
    sim.run_until_empty();
    drop(server);
    drive(&mut sim, client.send(b"question")).expect("send");
    sim.run_until_empty();
    let first = error_kind(poll_receive(&client, Waker::noop()));
    assert_eq!(first, Some(ErrorKind::ConnectionRefused));
    assert_eq!(receive_all(&mut sim, &client), [b"last words"]);
}

/// A socket hears a refusal if it comes from the peer that the socket has when
/// the refusal lands, whatever it was connected to when it sent. Each line was
/// seen on Linux 6.18, over a link that answers late.
#[test]
fn a_refusal_is_heard_from_the_peer_of_the_moment() {
    let mut sim = world(quiet(Duration::from_millis(10)));
    let nobody: SocketAddr = (ip(2), 53).into();
    let other: SocketAddr = (ip(3), 53).into();
    for (peer, next_peer, expected) in [
        (Some(nobody), None, Some(ErrorKind::ConnectionRefused)),
        (Some(nobody), Some(other), None),
        (None, None, None),
        (None, Some(nobody), Some(ErrorKind::ConnectionRefused)),
        (None, Some(other), None),
        (Some(other), None, None),
    ] {
        let (socket, _) = bind(&mut sim, ip(1));
        if let Some(peer) = peer {
            drive(&mut sim, socket.connect(peer)).expect("connect");
        }
        send(&socket, b"question", nobody);
        if let Some(peer) = next_peer {
            drive(&mut sim, socket.connect(peer)).expect("connect");
        }
        sim.run_until_empty();
        let heard = error_kind(poll_receive(&socket, Waker::noop()));
        assert_eq!(heard, expected, "connected to {peer:?}, then {next_peer:?}");
    }
}

/// The receive queue is bounded in bytes. It keeps what came first.
#[test]
fn a_full_queue_loses_what_comes_next() {
    let mut config = quiet(Duration::ZERO);
    let mut sim = world(config.clone());
    let (sender, _) = bind(&mut sim, ip(1));
    let (receiver, to) = bind(&mut sim, ip(2));
    for _ in 0..300 {
        send(&sender, b"", to);
    }
    assert_eq!(
        receive_all(&mut sim, &receiver).len(),
        256,
        "what the default buffer of Linux holds"
    );

    config.udp_receive_buffer_bytes = 2_000;
    sim.set_network_config(config);
    let (receiver, to) = bind(&mut sim, ip(2));
    for _ in 0..2 {
        for number in 0..5 {
            send(&sender, &[number], to);
        }
        // Reading them makes room for the next ones.
        assert_eq!(receive_all(&mut sim, &receiver), [[0], [1]]);
    }

    // An empty queue takes a datagram of any length, and then no other.
    send(&sender, &[7; 9_000], to);
    send(&sender, b"no room", to);
    assert_eq!(receive_all(&mut sim, &receiver), [[7; 9_000]]);
}

/// The longest datagram fills what a 16-bit length can say.
#[test]
fn the_address_family_bounds_the_length() {
    let ipv6 = "fd00::1".parse().expect("valid test IP");
    for (host, longest) in [(ip(1), 65_507), (ipv6, 65_527)] {
        let mut sim = world(quiet(Duration::ZERO));
        let (socket, addr) = bind(&mut sim, host);
        send(&socket, &vec![7; longest], addr);
        assert_eq!(receive_all(&mut sim, &socket), [vec![7; longest]]);
        let too_long = drive(&mut sim, socket.send_to(&vec![7; longest + 1], addr));
        assert_eq!(
            too_long.expect_err("one byte too many").kind(),
            ErrorKind::InvalidInput
        );
    }
}

#[test]
fn a_process_has_one_address_and_unicast_only() {
    let mut sim = world(quiet(Duration::ZERO));
    for (addr, expected) in [
        ("10.0.1.9:53", ErrorKind::AddrNotAvailable),
        ("[::]:53", ErrorKind::AddrNotAvailable),
        ("dns.example:53", ErrorKind::InvalidInput),
        ("10.0.1.1", ErrorKind::InvalidInput),
    ] {
        let refused = try_bind(&mut sim, ip(1), addr);
        assert_eq!(refused.expect_err(addr).kind(), expected, "{addr}");
    }

    let (socket, addr) = bind(&mut sim, ip(1));
    for (to, expected) in [
        ("255.255.255.255:53", ErrorKind::PermissionDenied),
        ("224.0.0.251:5353", ErrorKind::Unsupported),
        ("[fd00::2]:53", ErrorKind::InvalidInput),
    ] {
        let to = to.parse().expect("valid test address");
        let refused = drive(&mut sim, socket.send_to(b"x", to));
        assert_eq!(refused.expect_err("no way there").kind(), expected, "{to}");
        let refused = drive(&mut sim, socket.connect(to));
        assert_eq!(refused.expect_err("no way there").kind(), expected, "{to}");
    }

    // The unspecified address is the own host, as on Linux.
    send(&socket, b"home", ([0, 0, 0, 0], addr.port()).into());
    assert_eq!(receive_all(&mut sim, &socket), [b"home"]);
}

/// The kernel of a dead process closes its sockets. What was on its way lands
/// on whoever holds the port by then, and a port that nobody holds refuses.
#[test]
fn a_crash_closes_the_sockets_of_its_host() {
    let mut sim = world(quiet(Duration::from_millis(10)));
    let (client, _) = bind(&mut sim, ip(1));
    let (server, addr) = bind(&mut sim, ip(2));
    drive(&mut sim, client.connect(addr)).expect("connect");
    let (wake_count, waker) = counting_waker();
    assert!(poll_receive(&server, &waker).is_pending());

    drive(&mut sim, client.send(b"on its way")).expect("send");
    sim.kill_connections_for_ip(ip(2), DeathNotice::Silent);
    assert_eq!(
        wake_count.get(),
        1,
        "the receive learns that its socket is gone"
    );
    assert_eq!(
        error_kind(poll_receive(&server, &waker)),
        Some(ErrorKind::BrokenPipe)
    );

    let restarted = try_bind(&mut sim, ip(2), &addr.to_string()).expect("the port is free");
    assert_eq!(receive_all(&mut sim, &restarted), [b"on its way"]);
    // The dead process still holds its handle. Dropping it frees nothing.
    drop(server);
    let taken = try_bind(&mut sim, ip(2), &addr.to_string());
    assert_eq!(taken.expect_err("in use").kind(), ErrorKind::AddrInUse);

    sim.kill_connections_for_ip(ip(2), DeathNotice::Silent);
    drive(&mut sim, client.send(b"anybody?")).expect("send");
    let refused = drive(&mut sim, receive(&client)).expect_err("nobody");
    assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
}

/// As with Tokio, the last poll of a direction replaces the one before it.
#[test]
fn a_datagram_wakes_the_last_poll() {
    let mut sim = world(quiet(Duration::ZERO));
    let (socket, addr) = bind(&mut sim, ip(1));
    let (first, first_waker) = counting_waker();
    let (last, last_waker) = counting_waker();
    assert!(poll_receive(&socket, &first_waker).is_pending());
    assert!(poll_receive(&socket, &last_waker).is_pending());
    send(&socket, b"x", addr);
    sim.run_until_empty();
    assert_eq!((first.get(), last.get()), (0, 1));
}

#[test]
fn a_socket_fails_once_its_world_is_over() {
    let mut sim = world(quiet(Duration::ZERO));
    let (socket, addr) = bind(&mut sim, ip(1));
    let (wake_count, waker) = counting_waker();
    assert!(poll_receive(&socket, &waker).is_pending());
    sim.schedule_event(Event::Shutdown, Duration::ZERO);
    sim.step();
    assert_eq!(wake_count.get(), 1);
    assert!(error_kind(poll_receive(&socket, &waker)).is_some());

    drop(sim);
    assert!(error_kind(poll_receive(&socket, &waker)).is_some());
    let mut context = Context::from_waker(&waker);
    assert!(error_kind(socket.poll_send_to(&mut context, b"x", addr)).is_some());
    socket.local_addr().expect_err("no world, no address");
}

/// Let the engine roll its random faults: they strike before an event.
fn roll_faults(sim: &mut SimWorld) {
    sim.schedule_event(Event::Network(NetworkEvent::Maintenance), Duration::ZERO);
    sim.step();
}

/// The random partitions also reach a host without any connection.
#[test]
fn random_partitions_cut_hosts_that_only_use_udp() {
    let mut config = quiet(Duration::ZERO);
    config.chaos.partition_rate = f64::INFINITY;
    config.chaos.partition_duration = Duration::from_secs(1)..Duration::from_secs(2);
    config.chaos.partition_strategy = PartitionStrategy::IsolateSingle;
    let mut sim = world(config);
    let _left = bind(&mut sim, ip(1));
    let _right = bind(&mut sim, ip(2));
    roll_faults(&mut sim);
    assert!(sim.is_partitioned(ip(1), ip(2)) || sim.is_partitioned(ip(2), ip(1)));
}

/// A random clog holds what its host sends, what it receives, or both, until
/// the last clog of that side ends. It loses nothing, and it does not hold what
/// the host sends to itself.
#[test]
fn random_clogs_hold_the_datagrams_of_their_host() {
    let mut directions = BTreeSet::new();
    for seed in 0..32 {
        let mut config = quiet(Duration::ZERO);
        config.chaos.clog_rate = f64::INFINITY;
        config.chaos.clog_duration = Duration::from_secs(1)..Duration::from_secs(9);
        let mut sim = SimWorld::new_with_network_config_and_seed(config, seed);
        let (left, left_addr) = bind(&mut sim, ip(1));
        let (right, right_addr) = bind(&mut sim, ip(2));
        roll_faults(&mut sim);
        roll_faults(&mut sim);
        // No other clog from here on. Those in force run to their end.
        sim.enter_recovery_mode();

        let faults = sim.take_faults();
        let held_until = |host: IpAddr, side: &str| {
            let ends = faults.iter().filter_map(|record| match &record.event {
                SimFaultEvent::InterfaceClogged {
                    ip,
                    direction,
                    duration_ms,
                } if *ip == host.to_string() && [side, "both"].contains(&direction.as_str()) => {
                    Some(record.time_ms + duration_ms)
                }
                _ => None,
            });
            Duration::from_millis(ends.max().unwrap_or(0))
        };
        for record in &faults {
            if let SimFaultEvent::InterfaceClogged { direction, .. } = &record.event {
                directions.insert(direction.clone());
            }
        }

        let time = sim.time_provider();
        let cross = async |from: &SimUdpSocket, to: &SimUdpSocket, addr: SocketAddr| {
            from.send_to(b"held", addr).await.expect("send_to");
            assert_eq!(receive(to).await.expect("recv_from"), b"held");
            time.now()
        };
        drive(&mut sim, cross(&left, &left, left_addr));
        assert!(sim.current_time() < Duration::from_secs(1), "seed {seed}");
        let (there, back) = drive(
            &mut sim,
            join(
                cross(&left, &right, right_addr),
                cross(&right, &left, left_addr),
            ),
        );
        for (arrived, from, to) in [(there, ip(1), ip(2)), (back, ip(2), ip(1))] {
            let expected = held_until(from, "send").max(held_until(to, "recv"));
            assert!(
                arrived.abs_diff(expected) < Duration::from_millis(5),
                "seed {seed}: from {from} at {arrived:?}, held until {expected:?}"
            );
        }
    }
    let all = ["both", "recv", "send"].map(str::to_owned);
    assert_eq!(directions, BTreeSet::from(all));
}

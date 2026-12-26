use crate::poll_io::{poll_read_once, poll_write_once};
use crate::sync_drive::drive;
use crate::woken_drive::drive as drive_woken;
use futures::{
    future::{Either, select},
    io::AsyncReadExt,
};
use moonpool_sim::{
    DeathNotice, Event, NetworkProvider, SimFaultEvent, SimWorld, TcpListenerTrait,
    network::config::{LatencyDistribution, NetworkConfiguration},
    reset_rng_call_count, rng_call_count,
};
use std::{
    future::Future,
    io,
    net::IpAddr,
    pin::{Pin, pin},
    task::Poll,
    time::Duration,
};

fn ip(last_octet: u8) -> IpAddr {
    format!("10.0.1.{last_octet}")
        .parse()
        .expect("valid test IP")
}

/// Test basic partition functionality by directly testing the `SimWorld` API
#[test]
fn test_partition_api() {
    let sim = SimWorld::new_with_network_config(NetworkConfiguration::fast_local());

    let client_ip: IpAddr = "127.0.0.1".parse().unwrap();
    let server_ip: IpAddr = "192.168.1.1".parse().unwrap();

    // Test that initially no partition exists
    assert!(!sim.is_partitioned(client_ip, server_ip));

    // Create a partition between IPs
    sim.partition_pair(client_ip, server_ip, Duration::from_secs(10));

    // Verify partition is active
    assert!(sim.is_partitioned(client_ip, server_ip));

    // Verify it's directional (server -> client should not be partitioned)
    assert!(!sim.is_partitioned(server_ip, client_ip));

    // Test manual restoration
    sim.restore_partition(client_ip, server_ip);
    assert!(!sim.is_partitioned(client_ip, server_ip));
}

/// A partition cuts a machine from the others, never from itself: its own
/// traffic does not reach the network.
#[test]
fn no_partition_cuts_a_process_from_itself() {
    let sim = SimWorld::new_with_network_config(NetworkConfiguration::fast_local());
    let own = ip(1);
    sim.partition_send_from(own, Duration::from_secs(5));
    sim.partition_recv_to(own, Duration::from_secs(5));
    assert!(!sim.is_partitioned(own, own));
    assert!(sim.is_partitioned(own, ip(2)) && sim.is_partitioned(ip(2), own));
}

/// Test send partition functionality
#[test]
fn test_send_partition_api() {
    let sim = SimWorld::new_with_network_config(NetworkConfiguration::fast_local());

    let client_ip: IpAddr = "127.0.0.1".parse().unwrap();
    let server_ip: IpAddr = "192.168.1.1".parse().unwrap();

    // Block all sends from client
    sim.partition_send_from(client_ip, Duration::from_secs(5));

    // Client should not be able to send to any IP
    assert!(sim.is_partitioned(client_ip, server_ip));
    assert!(sim.is_partitioned(client_ip, "10.0.0.1".parse().unwrap()));

    // But server should still be able to send to client
    assert!(!sim.is_partitioned(server_ip, client_ip));
}

/// Test receive partition functionality
#[test]
fn test_receive_partition_api() {
    let sim = SimWorld::new_with_network_config(NetworkConfiguration::fast_local());

    let client_ip: IpAddr = "127.0.0.1".parse().unwrap();
    let server_ip: IpAddr = "192.168.1.1".parse().unwrap();

    // Block all receives to server
    sim.partition_recv_to(server_ip, Duration::from_secs(5));

    // Any IP should not be able to send to server
    assert!(sim.is_partitioned(client_ip, server_ip));
    assert!(sim.is_partitioned("10.0.0.1".parse().unwrap(), server_ip));

    // But server should still be able to send to others
    assert!(!sim.is_partitioned(server_ip, client_ip));
}

/// Test automatic partition restoration through events
#[test]
fn test_automatic_partition_restoration() {
    let mut sim = SimWorld::new_with_network_config(NetworkConfiguration::fast_local());

    let client_ip: IpAddr = "127.0.0.1".parse().unwrap();
    let server_ip: IpAddr = "192.168.1.1".parse().unwrap();

    // Very short partition for automatic restoration test
    sim.partition_pair(client_ip, server_ip, Duration::from_millis(50));

    // Verify partition is active
    assert!(sim.is_partitioned(client_ip, server_ip));

    // Run simulation to process events
    sim.run_until_empty();

    // Partition should be automatically restored
    assert!(!sim.is_partitioned(client_ip, server_ip));
}

/// Test multiple partition types simultaneously  
#[test]
fn test_multiple_partition_types() {
    let sim = SimWorld::new_with_network_config(NetworkConfiguration::fast_local());

    let client_ip: IpAddr = "127.0.0.1".parse().unwrap();
    let server_ip: IpAddr = "192.168.1.1".parse().unwrap();

    // Apply both send and receive partitions
    sim.partition_send_from(client_ip, Duration::from_secs(10));
    sim.partition_recv_to(server_ip, Duration::from_secs(10));

    // Both should be in effect
    assert!(sim.is_partitioned(client_ip, server_ip));

    // Even if we remove the send partition, receive partition should still block
    // (This tests that multiple partition types are checked)
    sim.restore_partition(client_ip, server_ip); // This won't affect send/recv partitions
    assert!(sim.is_partitioned(client_ip, server_ip)); // Still blocked by recv partition
}

/// Test partition behavior - sends should fail during partitions
#[test]
fn test_partition_behavior() {
    let sim = SimWorld::new_with_network_config(NetworkConfiguration::fast_local());

    let client_ip: IpAddr = "127.0.0.1".parse().unwrap();
    let server_ip: IpAddr = "192.168.1.1".parse().unwrap();

    // Create partition - sends should fail during partition
    sim.partition_pair(client_ip, server_ip, Duration::from_secs(10));
    assert!(sim.is_partitioned(client_ip, server_ip));

    // Restore partition
    sim.restore_partition(client_ip, server_ip);
    assert!(!sim.is_partitioned(client_ip, server_ip));
}

#[test]
fn restoring_a_pair_heals_both_directions() {
    let sim = SimWorld::new_with_network_config(NetworkConfiguration::fast_local());
    let first: IpAddr = "10.0.1.1".parse().unwrap();
    let second: IpAddr = "10.0.1.2".parse().unwrap();
    sim.partition_pair(first, second, Duration::from_secs(10));
    sim.partition_pair(second, first, Duration::from_secs(10));
    assert!(sim.is_partitioned(first, second));
    assert!(sim.is_partitioned(second, first));

    sim.restore_partition(first, second);

    assert!(!sim.is_partitioned(first, second));
    assert!(!sim.is_partitioned(second, first));
}

/// Test that fault events are recorded by the engine during partition
/// operations, in order. The engine records faults internally; the runner
/// (or a test, like here) drains them via `take_faults()`.
#[test]
fn test_partition_fault_timeline() {
    let sim = SimWorld::new_with_network_config(NetworkConfiguration::fast_local());

    let a: IpAddr = "10.0.1.1".parse().unwrap();
    let b: IpAddr = "10.0.1.2".parse().unwrap();

    // Create and restore partition
    sim.partition_pair(a, b, Duration::from_secs(10));
    sim.restore_partition(a, b);

    // Also test directional partitions
    sim.partition_send_from(a, Duration::from_secs(5));
    sim.partition_recv_to(b, Duration::from_secs(5));

    // Drain the engine-recorded faults
    let faults = sim.take_faults();
    assert_eq!(faults.len(), 4, "should have 4 fault events");

    // Verify event types in order
    assert!(
        matches!(&faults[0].event, SimFaultEvent::PartitionCreated { from, to } if from == "10.0.1.1" && to == "10.0.1.2")
    );
    assert!(matches!(
        &faults[1].event,
        SimFaultEvent::PartitionHealed { .. }
    ));
    assert!(matches!(
        &faults[2].event,
        SimFaultEvent::SendPartitionCreated { ip } if ip == "10.0.1.1"
    ));
    assert!(matches!(
        &faults[3].event,
        SimFaultEvent::RecvPartitionCreated { ip } if ip == "10.0.1.2"
    ));

    // A second drain returns nothing
    assert!(sim.take_faults().is_empty());
}

/// A partition must never punch a hole in an established byte stream.
///
/// Regression for the interior-hole bug: the engine used to drop the queued
/// chunk of a partitioned connection while leaving later chunks flowing, so the
/// peer silently read the suffix in place of the missing range. A framed
/// protocol (h2 on top of this transport) then parsed later traffic as the
/// remainder of an earlier frame.
#[test]
fn a_partition_between_chunks_never_leaves_a_hole_in_the_stream() {
    const FIRST: &[u8] = b"first-chunk-of-the-frame";
    const SECOND: &[u8] = b"second-chunk-of-the-frame";
    const PARTITION: Duration = Duration::from_millis(200);

    let mut sim =
        SimWorld::new_with_network_config_and_seed(NetworkConfiguration::fast_local(), 20_240_183);
    let client_ip = ip(1);
    let server_ip = ip(2);

    let server_provider = sim.network_provider(server_ip);
    let listener = drive(&mut sim, server_provider.bind("10.0.1.2:8080")).expect("bind");
    let client_provider = sim.network_provider(client_ip);
    let mut client = drive(&mut sim, client_provider.connect("10.0.1.2:8080")).expect("connect");
    let (mut server, _) = drive(&mut sim, listener.accept()).expect("accept");
    sim.run_until_empty();
    assert_eq!(sim.pending_event_count(), 0, "the handshake has settled");

    let capacity = sim.available_send_bytes(client.connection_id());
    assert_eq!(
        poll_write_once(&mut client, FIRST).map(|result| result.expect("first chunk is accepted")),
        Poll::Ready(FIRST.len())
    );

    // The partition strikes after the chunk is queued but before the engine
    // drains it: exactly the window that used to swallow the bytes.
    sim.partition_pair(client_ip, server_ip, PARTITION);
    assert!(sim.step(), "the engine drains the queued send");

    assert_eq!(
        sim.available_send_bytes(client.connection_id()),
        capacity - FIRST.len(),
        "a partitioned send holds its bytes instead of dropping them"
    );
    let mut byte = [0_u8; 1];
    assert!(
        poll_read_once(&mut server, &mut byte).is_pending(),
        "no byte crosses an active partition"
    );

    // Healing releases the stalled chunk, and the next chunk follows it.
    sim.run_until_empty();
    assert!(
        !sim.is_partitioned(client_ip, server_ip),
        "partition healed"
    );
    assert_eq!(
        poll_write_once(&mut client, SECOND)
            .map(|result| result.expect("second chunk is accepted")),
        Poll::Ready(SECOND.len())
    );
    sim.run_until_empty();

    let mut received = vec![0_u8; FIRST.len() + SECOND.len()];
    drive(&mut sim, server.read_exact(&mut received)).expect("both chunks arrive");
    assert_eq!(
        received,
        [FIRST, SECOND].concat(),
        "the peer reads the original bytes in order, with no interior hole"
    );
}

/// Healing a partition early releases the bytes it stalled, right away.
///
/// The stalled stream is re-driven by the heal itself, not by the deadline it
/// stalled under: a `FaultContext::heal_partition` (which cuts for an hour and
/// heals by hand) must not leave the connection waiting out that hour.
#[test]
fn healing_a_partition_releases_the_stalled_bytes_immediately() {
    const PAYLOAD: &[u8] = b"payload-held-by-the-partition";
    const CUT: Duration = Duration::from_hours(1);

    let mut sim =
        SimWorld::new_with_network_config_and_seed(NetworkConfiguration::fast_local(), 20_240_183);
    let client_ip = ip(1);
    let server_ip = ip(2);

    let server_provider = sim.network_provider(server_ip);
    let listener = drive(&mut sim, server_provider.bind("10.0.1.2:8080")).expect("bind");
    let client_provider = sim.network_provider(client_ip);
    let mut client = drive(&mut sim, client_provider.connect("10.0.1.2:8080")).expect("connect");
    let (mut server, _) = drive(&mut sim, listener.accept()).expect("accept");
    sim.run_until_empty();

    sim.partition_pair(client_ip, server_ip, CUT);
    assert_eq!(
        poll_write_once(&mut client, PAYLOAD).map(|result| result.expect("payload is accepted")),
        Poll::Ready(PAYLOAD.len())
    );
    assert!(sim.step(), "the engine drains the queued send");
    let stalled_at = sim.current_time();
    let mut byte = [0_u8; 1];
    assert!(poll_read_once(&mut server, &mut byte).is_pending());

    sim.restore_partition(client_ip, server_ip);
    let mut received = vec![0_u8; PAYLOAD.len()];
    drive(&mut sim, server.read_exact(&mut received)).expect("the payload arrives");

    assert_eq!(received, PAYLOAD);
    assert!(
        sim.current_time().saturating_sub(stalled_at) < Duration::from_secs(1),
        "healing re-drives the stream instead of waiting out the cut"
    );
}

/// A send-wide partition stalls the stream too, and its own clear event
/// resumes it.
#[test]
fn a_send_partition_stalls_the_stream_until_it_clears() {
    const PAYLOAD: &[u8] = b"payload-held-by-the-send-cut";
    const CUT: Duration = Duration::from_millis(200);

    let mut sim =
        SimWorld::new_with_network_config_and_seed(NetworkConfiguration::fast_local(), 20_240_183);
    let client_ip = ip(1);
    let server_ip = ip(2);

    let server_provider = sim.network_provider(server_ip);
    let listener = drive(&mut sim, server_provider.bind("10.0.1.2:8080")).expect("bind");
    let client_provider = sim.network_provider(client_ip);
    let mut client = drive(&mut sim, client_provider.connect("10.0.1.2:8080")).expect("connect");
    let (mut server, _) = drive(&mut sim, listener.accept()).expect("accept");
    sim.run_until_empty();

    sim.partition_send_from(client_ip, CUT);
    assert_eq!(
        poll_write_once(&mut client, PAYLOAD).map(|result| result.expect("payload is accepted")),
        Poll::Ready(PAYLOAD.len())
    );
    assert!(sim.step(), "the engine drains the queued send");
    let mut byte = [0_u8; 1];
    assert!(poll_read_once(&mut server, &mut byte).is_pending());

    let mut received = vec![0_u8; PAYLOAD.len()];
    drive(&mut sim, server.read_exact(&mut received)).expect("the payload arrives once it clears");

    assert_eq!(received, PAYLOAD);
    assert!(
        sim.current_time() >= CUT,
        "the bytes waited for the send partition to clear"
    );
}

/// A short partition on a pair, a sender or a receiver that a long one
/// already cuts never shortens it: the later deadline stays in force, as
/// clogs already do (FDB `clogPairFor`: `u = max(u, now + t)`).
#[test]
fn a_short_partition_never_shortens_a_long_one() {
    let long = Duration::from_mins(1);
    let short = Duration::from_secs(2);
    for cut in [
        |sim: &SimWorld, duration| sim.partition_pair(ip(1), ip(2), duration),
        |sim: &SimWorld, duration| sim.partition_send_from(ip(1), duration),
        |sim: &SimWorld, duration| sim.partition_recv_to(ip(2), duration),
    ] {
        let mut sim = SimWorld::new_with_network_config(NetworkConfiguration::fast_local());
        cut(&sim, long);
        cut(&sim, short);
        let timer = sim.sleep(Duration::from_secs(3));
        drive(&mut sim, timer).expect("sleep");
        assert!(
            sim.is_partitioned(ip(1), ip(2)),
            "the 60 s cut is still in force after the 2 s one would have ended"
        );
        sim.run_until_empty();
        assert_eq!(sim.now(), long, "the cut heals at its own deadline");
        assert!(!sim.is_partitioned(ip(1), ip(2)));
    }
}

/// A random clog holds the connections of a machine to others, not its own:
/// the interface it clogs is the one to the network.
#[test]
fn no_clog_holds_a_connection_of_a_process_to_itself() {
    const CLOG: Duration = Duration::from_secs(5);
    let mut network = NetworkConfiguration::fast_local();
    network.chaos.clog_rate = f64::INFINITY;
    network.chaos.clog_duration = CLOG..CLOG + Duration::from_millis(1);
    let mut sim = SimWorld::new_with_network_config_and_seed(network, 7);
    let provider = sim.network_provider(ip(1));
    let listener = drive(&mut sim, provider.bind("10.0.1.1:8080")).expect("bind");
    let mut client = drive(&mut sim, provider.connect("10.0.1.1:8080")).expect("connect");
    let (mut server, _) = drive(&mut sim, listener.accept()).expect("accept");
    for _ in 0..4 {
        assert!(poll_write_once(&mut client, b"ping").is_ready());
        let mut read = [0_u8; 4];
        drive(&mut sim, server.read_exact(&mut read)).expect("read");
        assert_eq!(&read, b"ping");
    }
    assert!(
        sim.current_time() < CLOG,
        "a clog held the loopback: {:?}",
        sim.current_time()
    );
    assert!(
        !sim.take_faults()
            .iter()
            .any(|record| record.event.kind() == "interface_clogged")
    );
}

const SERVER: &str = "10.0.1.2:8080";
const SECOND: Duration = Duration::from_secs(1);

/// What happens to the world at an instant after the start of a connect.
type Step = (Duration, fn(&SimWorld));

/// Connects a client to a server while `steps` happen. The latency of the
/// connect is one second. Answers how long it takes, and how it ends.
fn connect_across(steps: &[Step]) -> (Duration, Result<(), io::ErrorKind>) {
    let mut config = NetworkConfiguration::fast_local();
    config.connect_latency = LatencyDistribution::Uniform {
        start: SECOND,
        end: SECOND,
    };
    let mut sim = SimWorld::new_with_network_config_and_seed(config, 20_261_226);
    let server = sim.network_provider(ip(2));
    let listener = drive_woken(&mut sim, server.bind(SERVER)).expect("bind");
    let started = sim.current_time();
    let client = sim.network_provider(ip(1));
    let mut connect = pin!(client.connect(SERVER));
    for (at, step) in steps {
        let wait = sim.sleep((started + *at).saturating_sub(sim.current_time()));
        let is_waiting = is_first(&mut sim, wait, connect.as_mut());
        assert!(is_waiting, "the connect ends before {at:?}");
        step(&sim);
    }
    let answer = drive_woken(&mut sim, connect);
    let elapsed = sim.current_time().saturating_sub(started);
    if answer.is_ok() {
        drive_woken(&mut sim, listener.accept()).expect("the server sees the connection");
    }
    (elapsed, answer.map(drop).map_err(|error| error.kind()))
}

/// Whether `wait` ends before `other`.
fn is_first(sim: &mut SimWorld, wait: impl Future + Unpin, other: Pin<&mut impl Future>) -> bool {
    matches!(drive_woken(sim, select(wait, other)), Either::Left(_))
}

const HOUR: Duration = Duration::from_hours(1);
const CUT_THERE: fn(&SimWorld) = |sim| sim.partition_pair(ip(1), ip(2), HOUR);
const CUT_BACK: fn(&SimWorld) = |sim| sim.partition_pair(ip(2), ip(1), HOUR);
const HEAL: fn(&SimWorld) = |sim| sim.restore_partition(ip(1), ip(2));

/// No handshake crosses a cut link. A partition of the way there, or of the way
/// back, holds the connect until the heal, also when it comes while the SYN is
/// on its way. A cut that heals before the answer is due holds nothing.
#[test]
fn a_connect_waits_for_the_heal_of_a_partition() {
    let half = SECOND / 2;
    for cut in [CUT_THERE, CUT_BACK] {
        assert_eq!(connect_across(&[]), (SECOND, Ok(())), "no partition");
        for cut_at in [Duration::ZERO, half] {
            let steps = [(cut_at, cut), (5 * SECOND, HEAL)];
            assert_eq!(connect_across(&steps), (5 * SECOND, Ok(())), "{cut_at:?}");
        }
        let short = [(Duration::ZERO, cut), (half, HEAL)];
        assert_eq!(connect_across(&short), (SECOND, Ok(())), "a short cut");
    }
}

/// The end of a cut releases the connect as a heal does: a cut of all that the
/// client sends, or of all that the server receives. When two cuts hold it, the
/// last one counts.
#[test]
fn a_connect_goes_on_when_the_last_partition_ends() {
    let steps: [Step; 2] = [
        (Duration::ZERO, |sim| {
            sim.partition_send_from(ip(1), 3 * SECOND);
        }),
        (Duration::ZERO, |sim| {
            sim.partition_recv_to(ip(2), 7 * SECOND);
        }),
    ];
    assert_eq!(connect_across(&steps[..1]), (3 * SECOND, Ok(())));
    assert_eq!(connect_across(&steps), (7 * SECOND, Ok(())));
}

/// A partition that lasts longer than the SYN retries of Linux fails the connect
/// 127 seconds after the call.
#[test]
fn a_connect_across_a_long_partition_times_out() {
    let timed_out = (127 * SECOND, Err(io::ErrorKind::TimedOut));
    for cut_at in [Duration::ZERO, SECOND / 2] {
        assert_eq!(connect_across(&[(cut_at, CUT_BACK)]), timed_out);
    }
}

/// A server that is gone refuses the connect at the heal, and not before: the
/// refusal does not cross the cut either.
#[test]
fn a_refusal_waits_for_the_heal_of_a_partition() {
    let mut sim =
        SimWorld::new_with_network_config_and_seed(NetworkConfiguration::fast_local(), 20_261_227);
    sim.partition_pair(ip(2), ip(1), 5 * SECOND);
    let started = sim.current_time();
    let client = sim.network_provider(ip(1));
    let answer = drive_woken(&mut sim, client.connect(SERVER));
    let kind = answer.map(drop).map_err(|error| error.kind());
    assert_eq!(kind, Err(io::ErrorKind::ConnectionRefused));
    assert_eq!(sim.current_time().saturating_sub(started), 5 * SECOND);
}

/// A connect that is dropped while a partition holds it leaves nothing: the
/// server sees no connection after the heal.
#[test]
fn a_connect_dropped_in_a_partition_leaves_nothing() {
    let mut sim =
        SimWorld::new_with_network_config_and_seed(NetworkConfiguration::fast_local(), 20_261_228);
    let server = sim.network_provider(ip(2));
    let listener = drive_woken(&mut sim, server.bind(SERVER)).expect("bind");
    sim.partition_pair(ip(1), ip(2), HOUR);
    let client = sim.network_provider(ip(1));
    {
        let connect = pin!(client.connect(SERVER));
        let wait = sim.sleep(5 * SECOND);
        assert!(is_first(&mut sim, wait, connect), "the partition holds it");
    }
    HEAL(&sim);
    let wait = sim.sleep(5 * SECOND);
    let is_quiet = is_first(&mut sim, wait, pin!(listener.accept()));
    assert!(is_quiet, "nobody connects");
}

/// A server that dies has no socket for a connect that did not arrive. The
/// connect finds at the heal what is there then: nothing that listens, or the
/// server that restarted. A connect with no partition does the same.
#[test]
fn a_connect_meets_the_server_that_lives_at_its_arrival() {
    for is_cut in [false, true] {
        for restarts in [false, true] {
            let mut config = NetworkConfiguration::fast_local();
            let latency = if is_cut { SECOND } else { 5 * SECOND };
            config.connect_latency = LatencyDistribution::Uniform {
                start: latency,
                end: latency,
            };
            let mut sim = SimWorld::new_with_network_config_and_seed(config, 20_261_229);
            let server = sim.network_provider(ip(2));
            let dead = drive_woken(&mut sim, server.bind(SERVER)).expect("bind");
            if is_cut {
                sim.partition_pair(ip(1), ip(2), 5 * SECOND);
            }
            let client = sim.network_provider(ip(1));
            let mut connect = pin!(client.connect(SERVER));
            let wait = sim.sleep(2 * SECOND);
            assert!(is_first(&mut sim, wait, connect.as_mut()), "on its way");
            sim.kill_connections_for_ip(ip(2), DeathNotice::Reset);
            drop(dead);
            let mut alive = None;
            if restarts {
                alive = Some(drive_woken(&mut sim, server.bind(SERVER)).expect("bind again"));
            }
            let answer = drive_woken(&mut sim, connect).map(drop);
            let expected = if alive.is_some() {
                Ok(())
            } else {
                Err(io::ErrorKind::ConnectionRefused)
            };
            let answer = answer.map_err(|error| error.kind());
            assert_eq!(answer, expected, "cut {is_cut}, restarts {restarts}");
        }
    }
}

/// The end of the world ends every connect, also across a cut: nobody waits for
/// a heal that no longer matters.
#[test]
fn a_shutdown_ends_the_connects_of_a_partition() {
    let mut sim =
        SimWorld::new_with_network_config_and_seed(NetworkConfiguration::fast_local(), 20_261_230);
    let server = sim.network_provider(ip(2));
    let _listener = drive_woken(&mut sim, server.bind(SERVER)).expect("bind");
    sim.partition_pair(ip(1), ip(2), HOUR);
    let client = sim.network_provider(ip(1));
    let mut held = pin!(client.connect(SERVER));
    let wait = sim.sleep(SECOND);
    assert!(is_first(&mut sim, wait, held.as_mut()), "the cut holds it");
    let over = sim.current_time();
    sim.schedule_event(Event::Shutdown, Duration::ZERO);
    assert!(drive_woken(&mut sim, held).is_err(), "the world is over");
    let refused = drive_woken(&mut sim, client.connect(SERVER));
    assert!(refused.is_err(), "nothing listens");
    let after = sim.current_time().saturating_sub(over);
    assert!(after < SECOND, "both end at once, not after {after:?}");
}

/// A connect that a cut stops while it waits for a full backlog gives its turn
/// to the next one, and no connect behind it waits for the heal.
#[test]
fn a_cut_connect_does_not_hold_the_backlog() {
    let mut config = NetworkConfiguration::fast_local();
    config.accept_backlog_capacity = 1;
    let mut sim = SimWorld::new_with_network_config_and_seed(config, 20_261_231);
    let server = sim.network_provider(ip(2));
    let listener = drive_woken(&mut sim, server.bind(SERVER)).expect("bind");
    let clients = [ip(1), ip(3)].map(|ip| sim.network_provider(ip));
    let _first = drive_woken(&mut sim, clients[1].connect(SERVER)).expect("one slot");
    let mut cut = pin!(clients[0].connect(SERVER));
    let mut next = pin!(clients[1].connect(SERVER));
    for waiting in [cut.as_mut(), next.as_mut()] {
        let wait = sim.sleep(SECOND);
        assert!(is_first(&mut sim, wait, waiting), "the backlog is full");
    }
    CUT_THERE(&sim);
    drive_woken(&mut sim, listener.accept()).expect("room for one");
    let ends = drive_woken(&mut sim, select(next, cut));
    let Either::Left((next, _)) = ends else {
        panic!("a cut connect ends first");
    };
    next.expect("the next connect takes the slot");
}

/// A partition that holds a connect draws no random number.
#[test]
fn a_held_connect_draws_nothing() {
    let draws = [&[][..], &[(Duration::ZERO, CUT_THERE), (5 * SECOND, HEAL)]].map(|steps| {
        reset_rng_call_count();
        connect_across(steps).1.expect("connect");
        rng_call_count()
    });
    assert_eq!(draws[0], draws[1]);
}

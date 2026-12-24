//! Unix sockets on a simulated host: how long they take, what bounds them, and
//! what the death of a process leaves of them.
//!
//! What a socket and its file show their application is the contract of
//! `tests/conformance/contract_unix.rs`, which the Tokio sockets meet too. What
//! a crash does to the name of the file is in `tests/storage/sockets.rs`, and a
//! whole program is in `tests/chaos/unix.rs`.

use crate::{wakes::counting_waker, woken_drive::drive};
use futures::{
    future::join,
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
};
use moonpool_sim::{
    DeathNotice, Event, LatencyDistribution, NetworkConfiguration, SimWorld, StorageProvider,
    UnixListenerTrait, UnixSocketProvider, buggify_init, buggify_reset,
    network::sim::{SimUnixListener, SimUnixStream},
};
use std::{
    io::{self, ErrorKind},
    net::IpAddr,
    pin::{Pin, pin},
    task::{Context, Poll, Waker},
    time::Duration,
};

const SEED: u64 = 20_261_224;
const PATH: &str = "server.sock";

fn ip(last_octet: u8) -> IpAddr {
    [10, 0, 1, last_octet].into()
}

/// A network without faults, where each operation takes its own time.
fn quiet() -> NetworkConfiguration {
    let fixed = |millis| LatencyDistribution::Uniform {
        start: Duration::from_millis(millis),
        end: Duration::from_millis(millis),
    };
    let mut config = NetworkConfiguration::fast_local();
    config.bind_latency = fixed(1);
    config.connect_latency = fixed(2);
    config.accept_latency = fixed(4);
    config.write_latency = fixed(8);
    config
}

fn world(config: NetworkConfiguration) -> SimWorld {
    SimWorld::new_with_network_config_and_seed(config, SEED)
}

fn bind(sim: &mut SimWorld, host: IpAddr) -> io::Result<SimUnixListener> {
    let network = sim.network_provider(host);
    drive(sim, network.bind_unix(PATH))
}

/// Connect a program of `host` to a socket on the disk of `disk`.
fn connect(sim: &mut SimWorld, host: IpAddr, disk: IpAddr) -> io::Result<SimUnixStream> {
    let network = sim.network_provider(host).with_disk_of(disk);
    drive(sim, network.connect_unix(PATH))
}

fn pair(sim: &SimWorld) -> (SimUnixStream, SimUnixStream) {
    sim.network_provider(ip(1)).pair_unix().expect("pair_unix")
}

fn poll_read(stream: &mut SimUnixStream, len: usize, waker: &Waker) -> Poll<io::Result<Vec<u8>>> {
    let mut buf = vec![0; len];
    Pin::new(stream)
        .poll_read(&mut Context::from_waker(waker), &mut buf)
        .map_ok(|read| buf[..read].to_vec())
}

fn poll_write(stream: &mut SimUnixStream, bytes: &[u8], waker: &Waker) -> Poll<io::Result<usize>> {
    Pin::new(stream).poll_write(&mut Context::from_waker(waker), bytes)
}

fn poll_accept(listener: &SimUnixListener, waker: &Waker) -> Poll<io::Result<SimUnixStream>> {
    pin!(listener.accept()).poll(&mut Context::from_waker(waker))
}

/// Everything `stream` reads until its end.
fn read_all(sim: &mut SimWorld, stream: &mut SimUnixStream) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    drive(sim, stream.read_to_end(&mut bytes)).map(|_| bytes)
}

fn error_kind<T>(answer: Poll<io::Result<T>>) -> Option<ErrorKind> {
    match answer {
        Poll::Ready(Err(error)) => Some(error.kind()),
        Poll::Ready(Ok(_)) | Poll::Pending => None,
    }
}

#[test]
fn each_operation_takes_its_latency() {
    let mut sim = world(quiet());
    let listener = bind(&mut sim, ip(1)).expect("bind_unix");
    assert_eq!(sim.current_time().as_millis(), 1);
    let mut client = connect(&mut sim, ip(1), ip(1)).expect("connect_unix");
    assert_eq!(sim.current_time().as_millis(), 3);
    let mut server = drive(&mut sim, listener.accept()).expect("accept");
    assert_eq!(sim.current_time().as_millis(), 7);
    drive(&mut sim, client.write_all(b"question")).expect("write_all");
    assert_eq!(
        sim.current_time().as_millis(),
        7,
        "the buffer takes it now, and it is on its way"
    );
    let mut buf = [0; 16];
    let read = drive(&mut sim, server.read(&mut buf)).expect("read");
    assert_eq!(&buf[..read], b"question");
    assert_eq!(sim.current_time().as_millis(), 15);
}

/// Each write draws its own latency, and none passes another.
#[test]
fn bytes_land_in_the_order_of_their_writes() {
    let mut config = quiet();
    config.write_latency = LatencyDistribution::Uniform {
        start: Duration::from_millis(1),
        end: Duration::from_millis(50),
    };
    let mut sim = world(config);
    let (mut writer, mut reader) = pair(&sim);
    let nothing = poll_read(&mut reader, 0, Waker::noop());
    assert!(nothing.is_ready(), "an empty read waits for no byte");
    let sent: Vec<u8> = (0..64).collect();
    for byte in &sent {
        let written = poll_write(&mut writer, &[*byte], Waker::noop());
        assert!(matches!(written, Poll::Ready(Ok(1))), "{written:?}");
    }
    drop(writer);
    let mut reads = Vec::new();
    loop {
        let mut buf = [0; 16];
        match drive(&mut sim, reader.read(&mut buf)).expect("read") {
            0 => break,
            read => reads.push(buf[..read].to_vec()),
        }
    }
    assert_eq!(reads.concat(), sent);
    assert!(reads.len() > 8, "they land one by one: {reads:?}");
}

/// The queue of a listener is bounded, and a connect that finds no place in it
/// fails at once, as a socket that never blocks does on Linux.
#[test]
fn a_full_queue_refuses_the_next_connection() {
    let mut config = quiet();
    config.accept_backlog_capacity = 2;
    let mut sim = world(config);
    let listener = bind(&mut sim, ip(1)).expect("bind_unix");
    let mut clients = Vec::new();
    for _ in 0..2 {
        clients.push(connect(&mut sim, ip(1), ip(1)).expect("connect_unix"));
    }
    let full = connect(&mut sim, ip(1), ip(1)).expect_err("two connections wait");
    assert_eq!(full.kind(), ErrorKind::WouldBlock);
    drive(&mut sim, listener.accept()).expect("accept");
    connect(&mut sim, ip(1), ip(1)).expect("a place is free");
}

/// What a socket takes before its peer reads was counted on Linux 6.18. It
/// depends on the length of the writes: the kernel counts memory, not bytes.
#[test]
fn the_buffer_holds_what_linux_holds() {
    let sim = world(quiet());
    for (len, expected) in [
        (1, 278),
        (100, 27_800),
        (1_000, 93_000),
        (4_096, 180_224),
        (5_000, 170_000),
        (100_000, 236_544),
        (1 << 20, 219_264),
    ] {
        let (mut writer, _reader) = pair(&sim);
        let bytes = vec![7; len];
        let mut held = 0;
        while let Poll::Ready(written) = poll_write(&mut writer, &bytes, Waker::noop()) {
            held += written.expect("write");
        }
        assert_eq!(held, expected, "writes of {len} bytes");
    }
}

/// A writer that found the buffer full goes on once the peer left a quarter in
/// it, as Linux reports a socket writable.
#[test]
fn a_full_writer_waits_for_three_quarters_of_its_buffer() {
    let mut sim = world(quiet());
    let (mut writer, mut reader) = pair(&sim);
    let page = [7; 4_096];
    let (wake_count, waker) = counting_waker();
    let taken = std::iter::from_fn(|| match poll_write(&mut writer, &page, &waker) {
        Poll::Ready(written) => Some(written.expect("write")),
        Poll::Pending => None,
    });
    assert_eq!(taken.count(), 44);
    sim.run_until_empty();
    let read = poll_read(&mut reader, 33 * page.len(), Waker::noop());
    assert!(matches!(&read, Poll::Ready(Ok(bytes)) if bytes.len() == 33 * page.len()));
    assert!(poll_write(&mut writer, &page, &waker).is_pending());
    assert_eq!(wake_count.get(), 0);

    // One byte of a page keeps the memory of the whole page.
    let read = poll_read(&mut reader, page.len() - 1, Waker::noop());
    assert!(read.is_ready());
    assert_eq!(wake_count.get(), 0);
    let read = poll_read(&mut reader, 1, Waker::noop());
    assert!(read.is_ready());
    assert_eq!(wake_count.get(), 1);
    assert!(poll_write(&mut writer, &page, &waker).is_ready());

    // So does one whose last write was cut short. It left six pieces of 36,544
    // bytes, and two of them still take more than a quarter.
    let (mut writer, mut reader) = pair(&sim);
    let cut = poll_write(&mut writer, &vec![7; 1 << 20], Waker::noop());
    assert!(matches!(cut, Poll::Ready(Ok(219_264))), "{cut:?}");
    sim.run_until_empty();
    for (len, goes_on) in [(4 * 36_544, false), (36_544, true)] {
        let read = poll_read(&mut reader, len, Waker::noop());
        assert!(matches!(&read, Poll::Ready(Ok(bytes)) if bytes.len() == len));
        let next = poll_write(&mut writer, &page, Waker::noop());
        assert_eq!(next.is_ready(), goes_on, "after a read of {len} bytes");
    }
}

/// The kernel of a dead process closes its sockets, whatever killed it, and
/// their files stay on its disk. The next start finds them there.
#[test]
fn a_crash_leaves_the_file_of_a_socket() {
    for notice in [DeathNotice::Reset, DeathNotice::Silent] {
        let mut sim = world(quiet());
        let (server, tool) = (ip(1), ip(2));
        let listener = bind(&mut sim, server).expect("bind_unix");
        let mut client = connect(&mut sim, tool, server).expect("connect_unix");
        let mut accepted = drive(&mut sim, listener.accept()).expect("accept");
        let mut waiting = connect(&mut sim, tool, server).expect("connect_unix");
        sim.run_until_empty();
        drive(&mut sim, accepted.write_all(b"last words")).expect("write_all");
        drive(&mut sim, client.write_all(b"on its way")).expect("write_all");

        let (wake_count, waker) = counting_waker();
        assert!(poll_read(&mut waiting, 1, &waker).is_pending());
        assert!(poll_read(&mut accepted, 1, &waker).is_pending());
        sim.kill_connections_for_ip(server, notice);
        assert_eq!(wake_count.get(), 2, "both learn of it at once");
        for dead in [
            error_kind(poll_read(&mut accepted, 1, &waker)),
            error_kind(poll_write(&mut accepted, b"x", &waker)),
            error_kind(poll_accept(&listener, &waker)),
            error_kind(poll_write(&mut client, b"x", &waker)),
        ] {
            assert_eq!(dead, Some(ErrorKind::BrokenPipe));
        }
        let mut last_words = [0; 10];
        drive(&mut sim, client.read_exact(&mut last_words)).expect("what left still lands");
        assert_eq!(&last_words, b"last words");
        for mut peer in [client, waiting] {
            let reset = read_all(&mut sim, &mut peer).expect_err("nobody read its bytes");
            assert_eq!(reset.kind(), ErrorKind::ConnectionReset);
            assert_eq!(read_all(&mut sim, &mut peer).expect("the end"), b"");
        }

        let refused = connect(&mut sim, tool, server).expect_err("a file, and nobody behind it");
        assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
        let stale = bind(&mut sim, server).expect_err("the file is still there");
        assert_eq!(stale.kind(), ErrorKind::AddrInUse);
        let disk = sim.storage_provider(server);
        drive(&mut sim, disk.delete(PATH)).expect("delete");
        let restarted = bind(&mut sim, server).expect("the path is free");

        // The dead process still holds its handles. Dropping them closes
        // nothing of the next one.
        drop((listener, accepted));
        let mut client = connect(&mut sim, tool, server).expect("connect_unix");
        let mut accepted = drive(&mut sim, restarted.accept()).expect("accept");
        drive(&mut sim, client.write_all(b"again")).expect("write_all");
        drop(client);
        assert_eq!(read_all(&mut sim, &mut accepted).expect("read"), b"again");
    }
}

/// The death of a process closes all that it holds, a pair included, and wakes
/// whatever waits there.
#[test]
fn a_death_wakes_whatever_waits() {
    let mut sim = world(quiet());
    let listener = bind(&mut sim, ip(1)).expect("bind_unix");
    let (mut left, mut right) = pair(&sim);
    let (wake_count, waker) = counting_waker();
    let mut context = Context::from_waker(&waker);
    let mut accept = pin!(listener.accept());
    assert!(accept.as_mut().poll(&mut context).is_pending());
    assert!(poll_read(&mut left, 1, &waker).is_pending());
    while poll_write(&mut left, &[7; 4_096], &waker).is_ready() {}
    assert_eq!(wake_count.get(), 0);

    sim.kill_connections_for_ip(ip(1), DeathNotice::Silent);
    assert_eq!(wake_count.get(), 3, "an accept, a read and a write");
    for closed in [
        error_kind(accept.as_mut().poll(&mut context)),
        error_kind(poll_read(&mut left, 1, &waker)),
        error_kind(poll_read(&mut right, 1, &waker)),
    ] {
        assert_eq!(closed, Some(ErrorKind::BrokenPipe));
    }
}

/// A path is on the disk of one process. A program on the same host reaches it
/// there, and a socket dies with the process that made it, not with the disk.
#[test]
fn a_path_is_on_the_disk_of_one_process() {
    let mut sim = world(quiet());
    let _first = bind(&mut sim, ip(1)).expect("bind_unix");
    let missing = connect(&mut sim, ip(2), ip(2)).expect_err("the disk of another process");
    assert_eq!(missing.kind(), ErrorKind::NotFound);
    let _second = bind(&mut sim, ip(2)).expect("another disk");

    let on_first = sim.network_provider(ip(2)).with_disk_of(ip(1));
    let taken = drive(&mut sim, on_first.bind_unix(PATH)).expect_err("the socket of the first");
    assert_eq!(taken.kind(), ErrorKind::AddrInUse);
    let _guest = drive(&mut sim, on_first.bind_unix("guest.sock")).expect("bind_unix");
    let disk = sim.storage_provider(ip(1));
    let names = drive(&mut sim, disk.list_dir(".")).expect("list_dir");
    assert_eq!(names, ["guest.sock", PATH]);

    let on_first = sim.network_provider(ip(3)).with_disk_of(ip(1));
    sim.kill_connections_for_ip(ip(1), DeathNotice::Silent);
    drive(&mut sim, on_first.connect_unix("guest.sock")).expect("its process lives");
    sim.kill_connections_for_ip(ip(2), DeathNotice::Silent);
    let refused = drive(&mut sim, on_first.connect_unix("guest.sock")).expect_err("it died");
    assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
}

/// A call that is dropped before it answers does nothing: no file, no
/// connection, no waker.
#[test]
fn a_dropped_call_leaves_nothing() {
    let mut sim = world(quiet());
    let network = sim.network_provider(ip(1));
    let mut context = Context::from_waker(Waker::noop());
    assert!(
        pin!(network.bind_unix(PATH))
            .poll(&mut context)
            .is_pending()
    );
    sim.run_until_empty();
    let listener = bind(&mut sim, ip(1)).expect("nothing is at the path");

    assert!(
        pin!(network.connect_unix(PATH))
            .poll(&mut context)
            .is_pending()
    );
    let (dropped, dropped_waker) = counting_waker();
    assert!(poll_accept(&listener, &dropped_waker).is_pending());
    sim.run_until_empty();
    assert!(poll_accept(&listener, Waker::noop()).is_pending());

    let _client = connect(&mut sim, ip(1), ip(1)).expect("connect_unix");
    sim.run_until_empty();
    assert_eq!(dropped.get(), 0, "nobody waits there any more");
    assert!(poll_accept(&listener, Waker::noop()).is_ready());
}

#[test]
fn a_socket_fails_once_its_world_is_over() {
    let mut sim = world(quiet());
    let network = sim.network_provider(ip(1));
    let listener = bind(&mut sim, ip(1)).expect("bind_unix");
    let (mut left, _right) = pair(&sim);
    let (wake_count, waker) = counting_waker();
    assert!(poll_read(&mut left, 1, &waker).is_pending());
    sim.schedule_event(Event::Shutdown, Duration::ZERO);
    sim.step();
    assert_eq!(wake_count.get(), 1);
    assert!(error_kind(poll_read(&mut left, 1, &waker)).is_some());
    assert!(error_kind(poll_accept(&listener, &waker)).is_some());

    drop(sim);
    assert!(error_kind(poll_read(&mut left, 1, &waker)).is_some());
    assert!(error_kind(poll_write(&mut left, b"x", &waker)).is_some());
    assert!(error_kind(poll_accept(&listener, &waker)).is_some());
    let mut context = Context::from_waker(&waker);
    assert!(error_kind(Pin::new(&mut left).poll_close(&mut context)).is_some());
    assert!(error_kind(pin!(network.bind_unix(PATH)).poll(&mut context)).is_some());
    assert!(error_kind(pin!(network.connect_unix(PATH)).poll(&mut context)).is_some());
    network.pair_unix().expect_err("no world, no socket");
}

/// Both ends of a Unix connection are on one host, and no link is between them:
/// its faults change neither the bytes nor the time they take.
#[test]
fn no_fault_of_a_link_strikes_a_unix_socket() {
    let mut faulty = quiet();
    let forever = Duration::from_secs(60)..Duration::from_secs(61);
    faulty.chaos.clog_rate = f64::INFINITY;
    faulty.chaos.clog_duration = forever.clone();
    faulty.chaos.partition_rate = f64::INFINITY;
    faulty.chaos.partition_duration = forever.clone();
    faulty.chaos.max_pair_latency = forever;
    faulty.chaos.random_close_probability = 1.0;
    faulty.chaos.random_close_cooldown = Duration::ZERO;
    faulty.chaos.black_hole_probability = 1.0;
    faulty.chaos.black_hole_cooldown = Duration::ZERO;
    faulty.chaos.bit_flip_probability = 1.0;
    faulty.chaos.bit_flip_cooldown = Duration::ZERO;
    faulty.chaos.partial_read_max_bytes = 1;
    faulty.chaos.partial_write_max_bytes = 1;
    faulty.chaos.connect_failure_probability = 1.0;
    let bytes: Vec<u8> = (0..=u8::MAX).cycle().take(1 << 20).collect();
    let mut runs = Vec::new();
    for config in [quiet(), faulty] {
        let mut sim = world(config);
        buggify_init(1.0);
        let listener = bind(&mut sim, ip(1)).expect("bind_unix");
        let mut client = connect(&mut sim, ip(2), ip(1)).expect("connect_unix");
        let mut server = drive(&mut sim, listener.accept()).expect("accept");
        let (sent, read) = drive(
            &mut sim,
            join(
                async {
                    client.write_all(&bytes).await?;
                    client.close().await
                },
                async {
                    let mut read = Vec::new();
                    server.read_to_end(&mut read).await.map(|_| read)
                },
            ),
        );
        buggify_reset();
        sent.expect("write_all");
        assert!(read.expect("read_to_end") == bytes, "every byte, in order");
        runs.push(sim.current_time());
    }
    assert_eq!(runs[0], runs[1]);
}

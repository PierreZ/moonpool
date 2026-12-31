//! `StreamReadiness` tells what the next read or write would do, and does
//! nothing itself. The conformance suite holds both backends to its contract;
//! here is what only a simulated world can show.

use crate::half_close::connected;
use crate::poll_io::{poll_read_once, poll_write_once};
use crate::sync_drive::drive;
use crate::wakes::{WakeCount, counting_waker};
use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use moonpool_sim::{
    NetworkConfiguration, NetworkProvider, SimWorld, StreamReadiness, TcpListenerTrait,
    UnixSocketProvider, buggify_init, buggify_reset,
    network::sim::{SimTcpStream, SimUnixStream},
    rng_call_count, set_sim_seed, sim_random_range,
};
use std::{
    collections::BTreeMap,
    io::{self, IoSlice},
    ops::Range,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, Waker},
    time::Duration,
};

/// The direction of a stream that is asked about.
#[derive(Clone, Copy)]
enum Direction {
    Read,
    Write,
}

fn ready(stream: &impl StreamReadiness, direction: Direction, waker: &Waker) -> bool {
    let cx = &mut Context::from_waker(waker);
    let answer = match direction {
        Direction::Read => stream.poll_read_ready(cx),
        Direction::Write => stream.poll_write_ready(cx),
    };
    matches!(answer, Poll::Ready(Ok(())))
}

/// The bytes stay unread for the network as well: the window of the peer is not
/// given back, and a stream dropped then resets the connection. No draw either,
/// so a loop that asks more often runs the same simulation.
#[test]
fn asking_reads_nothing_and_draws_nothing() {
    let (mut sim, client, mut server) = connected();
    drive(&mut sim, server.write_all(b"unread")).expect("write accepted");
    sim.run_until_empty();

    let draws = rng_call_count();
    for _ in 0..3 {
        assert!(ready(&client, Direction::Read, Waker::noop()));
        assert!(ready(&client, Direction::Write, Waker::noop()));
    }
    assert_eq!(rng_call_count(), draws);
    assert_eq!(sim.unread_bytes(client.connection_id()), 6);
    assert_eq!(sim.outstanding_send_bytes(server.connection_id()), 6);

    drop(client);
    sim.run_until_empty();
    match poll_read_once(&mut server, &mut [0_u8; 1]) {
        Poll::Ready(Err(error)) => assert_eq!(error.kind(), io::ErrorKind::ConnectionReset),
        other => panic!("a drop with unread bytes must reset the peer, got {other:?}"),
    }
}

/// A window that a write found full is ready again once a third of it is free, as
/// `epoll` reports a Linux socket.
#[test]
fn a_full_window_is_ready_again_once_a_third_is_free() {
    let (mut sim, mut client, mut server) = connected();
    let window = sim.send_window_bytes(client.connection_id());
    drive(&mut sim, client.write_all(&vec![0x5a; window - 1])).expect("the window takes it");
    // A short `write` tells Tokio that the window is full, a short `writev` does
    // not: the next write is the one that finds out.
    let more = [IoSlice::new(b"mo"), IoSlice::new(b"re")];
    let cx = &mut Context::from_waker(Waker::noop());
    match Pin::new(&mut client).poll_write_vectored(cx, &more) {
        Poll::Ready(Ok(1)) => {}
        other => panic!("one byte finds room, got {other:?}"),
    }
    assert!(ready(&client, Direction::Write, Waker::noop()));
    assert!(poll_write_once(&mut client, b"more").is_pending());
    assert!(!ready(&client, Direction::Write, Waker::noop()));

    let third = window.div_ceil(3);
    drive(&mut sim, server.read_exact(&mut vec![0; third - 1])).expect("the peer reads");
    assert!(!ready(&client, Direction::Write, Waker::noop()));
    // A write that did not ask first finds room, which does not make a third.
    match poll_write_once(&mut client, b"x") {
        Poll::Ready(Ok(1)) => {}
        other => panic!("a byte finds room, got {other:?}"),
    }
    assert!(!ready(&client, Direction::Write, Waker::noop()));
    drive(&mut sim, server.read_exact(&mut [0; 2])).expect("the peer reads");
    assert!(ready(&client, Direction::Write, Waker::noop()));
}

/// Two connected streams on a network whose faults are drawn from `seed`, unless
/// one of them prevented the connection. Closes are far more likely than on a
/// drawn network, or a few hundred operations would hardly meet one.
fn faulty_pair(seed: u64) -> Option<(SimWorld, [SimTcpStream; 2])> {
    set_sim_seed(seed);
    buggify_init(1.0);
    let mut config = NetworkConfiguration::random_for_seed();
    config.chaos.random_close_probability = 0.01;
    config.chaos.random_close_cooldown = Duration::ZERO;
    let mut sim = SimWorld::new_with_network_config_and_seed(config, seed);
    let server = sim.network_provider("10.0.1.2".parse().expect("valid test IP"));
    let client = sim.network_provider("10.0.1.1".parse().expect("valid test IP"));
    let listener = drive(&mut sim, server.bind("10.0.1.2:8080")).expect("bind");
    let client = drive(&mut sim, client.connect("10.0.1.2:8080")).ok()?;
    let (server, _) = drive(&mut sim, listener.accept()).ok()?;
    Some((sim, [client, server]))
}

/// What a walk sees of a stream behind the back of its program.
trait Simulated: AsyncRead + AsyncWrite + StreamReadiness + Unpin {
    /// How many bytes of its window are free, and how many are taken.
    fn window(&self, sim: &SimWorld) -> Option<(usize, usize)>;
}

impl Simulated for SimTcpStream {
    fn window(&self, sim: &SimWorld) -> Option<(usize, usize)> {
        let id = self.connection_id();
        let taken = sim.outstanding_send_bytes(id);
        Some((sim.send_window_bytes(id) - taken, taken))
    }
}

impl Simulated for SimUnixStream {
    fn window(&self, _sim: &SimWorld) -> Option<(usize, usize)> {
        None
    }
}

/// How often the walks met each thing that they are after.
type Met = BTreeMap<&'static str, usize>;

/// One end of a connection, and what a walk knows of it.
struct End<S> {
    stream: S,
    /// Nobody has read yet, or the last read filled its buffer: the stream says
    /// that it is ready to read, whatever is there.
    claims: bool,
    /// Who waits for each direction.
    asked: [Option<Arc<WakeCount>>; 2],
}

/// Ask, read, write, shut down and drop two connected streams, in an order that
/// the seed draws. The answer and the operation that follows agree, and a stream
/// that was not ready wakes whoever asked once it is. A length is one of the
/// `powers` of two, so a read often takes the last byte and no more.
fn walk<S: Simulated>(sim: &mut SimWorld, streams: [S; 2], powers: Range<u32>, met: &mut Met) {
    let mut note = |what| *met.entry(what).or_default() += 1;
    let mut ends = streams.map(|stream| {
        Some(End {
            stream,
            claims: true,
            asked: [None, None],
        })
    });
    for _ in 0..400 {
        let side = &mut ends[sim_random_range(0..2_usize)];
        let choice = sim_random_range(0..1_000_u32);
        if choice == 0 {
            *side = None;
        }
        let Some(end) = side else {
            sim.step();
            continue;
        };
        let stream = &mut end.stream;
        let direction = match choice {
            1 => {
                let closed = Pin::new(stream).poll_close(&mut Context::from_waker(Waker::noop()));
                assert!(closed.is_ready());
                continue;
            }
            2..250 => Direction::Read,
            250..500 => Direction::Write,
            _ => {
                sim.step();
                continue;
            }
        };
        let reads = matches!(direction, Direction::Read);
        let asked = &mut end.asked[direction as usize];
        if let Some(wakes) = asked.take()
            && ready(stream, direction, Waker::noop())
        {
            // The event that wakes may still be due at this instant.
            let now = sim.now();
            while wakes.get() == 0 && sim.now() == now && sim.step() {}
            assert!(wakes.get() > 0, "ready, and nobody was woken");
            note("a wake");
        }

        let answer = ready(stream, direction, Waker::noop());
        let claims = reads && end.claims;
        assert!(answer || !claims, "no read found the stream empty yet");
        let window = stream.window(sim);
        let mut len = 1 << sim_random_range(powers.clone());
        let outcome = if reads {
            poll_read_once(stream, &mut vec![0; len])
        } else {
            // Some writes take the last byte of the window and no more.
            if let Some((free @ 1.., _)) = window
                && sim_random_range(0..8_u32) == 0
            {
                len = free;
            }
            poll_write_once(stream, &vec![0x5a; len])
        };
        let (refused, filled) = match outcome {
            Poll::Ready(Ok(moved)) => (!reads && moved < len, moved == len),
            Poll::Ready(Err(_)) => (false, false),
            Poll::Pending => (true, false),
        };
        if reads {
            end.claims = filled;
        }
        note(match (answer, reads, outcome) {
            (false, true, Poll::Pending) => "a read that waits",
            (false, false, Poll::Pending) => "a write that waits",
            (true, true, Poll::Ready(Ok(0))) => "the end of a stream",
            (true, _, Poll::Ready(Ok(_))) => "an operation",
            (true, _, Poll::Ready(Err(_))) => "an error",
            (true, true, Poll::Pending) if claims => "a claim with nothing behind",
            // The writes so far fitted, so none found that nothing is left.
            (true, false, Poll::Pending) if window.is_none_or(|(free, _)| free == 0) => {
                "a buffer full to the last byte"
            }
            (false, false, Poll::Ready(_))
                if window.is_some_and(|(free, taken)| free * 2 < taken) =>
            {
                "a write in a nearly full window"
            }
            (_, _, outcome) => panic!("ready is {answer}, then {outcome:?}"),
        });
        let (count, waker) = counting_waker();
        let answer = ready(stream, direction, &waker);
        // A close that the write itself drew may have emptied the window.
        let emptied = !reads
            && stream
                .window(sim)
                .is_some_and(|(free, taken)| free * 2 >= taken);
        assert!(!answer || !refused || emptied, "refused, and ready at once");
        if !answer {
            *asked = Some(count);
        }
    }
}

fn assert_met(met: &Met, all: &[&str]) {
    for what in all {
        let times = met.get(what).copied().unwrap_or_default();
        assert!(times > 100, "{what} was met {times} times only: {met:?}");
    }
}

#[test]
fn the_answer_agrees_with_the_operation_under_every_fault() {
    let mut met = Met::new();
    for seed in 0..300 {
        if let Some((mut sim, streams)) = faulty_pair(seed) {
            walk(&mut sim, streams, 6..15, &mut met);
        }
    }
    buggify_reset();
    assert_met(
        &met,
        &[
            "a wake",
            "a read that waits",
            "a write that waits",
            "an operation",
            "the end of a stream",
            "an error",
            "a claim with nothing behind",
            "a buffer full to the last byte",
            "a write in a nearly full window",
        ],
    );
}

/// No fault strikes a Unix socket, and its buffer is long: only the order of the
/// operations changes, and one write can fill it.
#[test]
fn the_answer_of_a_unix_stream_agrees_with_the_operation() {
    let mut met = Met::new();
    for seed in 0..300 {
        buggify_reset();
        let mut sim = SimWorld::new_with_seed(seed);
        let network = sim.network_provider("10.0.1.1".parse().expect("valid test IP"));
        let (left, right) = network.pair_unix().expect("pair_unix");
        walk(&mut sim, [left, right], 10..18, &mut met);
    }
    assert_met(
        &met,
        &[
            "a wake",
            "a read that waits",
            "a write that waits",
            "an operation",
            "the end of a stream",
            "an error",
            "a claim with nothing behind",
            "a buffer full to the last byte",
        ],
    );
}

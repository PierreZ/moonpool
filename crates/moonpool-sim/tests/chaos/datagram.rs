//! What the network does to a datagram and never to a stream.
//!
//! The first tests drive a raw `SimWorld`. The last one is a whole program:
//! servers that crash and come back, and a client that repeats each question
//! until it hears the answer, as a DNS resolver does.

use async_trait::async_trait;
use moonpool_sim::{
    Attrition, AttritionScope, Chaos, ChaosMode, DatagramChaos, DatagramProvider, DatagramSocket,
    NetworkConfiguration, Process, SimContext, SimFaultEvent, SimWorld, SimulationBuilder,
    SimulationResult, TimeProvider, Workload, assert_always, assert_sometimes, buggify_init,
    buggify_reset, network::sim::SimUdpSocket, rng_call_count,
};
use std::{
    collections::BTreeSet,
    io::{self, ErrorKind},
    net::{IpAddr, SocketAddr},
    pin::pin,
    task::{Context, Poll, Waker},
    time::Duration,
};

const PORT: u16 = 53;

fn bind(sim: &mut SimWorld, host: u8) -> (SimUdpSocket, SocketAddr) {
    let host = IpAddr::from([10, 0, 1, host]);
    let addr = SocketAddr::new(host, PORT);
    let network = sim.network_provider(host);
    let Poll::Ready(socket) = sim.settle(pin!(network.bind_udp(&addr.to_string()))) else {
        panic!("a bind ends");
    };
    (socket.expect("the port is free"), addr)
}

fn send(socket: &SimUdpSocket, bytes: &[u8], to: SocketAddr) {
    let sent = socket.poll_send_to(&mut Context::from_waker(Waker::noop()), bytes, to);
    assert!(matches!(sent, Poll::Ready(Ok(_))), "{sent:?}");
}

/// Every datagram that reaches `socket` until the world is quiet.
fn receive_all(sim: &mut SimWorld, socket: &SimUdpSocket) -> Vec<Vec<u8>> {
    sim.run_until_empty();
    let mut buf = [0; 64];
    let mut context = Context::from_waker(Waker::noop());
    std::iter::from_fn(|| match socket.poll_recv_from(&mut context, &mut buf) {
        Poll::Ready(received) => Some(buf[..received.expect("recv_from").0].to_vec()),
        Poll::Pending => None,
    })
    .collect()
}

fn faults(sim: &SimWorld) -> Vec<SimFaultEvent> {
    let records = sim.take_faults().into_iter();
    records.map(|record| record.event).collect()
}

/// Send the numbers below `count` from one host to another, each in its own
/// datagram, over a network with these faults. Returns the numbers that arrive,
/// in their order, and the faults that struck.
fn cross(chaos: &DatagramChaos, seed: u64, count: u32) -> (Vec<u32>, Vec<SimFaultEvent>) {
    let mut config = NetworkConfiguration::fast_local();
    config.chaos.datagrams = chaos.clone();
    config.udp_receive_buffer_bytes = usize::MAX;
    let mut sim = SimWorld::new_with_network_config_and_seed(config, seed);
    let (sender, _) = bind(&mut sim, 1);
    let (receiver, to) = bind(&mut sim, 2);
    for number in 0..count {
        send(&sender, &number.to_be_bytes(), to);
    }
    let arrived = receive_all(&mut sim, &receiver)
        .into_iter()
        .map(|bytes| u32::from_be_bytes(bytes.try_into().expect("four bytes")))
        .collect();
    (arrived, faults(&sim))
}

/// How many of 1,000 datagrams met a fault with one chance in four.
fn quarter_of(faults: &[SimFaultEvent], kind: &str) -> usize {
    let struck = faults.iter().filter(|fault| fault.kind() == kind).count();
    assert!((200..300).contains(&struck), "{struck} of 1,000 {kind}");
    let expected = [kind, "chaos_families"];
    assert!(faults.iter().all(|fault| expected.contains(&fault.kind())));
    struck
}

#[test]
fn the_seed_chooses_the_datagrams_that_are_lost() {
    let chaos = DatagramChaos {
        loss_probability: 0.25,
        ..DatagramChaos::disabled()
    };
    let (arrived, faults) = cross(&chaos, 7, 1_000);
    let lost = quarter_of(&faults, "datagram_lost");
    assert_eq!(arrived.len(), 1_000 - lost, "each loss is on the timeline");
    assert!(arrived.is_sorted(), "a loss changes no order");
    assert_eq!(cross(&chaos, 7, 1_000).0, arrived);
    assert_ne!(cross(&chaos, 8, 1_000).0, arrived);
}

/// The second copy travels on its own. It arrives late, and the first copies
/// arrive as if there were no other.
#[test]
fn a_datagram_can_arrive_twice() {
    let chaos = DatagramChaos {
        duplication_probability: 0.25,
        ..DatagramChaos::disabled()
    };
    let (arrived, faults) = cross(&chaos, 7, 1_000);
    let doubled = quarter_of(&faults, "datagram_duplicated");
    assert_eq!(arrived.len(), 1_000 + doubled, "each copy is recorded");
    let (first, second) = arrived.split_at(1_000);
    assert!(first.iter().copied().eq(0..1_000));
    assert!(!second.is_sorted(), "each copy is late by its own draw");
    let distinct: BTreeSet<&u32> = second.iter().collect();
    assert_eq!(distinct.len(), doubled, "nothing arrives three times");
}

/// A datagram that falls behind arrives after those sent later. The others keep
/// their order, and none is lost.
#[test]
fn a_datagram_can_fall_behind() {
    let chaos = DatagramChaos {
        reordering_probability: 0.25,
        ..DatagramChaos::disabled()
    };
    let (arrived, faults) = cross(&chaos, 7, 1_000);
    let behind = quarter_of(&faults, "datagram_reordered");
    let (in_order, late) = arrived.split_at(1_000 - behind);
    assert!(in_order.is_sorted());
    assert!(!late.is_sorted(), "each one is late by its own draw");
    let distinct: BTreeSet<&u32> = arrived.iter().collect();
    assert_eq!(distinct.len(), 1_000);
}

/// What a host sends to itself never reaches a link, so no fault of a link
/// strikes it, and nothing is drawn for it.
#[test]
fn a_host_does_not_lose_its_own_datagrams() {
    let mut config = NetworkConfiguration::fast_local();
    config.chaos.datagrams = DatagramChaos {
        loss_probability: 1.0,
        duplication_probability: 1.0,
        reordering_probability: 1.0,
        ..DatagramChaos::disabled()
    };
    let mut sim = SimWorld::new_with_network_config_and_seed(config, 7);
    let (socket, addr) = bind(&mut sim, 1);
    let (_, other) = bind(&mut sim, 2);
    let drawn = rng_call_count();
    send(&socket, b"home", addr);
    assert_eq!(rng_call_count(), drawn);
    send(&socket, b"away", other);
    assert_eq!(receive_all(&mut sim, &socket), [b"home"]);
    let lost: Vec<String> = faults(&sim)
        .into_iter()
        .filter_map(|fault| match fault {
            SimFaultEvent::DatagramLost { from, to } => Some(format!("{from} to {to}")),
            _ => None,
        })
        .collect();
    assert_eq!(lost, ["10.0.1.1:53 to 10.0.1.2:53"]);
}

/// The bit flips of the network also strike datagrams.
#[test]
fn bits_flip_in_a_datagram() {
    let mut config = NetworkConfiguration::fast_local();
    config.chaos.bit_flip_probability = 1.0;
    config.chaos.bit_flip_cooldown = Duration::ZERO;
    let mut sim = SimWorld::new_with_network_config_and_seed(config, 7);
    buggify_init(1.0);
    let (sender, from) = bind(&mut sim, 1);
    let (receiver, to) = bind(&mut sim, 2);
    send(&sender, &[0; 32], to);
    let arrived = receive_all(&mut sim, &receiver).concat();
    buggify_reset();
    assert_eq!(arrived.len(), 32);
    let flipped: u32 = arrived.iter().map(|byte| byte.count_ones()).sum();
    let corrupted = faults(&sim).into_iter().find_map(|fault| match fault {
        SimFaultEvent::DatagramCorrupted {
            from,
            to,
            flip_count,
        } => Some((from, to, flip_count)),
        _ => None,
    });
    let flip_count = usize::try_from(flipped).expect("a small count");
    assert!(flip_count > 0);
    assert_eq!(
        corrupted,
        Some((from.to_string(), to.to_string(), flip_count))
    );
}

/// Sends each datagram back to whoever sent it.
struct EchoServer;

#[async_trait]
impl Process for EchoServer {
    fn name(&self) -> &'static str {
        "echo"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let addr = format!("{}:{PORT}", ctx.my_ip());
        let socket = ctx.network().bind_udp(&addr).await?;
        let mut buf = [0; 64];
        loop {
            let (len, from) = moonpool_sim::select! {
                biased;
                () = ctx.shutdown().cancelled() => return Ok(()),
                received = socket.recv_from(&mut buf) => received?,
            };
            socket.send_to(&buf[..len], from).await?;
        }
    }
}

/// Asks each server in turn, over one connected socket per server.
struct Resolver;

impl Resolver {
    /// Ask once, and wait a little for the answer.
    async fn ask(ctx: &SimContext, socket: &SimUdpSocket, question: &[u8]) -> io::Result<()> {
        let answer = async {
            socket.send(question).await?;
            let mut buf = [0; 64];
            // A late answer to another question, or a corrupted one, is none.
            loop {
                let (len, _) = socket.recv_from(&mut buf).await?;
                if buf[..len] == *question {
                    return Ok(());
                }
            }
        };
        ctx.time()
            .timeout(Duration::from_millis(200), answer)
            .await
            .unwrap_or_else(|_| Err(ErrorKind::TimedOut.into()))
    }
}

#[async_trait]
impl Workload for Resolver {
    fn name(&self) -> &'static str {
        "resolver"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let mut sockets = Vec::new();
        for server in ctx.topology().all_process_ips() {
            let socket = ctx.network().bind_udp("0.0.0.0:0").await?;
            let server = server.parse().expect("a process has an IP address");
            socket.connect(SocketAddr::new(server, PORT)).await?;
            sockets.push(socket);
        }
        for number in 0..60_u32 {
            let question = format!("question {number}");
            let socket = &sockets[number as usize % sockets.len()];
            while let Err(error) = Self::ask(ctx, socket, question.as_bytes()).await {
                let kind = error.kind();
                assert_always!(
                    [ErrorKind::TimedOut, ErrorKind::ConnectionRefused].contains(&kind),
                    "a question fails for a known reason"
                );
                assert_sometimes!(kind == ErrorKind::TimedOut, "an answer never came");
                assert_sometimes!(kind == ErrorKind::ConnectionRefused, "a server was down");
                let _ = ctx.time().sleep(Duration::from_millis(100)).await;
            }
            let _ = ctx.time().sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    }
}

/// Whatever the network does to its datagrams, a program that repeats itself
/// gets every answer, and each seed replays.
#[test]
fn a_program_that_repeats_itself_survives_every_fault() {
    let seeds: Vec<u64> = (1..=32).collect();
    let report = SimulationBuilder::new()
        .processes(3, || Box::new(EchoServer))
        .workload_factory(|| Box::new(Resolver))
        .enable_chaos([
            Chaos::Network(ChaosMode::Swarm),
            Chaos::Cpu(ChaosMode::Swarm),
            Chaos::Attrition {
                config: Attrition {
                    prob_graceful: 0.3,
                    prob_crash: 0.7,
                    prob_wipe: 0.0,
                    recovery_delay_ms: None,
                    grace_period_ms: None,
                    interval_ms: None,
                    scope: AttritionScope::PerProcess,
                },
                mode: ChaosMode::Swarm,
            },
        ])
        // Bits flip in one datagram out of thousands, and a run sends hundreds.
        .tune_network_chaos(|chaos| chaos.bit_flip_probability *= 100.0)
        .chaos_duration(Duration::from_secs(10))
        .check_determinism()
        .set_iterations(seeds.len())
        .set_debug_seeds(seeds)
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(report.failed_runs, 0, "{report}");
    assert!(report.coverage_violations.is_empty(), "{report}");
    for fault in [
        "datagram_lost",
        "datagram_duplicated",
        "datagram_reordered",
        "datagram_corrupted",
    ] {
        assert!(report.fault_census.contains_key(fault), "{fault}: {report}");
    }
}

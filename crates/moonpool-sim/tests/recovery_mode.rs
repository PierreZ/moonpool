//! Lifecycle tests for the chaos → recovery transition.
//!
//! [`SimWorld::enter_recovery_mode`] is the boundary the runner crosses when
//! `chaos_duration` expires. Its contract has two halves, and both need
//! guarding:
//!
//! 1. **No new faults.** Every configuration-driven fault family — network,
//!    stream storage, block device — stops sampling, and the environmental
//!    partitions the simulator is holding are healed so the system under test
//!    gets a quiet tail it can actually recover in.
//! 2. **Damage already done stays done.** Corrupted sectors stay corrupted,
//!    closed connections stay closed, a degraded link stays slow, and a finite
//!    episode already running expires on its own schedule instead of being
//!    rewritten out of history.
//!
//! Every test here pins probabilities to 0.0 or 1.0 so the interesting path is
//! taken deterministically rather than sampled.

use moonpool_core::FileCursor;
use std::{
    io::SeekFrom,
    net::IpAddr,
    pin::pin,
    task::{Context, Poll, Waker},
    time::Duration,
};

use async_trait::async_trait;
use futures::io::{AsyncReadExt, AsyncWriteExt};
use moonpool_core::{DatagramProvider, DatagramSocket, OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::{
    DatagramChaos, Event, FaultContext, FaultInjector, LatencyDistribution, NetworkConfiguration,
    NetworkEvent, NetworkFaultMask, NetworkProvider, PartitionStrategy, Process, SECTOR_SIZE,
    SimContext, SimWorld, SimulationBuilder, SimulationError, SimulationResult,
    StorageConfiguration, TcpListenerTrait, TimeProvider, Workload, chaos_ended_at,
};

#[path = "common/drive.rs"]
mod driver;
#[path = "common/poll_io.rs"]
mod poll_io;

use driver::drive;
use poll_io::{poll_read_once, poll_write_once};

fn ip(last_octet: u8) -> IpAddr {
    format!("10.0.1.{last_octet}")
        .parse()
        .expect("valid test IP")
}

/// Pump the scheduler by feeding it network maintenance ticks, which is where
/// the engine rolls for a new random partition.
fn tick_maintenance(sim: &mut SimWorld, ticks: usize) {
    for _ in 0..ticks {
        sim.schedule_event(Event::Network(NetworkEvent::Maintenance), Duration::ZERO);
        sim.step();
    }
}

// ===========================================================================
// 1. New configuration-driven faults stop at the boundary
// ===========================================================================

/// Random partitioning arrives at its rate, straight from the network
/// configuration — it never went through the fault-injector token, which is
/// exactly why the cutoff used to leak new cuts into the quiet tail.
#[test]
fn recovery_mode_stops_new_random_partitions() {
    let mut config = NetworkConfiguration::fast_local();
    let mut sim = SimWorld::new_with_network_config_and_seed(config.clone(), 20_260_901);

    // Two connected endpoints give the partition roller something to cut.
    let server = sim.network_provider(ip(2));
    let listener = drive(&mut sim, server.bind("10.0.1.2:8080")).expect("bind");
    let client = sim.network_provider(ip(1));
    let _client_stream = drive(&mut sim, client.connect("10.0.1.2:8080")).expect("connect");
    let (_server_stream, _) = drive(&mut sim, listener.accept()).expect("accept");

    // Only now: a partition at every tick would let no connect through.
    config.chaos.partition_rate = f64::INFINITY;
    config.chaos.partition_duration = Duration::from_millis(50)..Duration::from_millis(51);
    config.chaos.partition_strategy = PartitionStrategy::IsolateSingle;
    sim.set_network_config(config);
    tick_maintenance(&mut sim, 4);
    assert!(
        sim.is_partitioned(ip(1), ip(2)) || sim.is_partitioned(ip(2), ip(1)),
        "the chaos phase must actually partition, or the test proves nothing"
    );

    sim.enter_recovery_mode();
    assert!(sim.is_in_recovery_mode());
    assert!(
        !sim.is_partitioned(ip(1), ip(2)) && !sim.is_partitioned(ip(2), ip(1)),
        "recovery mode heals the partitions in force at the boundary"
    );

    // An infinite rate would start a partition on every one of these ticks.
    tick_maintenance(&mut sim, 200);
    assert!(
        !sim.is_partitioned(ip(1), ip(2)) && !sim.is_partitioned(ip(2), ip(1)),
        "no new partition may be created after the recovery boundary"
    );
}

/// Every fault that strikes datagrams, on each of them.
fn every_datagram_fault() -> DatagramChaos {
    DatagramChaos {
        loss_probability: 1.0,
        duplication_probability: 1.0,
        reordering_probability: 1.0,
        ..DatagramChaos::disabled()
    }
}

/// From the boundary on, each datagram arrives once and in its place.
#[test]
fn recovery_mode_stops_the_datagram_faults() {
    let mut config = NetworkConfiguration::fast_local();
    config.chaos.datagrams = every_datagram_fault();
    let mut sim = SimWorld::new_with_network_config_and_seed(config, 20_260_901);
    let (near, far) = (sim.network_provider(ip(1)), sim.network_provider(ip(2)));
    let sender = drive(&mut sim, near.bind_udp("10.0.1.1:0")).expect("bind");
    let receiver = drive(&mut sim, far.bind_udp("10.0.1.2:53")).expect("bind");
    let to = "10.0.1.2:53".parse().expect("valid test address");

    drive(&mut sim, sender.send_to(b"lost", to)).expect("send");
    sim.enter_recovery_mode();
    for datagram in [b"one", b"two"] {
        drive(&mut sim, sender.send_to(datagram, to)).expect("send");
    }
    let mut buf = [0; 16];
    for datagram in [b"one", b"two"] {
        let (len, _) = drive(&mut sim, receiver.recv_from(&mut buf)).expect("receive");
        assert_eq!(&buf[..len], datagram);
    }
    sim.run_until_empty();
    let mut context = Context::from_waker(Waker::noop());
    let more = receiver.poll_recv_from(&mut context, &mut buf);
    assert!(more.is_pending(), "nothing comes twice: {more:?}");
}

/// The asymmetric cuts: `send_partitions` and `recv_partitions` are keyed by a
/// single IP, so the old pairwise `restore_partition` sweep could not reach
/// them and a one-way cut outlived the cutoff.
#[test]
fn recovery_mode_heals_asymmetric_partitions() {
    let sim = SimWorld::new_with_network_config(NetworkConfiguration::fast_local());
    let mut sim = sim;

    sim.partition_pair(ip(1), ip(2), Duration::from_hours(1));
    sim.partition_send_from(ip(3), Duration::from_hours(1));
    sim.partition_recv_to(ip(4), Duration::from_hours(1));
    assert!(sim.is_partitioned(ip(1), ip(2)));
    assert!(
        sim.is_partitioned(ip(3), ip(9)),
        "send-side cut is in force"
    );
    assert!(
        sim.is_partitioned(ip(9), ip(4)),
        "recv-side cut is in force"
    );

    sim.enter_recovery_mode();

    assert!(!sim.is_partitioned(ip(1), ip(2)));
    assert!(!sim.is_partitioned(ip(3), ip(9)), "send-side cut healed");
    assert!(!sim.is_partitioned(ip(9), ip(4)), "recv-side cut healed");

    let kinds: Vec<&str> = sim
        .take_faults()
        .iter()
        .map(|record| record.event.kind())
        .collect();
    assert!(
        kinds.contains(&"partition_healed")
            && kinds.contains(&"send_partition_healed")
            && kinds.contains(&"recv_partition_healed"),
        "every heal is recorded on the fault timeline, got {kinds:?}"
    );
}

/// Healing at the boundary must let the endpoints talk again *now*, not when
/// the (possibly hour-long) partition deadline it stalled under expires.
#[test]
fn endpoints_communicate_again_after_the_recovery_boundary() {
    const PAYLOAD: &[u8] = b"held-back-by-the-cut";

    let mut sim =
        SimWorld::new_with_network_config_and_seed(NetworkConfiguration::fast_local(), 20_260_901);
    let server_provider = sim.network_provider(ip(2));
    let listener = drive(&mut sim, server_provider.bind("10.0.1.2:8080")).expect("bind");
    let client_provider = sim.network_provider(ip(1));
    let mut client = drive(&mut sim, client_provider.connect("10.0.1.2:8080")).expect("connect");
    let (mut server, _) = drive(&mut sim, listener.accept()).expect("accept");
    sim.run_until_empty();

    sim.partition_pair(ip(1), ip(2), Duration::from_hours(1));
    assert_eq!(
        poll_write_once(&mut client, PAYLOAD).map(|result| result.expect("payload is accepted")),
        Poll::Ready(PAYLOAD.len())
    );
    assert!(sim.step(), "the engine drains the queued send");
    let mut byte = [0_u8; 1];
    assert!(
        poll_read_once(&mut server, &mut byte).is_pending(),
        "no byte crosses an active partition"
    );

    sim.enter_recovery_mode();

    let mut received = vec![0_u8; PAYLOAD.len()];
    drive(&mut sim, server.read_exact(&mut received)).expect("the stalled bytes are released");
    assert_eq!(received, PAYLOAD);
    assert!(
        sim.current_time() < Duration::from_hours(1),
        "the bytes were released by the heal, not by the partition deadline"
    );
}

/// A black hole never recovers: recovery mode stops new ones, and a
/// connection already holed stays holed until the application replaces it.
#[test]
fn a_black_holed_connection_stays_black_through_recovery_mode() {
    let mut config = NetworkConfiguration::fast_local();
    config.chaos.black_hole_probability = 1.0;
    config.chaos.black_hole_cooldown = Duration::ZERO;
    let mut sim = SimWorld::new_with_network_config_and_seed(config, 20_260_901);
    let server_provider = sim.network_provider(ip(2));
    let listener = drive(&mut sim, server_provider.bind("10.0.1.2:8080")).expect("bind");
    let client_provider = sim.network_provider(ip(1));
    let mut client = drive(&mut sim, client_provider.connect("10.0.1.2:8080")).expect("connect");
    let (mut server, _) = drive(&mut sim, listener.accept()).expect("accept");

    // --- chaos phase: the scripted hole, so the direction is known ---
    sim.black_hole_connection(client.connection_id(), true, false);
    drive(&mut sim, client.write_all(b"lost")).expect("a black-holed write succeeds");
    while sim.has_pending_events() {
        sim.step();
    }
    let mut buf = [0_u8; 16];
    assert!(
        poll_read_once(&mut server, &mut buf).is_pending(),
        "the chaos phase must actually swallow the bytes, or the test proves nothing"
    );

    sim.enter_recovery_mode();

    // --- damage already done stays done ---
    assert!(
        sim.is_send_black_holed(client.connection_id()),
        "recovery mode must not un-hole a connection"
    );
    drive(&mut sim, client.write_all(b"still lost")).expect("write");
    while sim.has_pending_events() {
        sim.step();
    }
    assert!(
        poll_read_once(&mut server, &mut buf).is_pending(),
        "a black-holed connection stays black after the boundary"
    );

    // --- and a fresh connection, the application's way out, is clean ---
    let mut fresh = drive(&mut sim, client_provider.connect("10.0.1.2:8080")).expect("connect");
    let (mut fresh_server, _) = drive(&mut sim, listener.accept()).expect("accept");
    drive(&mut sim, fresh.write_all(b"hello")).expect("write");
    let mut received = [0_u8; 5];
    drive(&mut sim, fresh_server.read_exact(&mut received)).expect("read");
    assert_eq!(&received, b"hello");
    assert!(
        !sim.is_send_black_holed(fresh.connection_id())
            && !sim.is_send_black_holed(fresh_server.connection_id()),
        "the coin is off after the boundary, so a new connection is never holed"
    );
    sim.with_network_config(|config| {
        assert_zero(
            config.chaos.black_hole_probability,
            "black holes are chaos and must be off",
        );
    });
}

/// Recovery mode stops the environment from breaking connections. It does not
/// mend one the application has already seen close.
#[test]
fn a_connection_already_closed_stays_closed_through_recovery_mode() {
    let mut sim =
        SimWorld::new_with_network_config_and_seed(NetworkConfiguration::fast_local(), 20_260_901);
    let server_provider = sim.network_provider(ip(2));
    let listener = drive(&mut sim, server_provider.bind("10.0.1.2:8080")).expect("bind");
    let client_provider = sim.network_provider(ip(1));
    let client = drive(&mut sim, client_provider.connect("10.0.1.2:8080")).expect("connect");
    let (_server, _) = drive(&mut sim, listener.accept()).expect("accept");
    sim.run_until_empty();

    let connection = client.connection_id();
    sim.close_connection_abort(connection);
    assert!(sim.is_connection_closed(connection));

    sim.enter_recovery_mode();

    assert!(
        sim.is_connection_closed(connection),
        "recovery mode must not resurrect a connection the application already saw close"
    );
}

// ===========================================================================
// 2. Persistent storage damage survives
// ===========================================================================

/// A write fault marks the written sectors as faulted, so every later read of
/// them comes back corrupted. After the boundary: no *new* sector is faulted,
/// and the sector already faulted is still faulted, byte for byte.
#[test]
fn storage_damage_survives_recovery_mode_while_new_faults_stop() {
    let mut config = StorageConfiguration::fast_local();
    config.write_corruption_probability = 1.0;
    let mut sim = SimWorld::new_with_seed(20_260_901);
    sim.set_storage_config(config);
    let provider = sim.storage_provider(ip(1));

    let damaged = vec![0xAA_u8; SECTOR_SIZE];
    let clean = vec![0xBB_u8; SECTOR_SIZE];
    let mut file = FileCursor::new(
        drive(
            &mut sim,
            provider.open(
                "damaged.bin",
                OpenOptions::new().read(true).write(true).create(true),
            ),
        )
        .expect("open"),
    );

    // --- chaos phase: the write lands but its sectors are faulted ---
    let corrupted = drive(&mut sim, async {
        file.write_all(&damaged).await.expect("write sector 0");
        file.sync_all().await.expect("sync");
        file.seek(SeekFrom::Start(0)).await.expect("seek");
        let mut buf = vec![0_u8; SECTOR_SIZE];
        file.read_exact(&mut buf).await.expect("read sector 0");
        buf
    });
    assert_ne!(
        corrupted, damaged,
        "the chaos phase must actually corrupt, or the test proves nothing"
    );

    sim.enter_recovery_mode();

    // --- quiet tail: a fresh sector takes no new damage ---
    let fresh = drive(&mut sim, async {
        file.seek(SeekFrom::Start(SECTOR_SIZE as u64))
            .await
            .expect("seek");
        file.write_all(&clean).await.expect("write sector 1");
        file.sync_all().await.expect("sync");
        file.seek(SeekFrom::Start(SECTOR_SIZE as u64))
            .await
            .expect("seek");
        let mut buf = vec![0_u8; SECTOR_SIZE];
        file.read_exact(&mut buf).await.expect("read sector 1");
        buf
    });
    assert_eq!(
        fresh, clean,
        "no new storage fault may be injected after the recovery boundary"
    );

    // --- and the damage from before the boundary is still there ---
    let reread = drive(&mut sim, async {
        file.seek(SeekFrom::Start(0)).await.expect("seek");
        let mut buf = vec![0_u8; SECTOR_SIZE];
        file.read_exact(&mut buf).await.expect("re-read sector 0");
        buf
    });
    assert_eq!(
        reread, corrupted,
        "recovery mode must not repair a sector that was already corrupted"
    );
}

/// Bytes that read wrong for some boots: the boundary stops new ones, keeps
/// the ones that are there, and the restarts after it still end them.
#[test]
fn wrong_reads_survive_recovery_mode_until_their_boots_end() {
    let mut config = StorageConfiguration::fast_local();
    config.wrong_read_probability = 1.0;
    let mut sim = SimWorld::new_with_seed(20_260_902);
    sim.set_storage_config(config);
    let provider = sim.storage_provider(ip(1));
    let right = vec![0xAA_u8; 2 * SECTOR_SIZE];
    let options = || OpenOptions::new().read(true).write(true).create(true);
    let read = |sim: &mut SimWorld, sector: usize| {
        drive(sim, async {
            let file = provider.open("a.bin", options()).await.expect("open");
            let mut buf = vec![0_u8; SECTOR_SIZE];
            file.read_at((sector * SECTOR_SIZE) as u64, &mut buf)
                .await
                .expect("read");
            buf
        })
    };
    drive(&mut sim, async {
        let file = provider.open("a.bin", options()).await.expect("open");
        file.write_at(0, &right).await.expect("write");
        file.sync_all().await.expect("sync");
    });

    let wrong = read(&mut sim, 0);
    assert_ne!(wrong, right[..SECTOR_SIZE], "the read found the fault");
    sim.enter_recovery_mode();
    assert_eq!(read(&mut sim, 0), wrong, "the boundary keeps the fault");
    assert_eq!(
        read(&mut sim, 1),
        right[SECTOR_SIZE..],
        "and starts no new one"
    );
    for _ in 0..3 {
        sim.simulate_crash_for_process(ip(1), true);
    }
    assert_eq!(
        read(&mut sim, 0),
        right[..SECTOR_SIZE],
        "three boots at most"
    );
}

/// A failed disk has no expiry, so it is damage the boundary keeps, and the
/// coin that failed it stops: once the process is crashed and the one-at-a-time
/// budget is free again, no other disk fails in the quiet tail.
#[test]
fn a_failed_disk_outlives_the_boundary_and_no_other_disk_fails() {
    let mut config = StorageConfiguration::fast_local();
    config.disk_failure_probability = 1.0;
    let mut sim = SimWorld::new_with_seed(20_260_901);
    sim.set_storage_config(config);
    let provider = sim.storage_provider(ip(1));
    let mut file = FileCursor::new(
        drive(
            &mut sim,
            provider.open("hung.bin", OpenOptions::create_write()),
        )
        .expect("open"),
    );

    // --- chaos phase: the first I/O fails disk 1 and parks ---
    let mut parked = pin!(file.write_all(b"never"));
    assert!(
        sim.settle(parked.as_mut()).is_pending(),
        "the chaos phase must actually fail the disk, or the test proves nothing"
    );
    assert!(sim.is_disk_failed(ip(1)));

    sim.enter_recovery_mode();

    // --- the failure is damage, not a fault to stop ---
    assert!(
        sim.is_disk_failed(ip(1)),
        "recovery mode must not replace a disk that already failed"
    );
    assert!(
        sim.settle(parked.as_mut()).is_pending(),
        "an operation parked before the boundary stays parked"
    );

    // --- only the process reboot replaces the disk ---
    sim.simulate_crash_for_process(ip(1), true);
    assert!(
        matches!(sim.settle(parked.as_mut()), Poll::Ready(Err(_))),
        "the crash fails the operations the disk parked"
    );
    assert!(!sim.is_disk_failed(ip(1)));

    // --- quiet tail: the budget is free, and still nobody's disk fails ---
    let provider = sim.storage_provider(ip(2));
    drive(&mut sim, async {
        let mut file = FileCursor::new(
            provider
                .open("quiet.bin", OpenOptions::create_write())
                .await
                .expect("open"),
        );
        file.write_all(b"ok").await.expect("write");
        file.sync_all().await.expect("sync");
    });
    assert!(
        !sim.is_disk_failed(ip(2)),
        "no disk may fail after the recovery boundary"
    );
}

// ===========================================================================
// 3. Finite episodes expire, they are not rewritten
// ===========================================================================

/// A disk-degradation episode carries an expiry. Recovery mode forbids
/// *entering* a new one but leaves one already running to be waited out —
/// rewriting it away would erase timing the system under test has already
/// committed to.
#[test]
fn an_active_disk_throttle_outlives_the_boundary_then_expires() {
    const THROTTLE: Duration = Duration::from_secs(10);

    let mut config = StorageConfiguration::fast_local();
    config.disk_throttle_probability = 1.0;
    config.disk_throttle_duration = THROTTLE;
    config.disk_throttle_iops_multiplier = 1000.0;
    config.disk_throttle_bandwidth_multiplier = 1000.0;
    config.iops = 1_000;
    let mut sim = SimWorld::new_with_seed(20_260_901);
    sim.set_storage_config(config);
    let provider = sim.storage_provider(ip(1));

    let mut file = FileCursor::new(
        drive(
            &mut sim,
            provider.open(
                "throttled.bin",
                OpenOptions::new().read(true).write(true).create(true),
            ),
        )
        .expect("open"),
    );
    drive(&mut sim, file.write_all(b"tick")).expect("write");

    let expires_at = sim
        .disk_episode_for(ip(1))
        .expect("a throttle episode must be in force before the boundary")
        .expires_at;
    assert!(
        expires_at > sim.current_time(),
        "the episode must still be running when the boundary is crossed"
    );

    sim.enter_recovery_mode();

    assert_eq!(
        sim.disk_episode_for(ip(1))
            .expect("the running episode outlives the boundary")
            .expires_at,
        expires_at,
        "recovery mode must not rewrite an episode's deadline"
    );

    // The episode still bites: a write inside the window pays the throttled
    // IOPS cost, which is a full second at these knobs.
    let before = sim.current_time();
    drive(&mut sim, file.write_all(b"tock")).expect("write");
    assert!(
        sim.current_time().saturating_sub(before) >= Duration::from_millis(500),
        "an episode already in force keeps slowing I/O after the boundary"
    );

    // Wait it out, then keep working: it clears itself and, with the family
    // switched off, no replacement is ever entered.
    let sleep = sim.sleep(THROTTLE * 2);
    drive(&mut sim, sleep).expect("sleep");
    for _ in 0..20 {
        drive(&mut sim, file.write_all(b"tack")).expect("write");
    }
    assert!(
        sim.disk_episode_for(ip(1)).is_none(),
        "the episode expired and no new one was entered after the boundary"
    );
}

// ===========================================================================
// 4. Non-chaos configuration survives
// ===========================================================================

/// Assert an `f64` is exactly `+0.0` (bit-exact, avoiding the float-cmp lint).
fn assert_zero(value: f64, message: &str) {
    assert_eq!(value.to_bits(), 0.0_f64.to_bits(), "{message}, got {value}");
}

/// Recovery mode mutates the network and storage configurations, so the
/// performance characteristics that are *not* chaos have to be shown to
/// survive it: latency shaping, IOPS, bandwidth, throttle multipliers.
#[test]
fn recovery_mode_keeps_non_chaos_configuration() {
    const CONNECT: Duration = Duration::from_millis(7);
    const WRITE: Duration = Duration::from_micros(321);
    const READ: Duration = Duration::from_micros(654);

    let mut network = NetworkConfiguration::fast_local();
    network.connect_latency = LatencyDistribution::Uniform {
        start: CONNECT,
        end: CONNECT,
    };
    network.write_latency = LatencyDistribution::Uniform {
        start: WRITE,
        end: WRITE,
    };
    network.chaos.partition_rate = f64::INFINITY;
    network.chaos.clog_rate = f64::INFINITY;
    let mut sim = SimWorld::new_with_network_config_and_seed(network, 20_260_901);

    let mut storage = StorageConfiguration::fast_local();
    storage.iops = 1234;
    storage.bandwidth = 5_678_000;
    storage.read_latency = LatencyDistribution::Uniform {
        start: READ,
        end: READ,
    };
    storage.disk_throttle_iops_multiplier = 9.0;
    storage.disk_throttle_bandwidth_multiplier = 11.0;
    storage.read_corruption_probability = 1.0;
    sim.set_storage_config(storage);

    sim.enter_recovery_mode();

    sim.with_network_config(|config| {
        assert_eq!(
            config.connect_latency,
            LatencyDistribution::Uniform {
                start: CONNECT,
                end: CONNECT
            },
            "connect latency is deployment shape, not chaos"
        );
        assert_eq!(
            config.write_latency,
            LatencyDistribution::Uniform {
                start: WRITE,
                end: WRITE
            },
            "write latency is deployment shape, not chaos"
        );
        assert_zero(
            config.chaos.partition_rate,
            "partitioning is chaos and must be off",
        );
        assert_zero(config.chaos.clog_rate, "clogging is chaos and must be off");
    });

    sim.with_storage_config(|config| {
        assert_eq!(config.iops, 1234, "IOPS is disk performance, not chaos");
        assert_eq!(
            config.bandwidth, 5_678_000,
            "bandwidth is disk performance, not chaos"
        );
        assert_eq!(
            config.read_latency,
            LatencyDistribution::Uniform {
                start: READ,
                end: READ
            },
            "read latency is disk performance, not chaos"
        );
        assert_eq!(
            config.disk_throttle_iops_multiplier.to_bits(),
            9.0_f64.to_bits(),
            "an episode still ticking down needs its multipliers"
        );
        assert_eq!(
            config.disk_throttle_bandwidth_multiplier.to_bits(),
            11.0_f64.to_bits()
        );
        assert_zero(
            config.read_corruption_probability,
            "read faults are chaos and must be off",
        );
    });
}

/// A pair that already sampled its permanent extra latency keeps it. Zeroing
/// `max_pair_latency` stops *new* pairs from degrading; it does not repair a
/// link that is already slow.
#[test]
fn an_already_degraded_pair_keeps_its_latency() {
    let mut config = NetworkConfiguration::fast_local();
    config.chaos.max_pair_latency = Duration::from_millis(80)..Duration::from_millis(81);
    let mut sim = SimWorld::new_with_network_config_and_seed(config, 20_260_901);

    let server_provider = sim.network_provider(ip(2));
    let listener = drive(&mut sim, server_provider.bind("10.0.1.2:8080")).expect("bind");
    let client_provider = sim.network_provider(ip(1));
    let mut client = drive(&mut sim, client_provider.connect("10.0.1.2:8080")).expect("connect");
    let (mut server, _) = drive(&mut sim, listener.accept()).expect("accept");
    drive(&mut sim, client.write_all(b"warm")).expect("write");
    let mut warm = [0_u8; 4];
    drive(&mut sim, server.read_exact(&mut warm)).expect("read");

    let degraded = sim
        .pair_latency(ip(1), ip(2))
        .expect("the pair sampled its permanent extra latency");
    assert!(degraded >= Duration::from_millis(80));

    sim.enter_recovery_mode();

    assert_eq!(
        sim.pair_latency(ip(1), ip(2)),
        Some(degraded),
        "an already-degraded link is persistent damage, not a fault to heal"
    );
    assert_eq!(
        sim.connection_base_latency(client.connection_id()),
        degraded,
        "the connection still pays the latency its pair already sampled"
    );
}

/// The transition is idempotent and draws no randomness, so calling it cannot
/// shift the RNG stream a replay depends on.
#[test]
fn recovery_mode_is_idempotent_and_consumes_no_randomness() {
    let mut config = NetworkConfiguration::fast_local();
    config.chaos.partition_rate = f64::INFINITY;
    let mut sim = SimWorld::new_with_network_config_and_seed(config, 20_260_901);
    sim.partition_pair(ip(1), ip(2), Duration::from_hours(1));

    moonpool_sim::reset_rng_call_count();
    sim.enter_recovery_mode();
    sim.enter_recovery_mode();
    sim.enter_recovery_mode();

    assert_eq!(
        moonpool_sim::rng_call_count(),
        0,
        "the recovery transition must not consume the simulation RNG"
    );
    assert!(!sim.is_partitioned(ip(1), ip(2)));
    assert!(sim.is_in_recovery_mode());
}

/// Clock drift is switched off at the boundary, but a reading already handed
/// out must never be walked back — rewinding a clock is a worse fault than the
/// drift it replaces.
#[test]
fn disabling_clock_drift_never_rewinds_the_clock() {
    let mut config = NetworkConfiguration::fast_local();
    config.chaos.clock_drift_enabled = true;
    config.chaos.clock_drift_max = Duration::from_millis(100);
    let mut sim = SimWorld::new_with_network_config_and_seed(config, 20_260_901);

    let mut drifted = Duration::ZERO;
    for _ in 0..50 {
        drifted = sim.timer();
    }
    assert!(
        drifted > sim.now(),
        "the clock must actually drift ahead, or the test proves nothing"
    );

    sim.enter_recovery_mode();

    assert!(
        sim.timer() >= drifted,
        "the timer must never read below a value already handed out"
    );
}

// ===========================================================================
// 5. The boundary cannot be reconfigured away
// ===========================================================================

/// Reconfiguring a disk after the boundary must install the performance half
/// and drop the fault half. Otherwise `enter_recovery_mode` would only hold
/// until the next `set_storage_config` call, and its promise is for the rest of
/// the run.
#[test]
fn set_storage_config_cannot_rearm_faults_after_recovery() {
    let mut sim = SimWorld::new_with_seed(20_260_901);
    sim.set_storage_config(StorageConfiguration::fast_local());
    sim.enter_recovery_mode();

    let mut rearmed = StorageConfiguration::fast_local();
    rearmed.write_corruption_probability = 1.0;
    rearmed.read_corruption_probability = 1.0;
    rearmed.phantom_write_probability = 1.0;
    rearmed.disk_stall_probability = 1.0;
    rearmed.disk_failure_probability = 1.0;
    rearmed.iops = 4321;
    sim.set_storage_config(rearmed);

    sim.with_storage_config(|config| {
        assert_zero(
            config.write_corruption_probability,
            "write faults must not be re-armable after the boundary",
        );
        assert_zero(
            config.read_corruption_probability,
            "read faults must not be re-armable after the boundary",
        );
        assert_zero(
            config.phantom_write_probability,
            "phantom writes must not be re-armable after the boundary",
        );
        assert_zero(
            config.disk_stall_probability,
            "stall episodes must not be re-armable after the boundary",
        );
        assert_zero(
            config.disk_failure_probability,
            "disk failures must not be re-armable after the boundary",
        );
        assert_eq!(
            config.iops, 4321,
            "the performance half of the new configuration is installed as given"
        );
    });

    // And behaviorally: a write/read round trip takes no damage.
    let provider = sim.storage_provider(ip(1));
    let payload = vec![0x77_u8; SECTOR_SIZE];
    let read_back = drive(&mut sim, async {
        let mut file = FileCursor::new(
            provider
                .open(
                    "rearmed.bin",
                    OpenOptions::new().read(true).write(true).create(true),
                )
                .await
                .expect("open"),
        );
        file.write_all(&payload).await.expect("write");
        file.sync_all().await.expect("sync");
        file.seek(SeekFrom::Start(0)).await.expect("seek");
        let mut buf = vec![0_u8; SECTOR_SIZE];
        file.read_exact(&mut buf).await.expect("read");
        buf
    });
    assert_eq!(
        read_back, payload,
        "a re-armed configuration must not corrupt anything after the boundary"
    );
    assert!(
        sim.disk_episode_for(ip(1)).is_none(),
        "no degradation episode may be entered after the boundary"
    );
    assert!(
        !sim.is_disk_failed(ip(1)),
        "no disk may fail after the boundary"
    );
}

/// The per-IP setter is the same hole with a narrower blast radius: it
/// reaches the per-process map, so it is checked for two hosts.
#[test]
fn per_process_storage_setters_cannot_rearm_faults_after_recovery() {
    let mut sim = SimWorld::new_with_seed(20_260_901);
    sim.set_storage_config(StorageConfiguration::fast_local());
    sim.enter_recovery_mode();

    let mut rearmed = StorageConfiguration::fast_local();
    rearmed.write_corruption_probability = 1.0;
    rearmed.disk_stall_probability = 1.0;
    rearmed.iops = 8765;
    sim.set_process_storage_config(ip(1), rearmed.clone());
    sim.set_process_storage_config(ip(2), rearmed);

    let payload = vec![0x33_u8; SECTOR_SIZE];
    for host in [ip(1), ip(2)] {
        let provider = sim.storage_provider(host);
        let path = format!("rearmed-{host}.bin");
        let read_back = drive(&mut sim, async {
            let mut file = FileCursor::new(
                provider
                    .open(
                        &path,
                        OpenOptions::new().read(true).write(true).create(true),
                    )
                    .await
                    .expect("open"),
            );
            file.write_all(&payload).await.expect("write");
            file.sync_all().await.expect("sync");
            file.seek(SeekFrom::Start(0)).await.expect("seek");
            let mut buf = vec![0_u8; SECTOR_SIZE];
            file.read_exact(&mut buf).await.expect("read");
            buf
        });
        assert_eq!(
            read_back, payload,
            "a per-process configuration installed after the boundary must not corrupt {host}"
        );
        assert!(
            sim.disk_episode_for(host).is_none(),
            "no degradation episode may be entered for {host} after the boundary"
        );
    }
}

/// The network configuration has the same shape of hole, and the same fix.
#[test]
fn set_network_config_cannot_rearm_faults_after_recovery() {
    const CONNECT: Duration = Duration::from_millis(3);

    let mut sim =
        SimWorld::new_with_network_config_and_seed(NetworkConfiguration::fast_local(), 20_260_901);
    let server = sim.network_provider(ip(2));
    let listener = drive(&mut sim, server.bind("10.0.1.2:8080")).expect("bind");
    let client = sim.network_provider(ip(1));
    let _client_stream = drive(&mut sim, client.connect("10.0.1.2:8080")).expect("connect");
    let (_server_stream, _) = drive(&mut sim, listener.accept()).expect("accept");

    sim.enter_recovery_mode();

    let mut rearmed = NetworkConfiguration::fast_local();
    rearmed.chaos.partition_rate = f64::INFINITY;
    rearmed.chaos.partition_strategy = PartitionStrategy::IsolateSingle;
    rearmed.chaos.clog_rate = f64::INFINITY;
    rearmed.chaos.clock_drift_enabled = true;
    rearmed.chaos.datagrams = every_datagram_fault();
    rearmed.connect_latency = LatencyDistribution::Uniform {
        start: CONNECT,
        end: CONNECT,
    };
    sim.set_network_config(rearmed);

    sim.with_network_config(|config| {
        assert_zero(
            config.chaos.partition_rate,
            "partitioning must not be re-armable after the boundary",
        );
        assert_zero(
            config.chaos.clog_rate,
            "clogging must not be re-armable after the boundary",
        );
        assert!(
            !config.chaos.clock_drift_enabled,
            "clock drift must not be re-armable after the boundary"
        );
        assert_eq!(
            config.chaos.datagrams,
            DatagramChaos::disabled(),
            "no datagram fault must be re-armable after the boundary"
        );
        assert_eq!(
            config.connect_latency,
            LatencyDistribution::Uniform {
                start: CONNECT,
                end: CONNECT
            },
            "the performance half of the new configuration is installed as given"
        );
    });

    tick_maintenance(&mut sim, 200);
    assert!(
        !sim.is_partitioned(ip(1), ip(2)) && !sim.is_partitioned(ip(2), ip(1)),
        "a re-armed configuration must not partition after the boundary"
    );
}

// ===========================================================================
// 6. The runner crosses the boundary for real
// ===========================================================================

struct EchoProcess;

#[async_trait]
impl Process for EchoProcess {
    fn name(&self) -> &'static str {
        "echo"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let listener = ctx.network().bind(ctx.my_ip()).await?;
        loop {
            let accepted = moonpool_sim::select! {
                biased;
                r = listener.accept() => r,
                () = ctx.shutdown().cancelled() => return Ok(()),
            };
            if let Ok((mut stream, _)) = accepted {
                let mut buf = [0_u8; 16];
                if let Ok(n) = stream.read(&mut buf).await
                    && n > 0
                {
                    let _ = stream.write_all(&buf[..n]).await;
                }
            }
        }
    }
}

/// Cuts the workload off from the server for the whole chaos phase, using the
/// hour-long cut `FaultContext::partition` installs, then parks until the
/// chaos token is cancelled.
struct CutEverything;

#[async_trait]
impl FaultInjector for CutEverything {
    fn name(&self) -> &'static str {
        "cut-everything"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        for process in ctx.process_ips() {
            ctx.partition("10.0.0.1", &process)?;
        }
        ctx.chaos_shutdown().cancelled().await;
        Ok(())
    }
}

/// The request is issued during the cut and can only complete once the cutoff
/// heals it. If the boundary stopped healing partitions, this workload would
/// hang and the run-time budget would fail the seed.
struct RequestAcrossTheCut;

#[async_trait]
impl Workload for RequestAcrossTheCut {
    fn name(&self) -> &'static str {
        "request-across-the-cut"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let target = ctx.topology().all_process_ips()[0].clone();
        // Retry on a timer, the way a real client would. Every attempt before
        // the cutoff times out inside the cut; the first attempt after it must
        // succeed. The retries also keep virtual time moving, so the cutoff is
        // reached on schedule instead of being jumped over.
        loop {
            let attempt = async {
                let mut stream = ctx.network().connect(&target).await?;
                stream
                    .write_all(b"ping")
                    .await
                    .map_err(|error| SimulationError::InvalidState(error.to_string()))?;
                let mut buf = [0_u8; 4];
                stream
                    .read_exact(&mut buf)
                    .await
                    .map_err(|error| SimulationError::InvalidState(error.to_string()))?;
                Ok::<[u8; 4], SimulationError>(buf)
            };
            if let Ok(Ok(reply)) = ctx
                .time()
                .timeout(Duration::from_millis(500), attempt)
                .await
            {
                assert_eq!(&reply, b"ping", "the echo server replies with the request");
                return Ok(());
            }
        }
    }
}

#[test]
fn a_campaign_heals_its_partitions_at_the_chaos_cutoff() {
    let report = SimulationBuilder::new()
        .processes(1, || Box::new(EchoProcess))
        .workload(RequestAcrossTheCut)
        .fault_factory(|| Box::new(CutEverything))
        // The cut is the only fault under test: silence the default network
        // chaos families so a connect failure cannot muddy the result.
        .network_fault_mask(NetworkFaultMask::none())
        .chaos_duration(Duration::from_secs(5))
        // The cut lasts an hour; only the cutoff can release the request in
        // time, so a stranded request trips this budget instead of hanging.
        .run_time_budget(Duration::from_mins(2))
        .set_iterations(3)
        .set_debug_seeds(vec![1, 2, 3])
        .run()
        .expect("simulation configuration is valid");

    assert_eq!(
        report.failed_runs, 0,
        "the request must complete once the cutoff heals the cut:\n{report}"
    );
}

/// Sleeps half an hour in one go, then checks when the chaos ended.
struct LongSleep;

#[async_trait]
impl Workload for LongSleep {
    fn name(&self) -> &'static str {
        "long_sleep"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.time()
            .sleep(Duration::from_mins(30))
            .await
            .map_err(|e| SimulationError::InvalidState(e.to_string()))?;
        let ended = chaos_ended_at();
        if ended != Some(QUIET_WINDOW) {
            return Err(SimulationError::InvalidState(format!(
                "the chaos ended at {ended:?}"
            )));
        }
        Ok(())
    }
}

const QUIET_WINDOW: Duration = Duration::from_secs(10);

/// The chaos ends at its cutoff also when the run schedules nothing near
/// it: the next event here is half an hour away.
#[test]
fn a_quiet_run_ends_its_chaos_on_time() {
    let report = SimulationBuilder::new()
        .workload(LongSleep)
        .chaos_duration(QUIET_WINDOW)
        .set_iterations(1)
        .set_debug_seeds(vec![1])
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(report.failed_runs, 0, "{report}");
}

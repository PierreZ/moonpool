//! Known-answer tests of the CPU model (design: paros #424, section 4.2).
//!
//! Each test drives a raw world and the executor by hand, with exact costs,
//! so every expected number is computed, not measured.

use moonpool_core::FileCursor;
use std::{
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::io::{AsyncReadExt, AsyncWriteExt};
use moonpool_core::{
    DatagramProvider, DatagramSocket, NetworkProvider, OpenOptions, StorageFile, StorageProvider,
    SystemProvider, SystemSample, TcpListenerTrait, TimeProvider, UnixSocketProvider,
};

use super::{CpuModel, Slowness};
use crate::{
    LatencyDistribution, NetworkConfiguration, SimSystemProvider,
    executor::{Executor, JoinHandle, spawn, spawn_owned, until_stalled},
    sim::{SimWorld, rng::sim_random_f64},
};

const SERVER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 1, 1));
const OTHER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 1, 2));
const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

type Shared<T> = Arc<Mutex<T>>;

fn lock<T>(shared: &Shared<T>) -> std::sync::MutexGuard<'_, T> {
    shared.lock().expect("Mutex poisoned: prior task panicked")
}

/// A network that adds no latency anywhere, so a round trip is pure CPU.
fn zero_latency() -> NetworkConfiguration {
    let zero = LatencyDistribution::Uniform {
        start: Duration::ZERO,
        end: Duration::ZERO,
    };
    NetworkConfiguration {
        bind_latency: zero.clone(),
        accept_latency: zero.clone(),
        connect_latency: zero.clone(),
        write_latency: zero,
        ..NetworkConfiguration::fast_local()
    }
}

/// A world with `model` on.
fn world(seed: u64, model: CpuModel) -> SimWorld {
    let sim = SimWorld::new_with_network_config_and_seed(zero_latency(), seed);
    sim.set_cpu_model(Some(model));
    sim
}

/// Drive the world and the tasks until no event is left.
async fn run(sim: &mut SimWorld) {
    loop {
        until_stalled().await;
        if !sim.has_pending_events() {
            break;
        }
        sim.step();
    }
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).expect("test durations fit in u64 nanoseconds")
}

/// 1. An idle machine slowed ×1000 answers one ping in exactly
///    `1000 × poll_cost`: the read and the reply are one poll.
#[test]
fn an_idle_slow_machine_answers_a_ping_in_its_slowed_poll_cost() {
    let poll_cost = Duration::from_micros(2);
    let mut sim = world(1, CpuModel::new(poll_cost, 0, 0));
    sim.set_slowness(
        SERVER,
        Slowness {
            cpu: 1000,
            ..Slowness::HEALTHY
        },
    );
    let round_trip: Shared<Option<Duration>> = Arc::default();
    let observed = Arc::clone(&round_trip);
    let server_net = sim.network_provider(SERVER);
    let client_net = sim.network_provider(CLIENT);
    let time = sim.time_provider();
    Executor::new(1).block_on(async {
        let _server = spawn_owned("server", SERVER, async move {
            let listener = server_net.bind("10.0.1.1:7").await.expect("bind");
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = [0_u8; 4];
            loop {
                if stream.read_exact(&mut buf).await.is_err() {
                    return;
                }
                if stream.write_all(&buf).await.is_err() {
                    return;
                }
            }
        });
        let _client = spawn("client", async move {
            time.sleep(Duration::from_secs(1)).await.expect("sleep");
            let mut stream = client_net.connect("10.0.1.1:7").await.expect("connect");
            // Let the server go idle before the ping.
            time.sleep(Duration::from_secs(1)).await.expect("sleep");
            let sent = time.now();
            stream.write_all(b"ping").await.expect("write");
            let mut buf = [0_u8; 4];
            stream.read_exact(&mut buf).await.expect("read");
            assert_eq!(&buf, b"ping");
            *lock(&observed) = Some(time.now().saturating_sub(sent));
        });
        run(&mut sim).await;
    });
    assert_eq!(*lock(&round_trip), Some(poll_cost * 1000));
}

/// 2. N requests at t = 0 on one core, each one poll of cost `c`: they are
///    served at `c, 2c, …, Nc`, and the core is 100% busy over `[0, Nc]`.
#[test]
fn n_requests_at_once_are_served_one_core_at_a_time() {
    const N: u32 = 8;
    let cost = Duration::from_micros(3);
    let mut sim = world(2, CpuModel::new(cost, 0, 0));
    let served: Shared<Vec<Duration>> = Arc::default();
    let busy: Shared<Vec<(Duration, SystemSample)>> = Arc::default();
    let weak = sim.downgrade();
    Executor::new(2).block_on(async {
        for _ in 0..N {
            let served = Arc::clone(&served);
            let weak = weak.clone();
            let _request = spawn_owned("request", SERVER, async move {
                // The reply's instant: the local clock after the poll's cost.
                lock(&served).push(weak.now().expect("world alive"));
            });
        }
        let observer_busy = Arc::clone(&busy);
        let observer_weak = weak.clone();
        let _observer = spawn("observer", async move {
            let world = observer_weak.upgrade().expect("world alive");
            for _ in 0..N {
                world.sleep(cost).await.expect("sleep");
                let sample = world.system_sample(SERVER);
                lock(&observer_busy).push((world.now(), sample));
            }
        });
        run(&mut sim).await;
    });
    let mut served = lock(&served).clone();
    served.sort_unstable();
    let expected: Vec<Duration> = (1..=N).map(|k| cost * k).collect();
    assert_eq!(served, expected);
    for (at, sample) in lock(&busy).iter() {
        assert_eq!(sample.process_cpu, *at, "100% busy up to {at:?}");
        assert_eq!(sample.run_loop_busy, Some(*at));
        assert_eq!(sample.machine_busy, *at);
    }
    assert_eq!(lock(&busy).last().map(|(at, _)| *at), Some(cost * N));
}

/// 3. Poisson arrivals at rate `L`, each one poll of cost `c`: the core's
///    utilization is close to `L × c`.
#[test]
fn poisson_arrivals_use_the_core_at_their_offered_load() {
    let cost = Duration::from_micros(5);
    let rate_per_sec = 120_000.0_f64; // L × c = 0.6
    let horizon = Duration::from_millis(100);
    let mut sim = world(3, CpuModel::new(cost, 0, 0));
    let utilization: Shared<Option<f64>> = Arc::default();
    let weak = sim.downgrade();
    let observed = Arc::clone(&utilization);
    Executor::new(3).block_on(async {
        let _generator = spawn("generator", async move {
            let world = weak.upgrade().expect("world alive");
            loop {
                let gap = -libm::log(1.0 - sim_random_f64()) / rate_per_sec;
                world
                    .sleep(Duration::from_secs_f64(gap))
                    .await
                    .expect("sleep");
                if world.now() >= horizon {
                    break;
                }
                let _arrival = spawn_owned("arrival", SERVER, async {});
            }
            let busy = world.cpu_busy(SERVER).as_secs_f64();
            *lock(&observed) = Some(busy / world.now().as_secs_f64());
        });
        run(&mut sim).await;
    });
    let utilization = lock(&utilization).expect("the generator finished");
    assert!(
        (utilization - 0.6).abs() < 0.03,
        "utilization {utilization} is not close to L × c = 0.6"
    );
}

/// A busy process: work loops with charges, sends nothing, writes to its
/// disk, and samples its own counters; returns every sample it took and
/// every sample the harness took from outside.
fn sampled_run(seed: u64) -> (Vec<SystemSample>, Vec<SystemSample>) {
    let mut sim = world(seed, CpuModel::new(Duration::from_micros(4), 1_000, 2_000));
    sim.set_slowness(
        SERVER,
        Slowness {
            cpu: 3,
            disk: 2,
            network: 1,
        },
    );
    let own: Shared<Vec<SystemSample>> = Arc::default();
    let outside: Shared<Vec<SystemSample>> = Arc::default();
    let weak = sim.downgrade();
    let storage = sim.storage_provider(SERVER);
    let time = sim.time_provider();
    Executor::new(seed).block_on(async {
        let worker_time = time.clone();
        let _worker = spawn_owned("worker", SERVER, async move {
            let mut file = FileCursor::new(
                storage
                    .open("load.dat", OpenOptions::create_write())
                    .await
                    .expect("open"),
            );
            for round in 0..200_u32 {
                let pause = Duration::from_micros(u64::from(round % 7) * 50);
                worker_time.sleep(pause).await.expect("sleep");
                moonpool_buggify::cpu_charge(Duration::from_micros(u64::from(round % 5) * 30));
                let bytes = vec![0_u8; 512 * usize::try_from(round % 4 + 1).expect("small")];
                file.write_all(&bytes).await.expect("write");
                if round % 10 == 0 {
                    file.sync_all().await.expect("sync");
                }
            }
        });
        let system = SimSystemProvider::new(weak.clone(), SERVER);
        let sampler_own = Arc::clone(&own);
        let sampler_time = time.clone();
        let _sampler = spawn_owned("sampler", SERVER, async move {
            for _ in 0..60 {
                sampler_time
                    .sleep(Duration::from_micros(700))
                    .await
                    .expect("sleep");
                lock(&sampler_own).push(system.sample("").expect("sample"));
            }
        });
        let harness_outside = Arc::clone(&outside);
        let _harness = spawn("harness", async move {
            let world = weak.upgrade().expect("world alive");
            for _ in 0..60 {
                time.sleep(Duration::from_micros(530)).await.expect("sleep");
                lock(&harness_outside).push(world.system_sample(SERVER));
            }
        });
        run(&mut sim).await;
    });
    let own = lock(&own).clone();
    let outside = lock(&outside).clone();
    (own, outside)
}

/// The FDB ratios of every window between two consecutive samples are in
/// range: `0 ≤ cpu_cores ≤ cores` and `0 ≤ disk_busy ≤ 1`.
fn assert_windows_in_range(samples: &[SystemSample]) {
    assert!(samples.len() > 10, "enough samples to judge");
    for pair in samples.windows(2) {
        let (before, after) = (&pair[0], &pair[1]);
        let elapsed = nanos(after.at.checked_sub(before.at).expect("time goes on"));
        let cpu = nanos(
            after
                .process_cpu
                .checked_sub(before.process_cpu)
                .expect("cpu counter never goes back"),
        );
        assert!(
            cpu <= elapsed * u64::from(after.cores),
            "cpu_cores {cpu}/{elapsed} above {} core(s)",
            after.cores
        );
        let disk = |sample: &SystemSample| nanos(sample.disk.as_ref().expect("disk").io_ticks);
        let io = disk(after)
            .checked_sub(disk(before))
            .expect("io_ticks never goes back");
        assert!(io <= elapsed, "disk_busy {io}/{elapsed} above 1");
    }
}

/// 4. At every sample, from inside the process and from outside, every
///    window's `cpu_cores` and `disk_busy` are in range.
#[test]
fn every_sample_window_is_in_range() {
    let (own, outside) = sampled_run(4);
    assert_windows_in_range(&own);
    assert_windows_in_range(&outside);
    let last = own.last().expect("samples");
    assert!(
        last.process_cpu > Duration::ZERO,
        "the CPU model counted work"
    );
}

/// 5. The same seed twice gives the same samples, bit for bit.
#[test]
fn the_same_seed_gives_identical_samples() {
    assert_eq!(sampled_run(5), sampled_run(5));
}

/// 6. A process killed with parked tasks restarts with no parked task and
///    zero counters.
#[test]
fn a_kill_drops_the_parked_tasks_and_resets_the_slot() {
    let cost = Duration::from_micros(10);
    let mut sim = world(6, CpuModel::new(cost, 0, 0));
    Executor::new(6).block_on(async {
        let handles: Vec<JoinHandle<()>> = (0..3)
            .map(|_| spawn_owned("doomed", SERVER, async {}))
            .collect();
        // One poll runs; the other two meet a busy core and park.
        until_stalled().await;
        {
            let inner = sim.inner.read();
            assert_eq!(inner.cpu.parked.get(&SERVER).map(Vec::len), Some(2));
        }
        assert_eq!(sim.inner.read().cpu_busy(SERVER, cost), cost);

        sim.reset_cpu_owner(SERVER);
        {
            let inner = sim.inner.read();
            assert!(!inner.cpu.parked.contains_key(&SERVER), "no parked task");
            assert!(!inner.cpu.slots.contains_key(&SERVER), "a fresh slot");
        }
        assert_eq!(sim.cpu_busy(SERVER), Duration::ZERO);
        let mut cancelled = 0;
        for handle in handles {
            if handle.await.is_err() {
                cancelled += 1;
            }
        }
        assert_eq!(cancelled, 2, "the parked tasks died with the process");

        // The next boot runs at once on a free core.
        let weak = sim.downgrade();
        let reboot = spawn_owned(
            "reboot",
            SERVER,
            async move { weak.now().expect("world alive") },
        );
        until_stalled().await;
        assert_eq!(reboot.await.expect("rebooted task ran"), cost);
        run(&mut sim).await;
    });
}

/// 7. The same work on a machine slowed ×k costs exactly k times the CPU of
///    the healthy machine: polls, explicit charges and bytes alike.
#[test]
fn a_slow_machine_pays_its_factor_for_the_same_work() {
    const FACTOR: u32 = 7;
    let mut sim = world(7, CpuModel::new(Duration::from_micros(1), 3_000, 2_000));
    sim.set_slowness(
        OTHER,
        Slowness {
            cpu: FACTOR,
            ..Slowness::HEALTHY
        },
    );
    let busy: Shared<Option<(Duration, Duration)>> = Arc::default();
    let observed = Arc::clone(&busy);
    let weak = sim.downgrade();
    Executor::new(7).block_on(async {
        // Read the counters once both machines are idle again: a sample
        // never counts CPU time after its instant.
        let _observer = spawn("observer", async move {
            let world = weak.upgrade().expect("world alive");
            world.sleep(Duration::from_secs(1)).await.expect("sleep");
            *lock(&observed) = Some((world.cpu_busy(SERVER), world.cpu_busy(OTHER)));
        });
        for ip in [SERVER, OTHER] {
            let storage = sim.storage_provider(ip);
            let time = sim.time_provider();
            let _work = spawn_owned("work", ip, async move {
                let mut file = FileCursor::new(
                    storage
                        .open("work.dat", OpenOptions::create_write())
                        .await
                        .expect("open"),
                );
                for round in 0..20_u64 {
                    moonpool_buggify::cpu_charge(Duration::from_nanos(700 * round));
                    file.write_all(&[7_u8; 1_000]).await.expect("write");
                    time.sleep(Duration::from_millis(1)).await.expect("sleep");
                }
            });
        }
        run(&mut sim).await;
    });
    let (healthy, slow) = lock(&busy).expect("observed");
    assert!(healthy > Duration::ZERO);
    assert_eq!(slow, healthy * FACTOR);
}

/// The gray failure's disk and network factors multiply their latencies
/// exactly, with the CPU model off: a write on a disk slowed ×5 takes five
/// times as long, and a ping to a machine slowed ×4 takes four times.
#[test]
fn gray_factors_multiply_disk_and_network_latency() {
    let latency = Duration::from_micros(10);
    let fixed = LatencyDistribution::Uniform {
        start: latency,
        end: latency,
    };
    let mut sim = SimWorld::new_with_network_config_and_seed(
        NetworkConfiguration {
            write_latency: fixed.clone(),
            ..zero_latency()
        },
        8,
    );
    sim.set_storage_config(crate::StorageConfiguration {
        write_latency: fixed,
        ..crate::StorageConfiguration::fast_local()
    });
    sim.set_slowness(
        OTHER,
        Slowness {
            disk: 5,
            network: 4,
            ..Slowness::HEALTHY
        },
    );
    let writes: Shared<Vec<(IpAddr, Duration)>> = Arc::default();
    let round_trip: Shared<Option<Duration>> = Arc::default();
    let observed = Arc::clone(&round_trip);
    let server_net = sim.network_provider(OTHER);
    let client_net = sim.network_provider(CLIENT);
    let time = sim.time_provider();
    Executor::new(8).block_on(async {
        for ip in [SERVER, OTHER] {
            let storage = sim.storage_provider(ip);
            let time = sim.time_provider();
            let writes = Arc::clone(&writes);
            let _write = spawn_owned("write", ip, async move {
                let mut file = FileCursor::new(
                    storage
                        .open("gray.dat", OpenOptions::create_write())
                        .await
                        .expect("open"),
                );
                let started = time.now();
                file.write_all(&[1_u8; 64]).await.expect("write");
                lock(&writes).push((ip, time.now().saturating_sub(started)));
            });
        }
        let _server = spawn_owned("server", OTHER, async move {
            let listener = server_net.bind("10.0.1.2:7").await.expect("bind");
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = [0_u8; 4];
            while stream.read_exact(&mut buf).await.is_ok() {
                if stream.write_all(&buf).await.is_err() {
                    return;
                }
            }
        });
        let _client = spawn("client", async move {
            time.sleep(Duration::from_secs(1)).await.expect("sleep");
            let mut stream = client_net.connect("10.0.1.2:7").await.expect("connect");
            time.sleep(Duration::from_secs(1)).await.expect("sleep");
            let sent = time.now();
            stream.write_all(b"ping").await.expect("write");
            let mut buf = [0_u8; 4];
            stream.read_exact(&mut buf).await.expect("read");
            *lock(&observed) = Some(time.now().saturating_sub(sent));
        });
        run(&mut sim).await;
    });
    let writes = lock(&writes).clone();
    let took = |ip: IpAddr| {
        writes
            .iter()
            .find(|(at, _)| *at == ip)
            .map(|(_, took)| *took)
            .expect("the write finished")
    };
    assert!(took(SERVER) > Duration::ZERO);
    assert_eq!(took(OTHER), took(SERVER) * 5);
    assert_eq!(*lock(&round_trip), Some(latency * 4 * 2));
}

/// A change of the disk slowness of `SERVER` at a time of the test.
#[derive(Clone, Copy)]
enum Change {
    /// `SimWorld::set_slowness` with this disk factor.
    Disk(u32),
    /// `SimWorld::enter_recovery_mode`.
    Recover,
}

const MS: Duration = Duration::from_millis(1);

/// Each write of `writes` is issued at its time on `SERVER`'s disk, whose
/// operation costs 10 ms and no latency; each change of `changes` runs at
/// its time. Answers when each write finished, in the order of `writes`.
fn queue_run(writes: &[Duration], changes: &[(Duration, Change)]) -> Vec<Duration> {
    queue_run_with(writes, changes, None, Duration::ZERO)
}

/// [`queue_run`], with the first operation of the disk entering a stall
/// of `stall` when it is `Some`, and a write latency of `latency` after
/// each write's service.
fn queue_run_with(
    writes: &[Duration],
    changes: &[(Duration, Change)],
    stall: Option<Duration>,
    latency: Duration,
) -> Vec<Duration> {
    let mut sim = SimWorld::new_with_network_config_and_seed(zero_latency(), 9);
    let zero = LatencyDistribution::Uniform {
        start: Duration::ZERO,
        end: Duration::ZERO,
    };
    sim.set_storage_config(crate::StorageConfiguration {
        iops: 100,
        bandwidth: u64::MAX,
        read_latency: zero.clone(),
        write_latency: LatencyDistribution::Uniform {
            start: latency,
            end: latency,
        },
        sync_latency: zero.clone(),
        namespace_latency: zero,
        disk_stall_probability: if stall.is_some() { 1.0 } else { 0.0 },
        disk_stall_duration: stall.unwrap_or_default(),
        ..crate::StorageConfiguration::fast_local()
    });
    let finished: Shared<Vec<(usize, Duration)>> = Arc::default();
    let due: Shared<Vec<Change>> = Arc::default();
    // A change at time zero holds before the first operation.
    for &(_, change) in changes.iter().filter(|(at, _)| at.is_zero()) {
        apply(&mut sim, change);
    }
    let changes = changes.iter().filter(|(at, _)| !at.is_zero());
    Executor::new(9).block_on(async {
        for (index, &start) in writes.iter().enumerate() {
            let storage = sim.storage_provider(SERVER);
            let time = sim.time_provider();
            let finished = Arc::clone(&finished);
            let _write = spawn_owned("write", SERVER, async move {
                let file = storage
                    .open(&format!("queue-{index}.dat"), OpenOptions::create_write())
                    .await
                    .expect("open");
                time.sleep(start.saturating_sub(time.now()))
                    .await
                    .expect("sleep");
                file.write_at(0, &[1_u8; 8]).await.expect("write");
                lock(&finished).push((index, time.now()));
            });
        }
        for &(at, change) in changes {
            let time = sim.time_provider();
            let due = Arc::clone(&due);
            let _change = spawn("change", async move {
                time.sleep(at).await.expect("sleep");
                lock(&due).push(change);
            });
        }
        loop {
            until_stalled().await;
            let changes_due = std::mem::take(&mut *lock(&due));
            for change in changes_due {
                apply(&mut sim, change);
            }
            if !sim.has_pending_events() {
                break;
            }
            sim.step();
        }
    });
    let mut finished = lock(&finished).clone();
    assert_eq!(finished.len(), writes.len(), "every write finished");
    finished.sort_by_key(|&(index, _)| index);
    finished.into_iter().map(|(_, at)| at).collect()
}

/// Run one change on `SERVER`.
fn apply(sim: &mut SimWorld, change: Change) {
    match change {
        Change::Disk(disk) => sim.set_slowness(
            SERVER,
            Slowness {
                disk,
                ..Slowness::HEALTHY
            },
        ),
        Change::Recover => sim.enter_recovery_mode(),
    }
}

/// Ten writes issued at 5 s, one microsecond apart.
fn ten_writes() -> Vec<Duration> {
    (0..10)
        .map(|index| Duration::from_secs(5) + Duration::from_micros(index))
        .collect()
}

fn near(at: Duration, expected: Duration) -> bool {
    at.abs_diff(expected) <= Duration::from_micros(20)
}

/// Ten writes queue on a disk slowed ×10 whose operation costs 10 ms: the
/// queue holds one second of work. At 5.05 s recovery mode makes the disk
/// healthy, and what is left of the queue drains at the healthy speed: the
/// last write lands at 5.145 s, not at 6 s, and the writes finish in the
/// order they were queued. A write issued after the heal waits behind the
/// repriced queue, at the healthy price.
#[test]
fn a_healed_disk_drains_its_queue_at_the_healthy_speed() {
    let mut writes = ten_writes();
    writes.push(Duration::from_millis(5_060));
    let slow = [(Duration::ZERO, Change::Disk(10))];
    let control = queue_run(&writes, &slow);
    assert!(
        near(control[9], Duration::from_secs(6)),
        "the control queue holds a second of slow work: {control:?}"
    );
    let healed = queue_run(&writes, &[slow[0], (5_050 * MS, Change::Recover)]);
    for (index, &at) in healed.iter().take(10).enumerate() {
        let expected = 5_055 * MS + 10 * MS * u32::try_from(index).expect("ten");
        assert!(near(at, expected), "write {index} at {at:?}: {healed:?}");
    }
    assert!(
        near(healed[10], 5_155 * MS),
        "a new write waits behind the repriced queue: {healed:?}"
    );
}

/// A healthy backlog of ten writes (100 ms of work) is ahead of a write
/// issued once the disk is slowed ×10. When the disk heals, that write
/// still waits for the whole backlog: it finishes at 5.11 s, after every
/// write queued before it, not 20 ms after the heal.
#[test]
fn a_healed_disk_keeps_the_order_of_its_queue() {
    let mut writes = ten_writes();
    writes.push(5_002 * MS);
    let run = queue_run(
        &writes,
        &[
            (5_001 * MS, Change::Disk(10)),
            (5_003 * MS, Change::Disk(1)),
        ],
    );
    assert!(near(run[9], 5_100 * MS), "the backlog is healthy: {run:?}");
    assert!(
        near(run[10], 5_110 * MS),
        "the slow write stays last: {run:?}"
    );
}

/// A disk that gets slower leaves the work it already queued alone: a
/// queue priced at ×2 finishes at the same times when the disk goes to ×10
/// in the middle of it.
#[test]
fn a_slower_disk_keeps_the_price_of_its_queue() {
    let writes = ten_writes();
    let at_two = [(Duration::ZERO, Change::Disk(2))];
    let kept = queue_run(&writes, &at_two);
    let slowed = queue_run(&writes, &[at_two[0], (5_050 * MS, Change::Disk(10))]);
    assert_eq!(kept, slowed);
}

/// A disk slowed ×10 enters a one-second stall with its first operation
/// (the open, priced at 1 s + 100 ms). Healed at 0.5 s, the open still
/// waits for the stall to end: it finishes at 1.01 s, and the write after
/// it at 1.02 s.
#[test]
fn a_healed_disk_still_waits_for_its_stall() {
    let run = queue_run_with(
        &[Duration::ZERO],
        &[
            (Duration::ZERO, Change::Disk(10)),
            (500 * MS, Change::Recover),
        ],
        Some(Duration::from_secs(1)),
        Duration::ZERO,
    );
    assert!(near(run[0], 1_020 * MS), "the stall holds: {run:?}");
}

/// Two drops in a row, with a write latency of 1 ms: ten writes at 5 s on
/// a disk slowed ×50 (500 ms of service each). At 5.1 s the disk goes to
/// ×10: write 0 has 400 ms of slow service left, 80 ms at ×10, so it is
/// served at 5.18 s and lands 10 ms later. At 5.2 s the disk heals: write 1
/// has 80 ms at ×10 left, 8 ms healthy, and lands at 5.209 s; each next
/// write 10 ms later.
#[test]
fn a_disk_that_heals_in_steps_replays_its_queue_each_time() {
    let run = queue_run_with(
        &ten_writes(),
        &[
            (Duration::ZERO, Change::Disk(50)),
            (5_100 * MS, Change::Disk(10)),
            (5_200 * MS, Change::Disk(1)),
        ],
        None,
        MS,
    );
    assert!(near(run[0], 5_190 * MS), "write 0 at ×10: {run:?}");
    for (index, &at) in run.iter().enumerate().skip(1) {
        let expected = 5_209 * MS + 10 * MS * (u32::try_from(index).expect("ten") - 1);
        assert!(near(at, expected), "write {index} at {at:?}: {run:?}");
    }
}

/// A write past its service when the disk heals finishes only its latency
/// at the new speed: served at 5.5 s on a disk slowed ×50 with 50 ms of
/// slow latency left until 5.55 s, healed at 5.52 s, it lands 0.6 ms later.
#[test]
fn a_write_past_its_service_finishes_its_latency_at_the_new_speed() {
    let run = queue_run_with(
        &[Duration::from_secs(5)],
        &[
            (Duration::ZERO, Change::Disk(50)),
            (5_520 * MS, Change::Disk(1)),
        ],
        None,
        MS,
    );
    assert!(
        near(run[0], 5_520 * MS + Duration::from_micros(600)),
        "{run:?}"
    );
}

/// A process that wakes every 100 ms and notes the time, ten times.
fn ticker(sim: &SimWorld, ip: IpAddr) -> (Shared<Vec<u64>>, JoinHandle<()>) {
    let ticks: Shared<Vec<u64>> = Arc::default();
    let noted = Arc::clone(&ticks);
    let time = sim.time_provider();
    let handle = spawn_owned("ticker", ip, async move {
        for _ in 0..10 {
            time.sleep(Duration::from_millis(100)).await.expect("sleep");
            let now = u64::try_from(time.now().as_millis()).expect("millis fit u64");
            lock(&noted).push(now);
        }
    });
    (ticks, handle)
}

/// Drive the world until its clock reaches `deadline`: a timer at
/// `deadline` keeps the world from stepping past it.
async fn run_until(sim: &mut SimWorld, deadline: Duration) {
    let time = sim.time_provider();
    let wait = deadline.saturating_sub(sim.current_time());
    let _alarm = spawn("alarm", async move {
        time.sleep(wait).await.expect("sleep");
    });
    loop {
        until_stalled().await;
        if !sim.has_pending_events() || sim.current_time() >= deadline {
            break;
        }
        sim.step();
    }
}

/// 8. A paused process runs no task until the pause ends: the timer that
///    fired during the pause runs its task at the end, with the late clock,
///    and a process that is not paused keeps its pace. With the CPU model
///    on or off, the answer is the same.
#[test]
fn a_paused_process_runs_nothing_until_its_pause_ends() {
    for model in [None, Some(CpuModel::new(Duration::ZERO, 0, 0))] {
        let mut sim = SimWorld::new_with_network_config_and_seed(zero_latency(), 8);
        sim.set_cpu_model(model);
        Executor::new(8).block_on(async {
            let (paused, _a) = ticker(&sim, SERVER);
            let (awake, _b) = ticker(&sim, OTHER);
            run_until(&mut sim, Duration::from_millis(250)).await;
            sim.pause_process(SERVER, Duration::from_millis(1000));
            assert!(sim.is_paused(SERVER));
            assert!(!sim.is_paused(OTHER));
            run(&mut sim).await;
            assert!(!sim.is_paused(SERVER));
            assert_eq!(
                *lock(&paused),
                [100, 200, 1250, 1350, 1450, 1550, 1650, 1750, 1850, 1950],
                "the tick due at 300 ms runs at 1250 ms, when the pause ends"
            );
            assert_eq!(
                *lock(&awake),
                (1..=10).map(|tick| tick * 100).collect::<Vec<u64>>()
            );
        });
        assert!(
            sim.take_faults()
                .iter()
                .any(|record| record.event.kind() == "process_pause"),
            "the pause is in the fault timeline"
        );
    }
}

/// 9. Recovery mode wakes every paused process at once, and a kill ends the
///    pause of its process: a pause never outlives the chaos window or the
///    boot it froze.
#[test]
fn recovery_and_kill_end_a_pause() {
    let mut sim = SimWorld::new_with_network_config_and_seed(zero_latency(), 9);
    Executor::new(9).block_on(async {
        let (ticks, _a) = ticker(&sim, SERVER);
        run_until(&mut sim, Duration::from_millis(150)).await;
        sim.pause_process(SERVER, Duration::from_secs(60));
        sim.pause_process(OTHER, Duration::from_secs(60));
        run_until(&mut sim, Duration::from_millis(500)).await;
        assert_eq!(*lock(&ticks), [100], "nothing runs during the pause");
        sim.enter_recovery_mode();
        assert!(!sim.is_paused(SERVER) && !sim.is_paused(OTHER));
        run_until(&mut sim, Duration::from_millis(600)).await;
        assert_eq!(lock(&ticks).first().copied(), Some(100));
        assert_eq!(
            lock(&ticks).get(1).copied(),
            Some(500),
            "the tick of 200 ms runs when recovery wakes the process"
        );

        sim.pause_process(SERVER, Duration::from_secs(60));
        sim.reset_cpu_owner(SERVER);
        assert!(!sim.is_paused(SERVER), "the next boot starts awake");
    });
}

/// 10. A second pause of a paused process extends the pause, never
///     shortens it.
#[test]
fn a_second_pause_extends_never_shortens() {
    let sim = SimWorld::new_with_network_config_and_seed(zero_latency(), 10);
    sim.pause_process(SERVER, Duration::from_secs(5));
    sim.pause_process(SERVER, Duration::from_secs(1));
    assert_eq!(
        sim.inner.read().cpu.paused.get(&SERVER).copied(),
        Some(Duration::from_secs(5))
    );
    sim.pause_process(SERVER, Duration::from_secs(9));
    assert_eq!(
        sim.inner.read().cpu.paused.get(&SERVER).copied(),
        Some(Duration::from_secs(9))
    );
}

/// 11. With the CPU model on, recovery mode ends a pause for every task of
///     the process: a task that meets the busy core right after the pause
///     waits for the core, not for the pause's original end.
#[test]
fn recovery_ends_a_pause_under_the_cpu_model() {
    let poll_cost = Duration::from_millis(1);
    let mut sim = world(11, CpuModel::new(poll_cost, 0, 0));
    Executor::new(11).block_on(async {
        let ran: Shared<Vec<u64>> = Arc::default();
        for name in ["first", "second"] {
            let noted = Arc::clone(&ran);
            let time = sim.time_provider();
            let _task = spawn_owned(name, SERVER, async move {
                time.sleep(Duration::from_millis(100)).await.expect("sleep");
                let now = u64::try_from(time.now().as_millis()).expect("millis fit u64");
                lock(&noted).push(now);
            });
        }
        run_until(&mut sim, Duration::from_millis(50)).await;
        sim.pause_process(SERVER, Duration::from_secs(60));
        run_until(&mut sim, Duration::from_millis(500)).await;
        assert!(lock(&ran).is_empty(), "nothing runs during the pause");
        sim.enter_recovery_mode();
        run(&mut sim).await;
        assert_eq!(lock(&ran).len(), 2, "both tasks ran");
        assert!(
            lock(&ran).iter().all(|at| *at < 1000),
            "both tasks run right after recovery, not at the pause's end: {:?}",
            lock(&ran)
        );
        assert!(
            sim.current_time() < Duration::from_secs(1),
            "no event of the pause is left: the world ends at {:?}",
            sim.current_time()
        );
    });
}

/// A FIN and an RST put on the wire by one poll that costs more CPU time
/// than the link's latency: the FIN's event fires when the RST is due too.
/// Each lands on its own event, and the peer reads the end of the stream or
/// the reset.
#[test]
fn a_close_and_a_reset_in_one_costly_poll_both_land() {
    let mut sim = world(1, CpuModel::new(Duration::from_micros(5), 0, 0));
    let mut config = zero_latency();
    let latency = Duration::from_micros(100);
    config.write_latency = LatencyDistribution::Uniform {
        start: latency,
        end: latency,
    };
    sim.set_network_config(config);
    Executor::new(1).block_on(async {
        let provider = sim.network_provider(SERVER);
        let server = spawn_owned("server", SERVER, async move {
            let listener = provider.bind("10.0.1.1:80").await.expect("bind");
            let (mut stream, _) = listener.accept().await.expect("accept");
            // One of the two bytes stays unread, so the drop resets.
            let mut byte = [0_u8; 1];
            stream.read_exact(&mut byte).await.expect("one byte");
            moonpool_buggify::cpu_charge(latency + Duration::from_micros(50));
            stream.close().await.expect("shutdown");
            drop(stream);
        });
        let provider = sim.network_provider(CLIENT);
        let time = sim.time_provider();
        let client = spawn("client", async move {
            time.sleep(Duration::from_millis(1)).await.expect("sleep");
            let mut stream = provider.connect("10.0.1.1:80").await.expect("connect");
            stream.write_all(b"ab").await.expect("write");
            let mut byte = [0_u8; 1];
            let end = stream.read(&mut byte).await.map_err(|error| error.kind());
            time.sleep(Duration::from_millis(1)).await.expect("sleep");
            let after = stream.write_all(b"c").await.map_err(|error| error.kind());
            (end, after)
        });
        run(&mut sim).await;
        server.await.expect("server");
        let (end, after) = client.await.expect("client");
        assert_eq!(end, Ok(0), "the FIN lands first");
        assert!(after.is_err(), "the RST landed behind it: {after:?}");
    });
}

/// Datagrams sent by one poll: each leaves once the CPU has paid for its bytes,
/// so they land at that pace, in the order of the sends.
#[test]
fn a_burst_of_datagrams_lands_at_the_pace_of_its_bytes() {
    const BURST: u8 = 4;
    let poll_cost = Duration::from_micros(5);
    let latency = Duration::from_micros(2);
    // 1 ns per byte: 1 µs for a datagram of 1,000 bytes.
    let mut sim = world(1, CpuModel::new(poll_cost, 1_000, 0));
    let mut config = zero_latency();
    config.write_latency = LatencyDistribution::Uniform {
        start: latency,
        end: latency,
    };
    sim.set_network_config(config);
    Executor::new(1).block_on(async {
        let network = sim.network_provider(CLIENT);
        let time = sim.time_provider();
        let receiver = spawn("receiver", async move {
            let socket = network.bind_udp("10.0.0.1:53").await.expect("bind");
            let mut landed = Vec::new();
            let mut buf = [0_u8; 1_000];
            for _ in 0..BURST {
                socket.recv_from(&mut buf).await.expect("receive");
                landed.push((buf[0], time.now()));
            }
            landed
        });
        let network = sim.network_provider(SERVER);
        let time = sim.time_provider();
        let sender = spawn_owned("sender", SERVER, async move {
            let socket = network.bind_udp("10.0.1.1:0").await.expect("bind");
            let to = "10.0.0.1:53".parse().expect("valid test address");
            time.sleep(Duration::from_millis(1)).await.expect("sleep");
            // The sleep ended with a poll that has paid its cost.
            let started = time.now();
            for number in 0..BURST {
                socket.send_to(&[number; 1_000], to).await.expect("send");
            }
            started
        });
        run(&mut sim).await;
        let started = sender.await.expect("sender");
        let expected: Vec<(u8, Duration)> = (0..BURST)
            .map(|number| {
                let paid = Duration::from_micros(u64::from(number) + 1);
                (number, started + paid + latency)
            })
            .collect();
        assert_eq!(receiver.await.expect("receiver"), expected);
    });
}

/// Writes to a Unix socket in one poll: each one leaves once the CPU has paid
/// for its bytes, so they land at that pace.
#[test]
fn a_burst_of_unix_writes_lands_at_the_pace_of_its_bytes() {
    const BURST: u8 = 4;
    let poll_cost = Duration::from_micros(5);
    let latency = Duration::from_micros(2);
    // 1 ns per byte: 1 µs for a write of 1,000 bytes.
    let mut sim = world(1, CpuModel::new(poll_cost, 1_000, 0));
    let mut config = zero_latency();
    config.write_latency = LatencyDistribution::Uniform {
        start: latency,
        end: latency,
    };
    sim.set_network_config(config);
    Executor::new(1).block_on(async {
        let network = sim.network_provider(SERVER);
        let (mut near, mut far) = network.pair_unix().expect("pair_unix");
        let time = sim.time_provider();
        let reader = spawn("reader", async move {
            let mut landed = Vec::new();
            let mut buf = [0_u8; 1_000];
            for _ in 0..BURST {
                far.read_exact(&mut buf).await.expect("read");
                landed.push((buf[0], time.now()));
            }
            landed
        });
        let time = sim.time_provider();
        let writer = spawn_owned("writer", SERVER, async move {
            time.sleep(Duration::from_millis(1)).await.expect("sleep");
            // The sleep ended with a poll that has paid its cost.
            let started = time.now();
            for number in 0..BURST {
                near.write_all(&[number; 1_000]).await.expect("write");
            }
            started
        });
        run(&mut sim).await;
        let started = writer.await.expect("writer");
        let expected: Vec<(u8, Duration)> = (0..BURST)
            .map(|number| {
                let paid = Duration::from_micros(u64::from(number) + 1);
                (number, started + paid + latency)
            })
            .collect();
        assert_eq!(reader.await.expect("reader"), expected);
    });
}

/// A panic under the world lock poisons it. The unwind then drops the
/// executor, its parked runnables and the streams of its tasks, which all
/// reach the world: the panic must come out as a panic, not abort the
/// process.
#[test]
fn a_panic_under_the_world_lock_unwinds_and_does_not_abort() {
    let mut sim = world(1, CpuModel::new(Duration::from_millis(1), 0, 0));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        Executor::new(1).block_on(async {
            for port in 80..83 {
                let provider = sim.network_provider(SERVER);
                spawn_owned("listener", SERVER, async move {
                    let listener = provider
                        .bind(&format!("10.0.1.1:{port}"))
                        .await
                        .expect("bind");
                    listener.accept().await.expect("accept");
                })
                .detach();
            }
            run(&mut sim).await;
            let _guard = sim.inner.write();
            panic!("the engine is broken");
        });
    }));
    let panic = outcome.expect_err("the panic comes out");
    assert_eq!(
        panic.downcast_ref::<&str>().copied(),
        Some("the engine is broken")
    );
}

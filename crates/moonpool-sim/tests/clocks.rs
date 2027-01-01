//! Per-process clocks (`Chaos::Clocks`, `ClockModel`).
//!
//! Each process boot reads its own `now()`, which starts near zero, and each
//! machine's clock runs at its own rate. Production clocks behave this way;
//! one world clock for all processes hides the bugs that come from it.

use std::{net::IpAddr, time::Duration};

use async_trait::async_trait;
use moonpool_sim::{
    Chaos, ChaosMode, ClockError, ClockModel, Event, FaultContext, FaultInjector, Process,
    RandomProvider, SimContext, SimFaultEvent, SimTimeProvider, SimWorld, SimulationBuilder,
    SimulationError, SimulationResult, TimeProvider, WALL_EPOCH, Workload, assert_always,
    assert_reachable, cpu_charge,
};

const LAST_NOW: &str = "clock:last_now";
const WENT_BACK: &str = "clock:went_back";

fn sleep_error(error: impl std::fmt::Display) -> SimulationError {
    SimulationError::InvalidState(format!("sleep failed: {error}"))
}

/// Persists its `now()` every 10 ms. At boot, it compares its `now()`
/// with the value that the previous boot persisted.
struct PersistingProcess;

#[async_trait]
impl Process for PersistingProcess {
    fn name(&self) -> &'static str {
        "persisting"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let now = ctx.time().now();
        if let Some(persisted) = ctx.state().get::<Duration>(LAST_NOW) {
            ctx.state().publish(WENT_BACK, now < persisted);
        }
        while !ctx.shutdown().is_cancelled() {
            ctx.state().publish(LAST_NOW, ctx.time().now());
            if ctx.time().sleep(Duration::from_millis(10)).await.is_err() {
                break;
            }
        }
        Ok(())
    }
}

/// Lets the process run for 3 s, crashes it and restarts it.
struct CrashOnce;

#[async_trait]
impl FaultInjector for CrashOnce {
    fn name(&self) -> &'static str {
        "crash_once"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        let target = ctx.process_ips()[0].clone();
        ctx.time()
            .sleep(Duration::from_secs(3))
            .await
            .map_err(sleep_error)?;
        ctx.crash(&target)?;
        ctx.time()
            .sleep(Duration::from_millis(50))
            .await
            .map_err(sleep_error)?;
        ctx.restart(&target)
    }
}

/// Waits until the restarted process compared its clock.
struct ClockWatcher;

#[async_trait]
impl Workload for ClockWatcher {
    fn name(&self) -> &'static str {
        "clock_watcher"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.time()
            .sleep(Duration::from_secs(4))
            .await
            .map_err(sleep_error)?;
        assert_always!(
            ctx.state().get::<bool>(WENT_BACK) == Some(true),
            "a process reads a smaller now() after a reboot"
        );
        Ok(())
    }
}

#[test]
fn a_persisted_now_is_larger_than_the_now_after_a_reboot() {
    let report = SimulationBuilder::new()
        .processes(1, || Box::new(PersistingProcess))
        .workload_factory(|| Box::new(ClockWatcher))
        .fault_factory(|| Box::new(CrashOnce))
        .enable_chaos([Chaos::Clocks(ChaosMode::Random)])
        .chaos_duration(Duration::from_secs(5))
        .set_iterations(3)
        .set_debug_seeds(vec![1, 2, 3])
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(report.failed_runs, 0, "{report:?}");
    assert_eq!(report.successful_runs, 3);
}

/// Move world time to `at` with one timer event.
fn advance_to(sim: &mut SimWorld, at: Duration) {
    sim.schedule_event_at(Event::Timer { task_id: u64::MAX }, at);
    while sim.has_pending_events() {
        sim.step();
    }
}

#[test]
fn two_processes_read_time_at_different_rates() {
    let mut sim = SimWorld::new();
    let model = ClockModel::new(Duration::ZERO, ClockModel::MAX_RATE_ERROR_PPM, 42);
    sim.set_clock_model(Some(model));
    let first: IpAddr = "10.0.1.1".parse().expect("valid address");
    let second: IpAddr = "10.0.1.2".parse().expect("valid address");
    sim.boot_process_clock(first);
    sim.boot_process_clock(second);
    let rate_of = |sim: &SimWorld, ip| {
        sim.process_clock(ip)
            .expect("the process has a clock")
            .rate_error_ppm
    };
    let rates = [rate_of(&sim, first), rate_of(&sim, second)];
    assert_ne!(rates[0], rates[1], "salt 42 gives two rates");

    let first_time = SimTimeProvider::for_ip(sim.downgrade(), first);
    let second_time = SimTimeProvider::for_ip(sim.downgrade(), second);
    let workload_time = SimTimeProvider::new(sim.downgrade());
    advance_to(&mut sim, Duration::from_secs(100));

    assert_eq!(workload_time.now(), Duration::from_secs(100));
    let expected = |error: i64| {
        let error = i128::from(error);
        let nanos = 100_000_000_000_i128 * (1_000_000 + error) / 1_000_000;
        Duration::from_nanos(u64::try_from(nanos).expect("in range"))
    };
    assert_eq!(first_time.now(), expected(rates[0]));
    assert_eq!(second_time.now(), expected(rates[1]));
    assert_ne!(first_time.now(), second_time.now());
}

#[test]
fn without_a_model_a_process_reads_world_time() {
    let mut sim = SimWorld::new();
    let ip: IpAddr = "10.0.1.1".parse().expect("valid address");
    sim.boot_process_clock(ip);
    assert_eq!(sim.process_clock(ip), None);
    let time = SimTimeProvider::for_ip(sim.downgrade(), ip);
    advance_to(&mut sim, Duration::from_secs(7));
    assert_eq!(time.now(), Duration::from_secs(7));
}

#[test]
fn without_a_model_the_wall_clock_is_the_world_s() {
    let mut sim = SimWorld::new();
    let ip: IpAddr = "10.0.1.1".parse().expect("valid address");
    let process = SimTimeProvider::for_ip(sim.downgrade(), ip);
    let workload = SimTimeProvider::new(sim.downgrade());
    advance_to(&mut sim, Duration::from_secs(7));
    let expected = WALL_EPOCH + Duration::from_secs(7);
    assert_eq!(process.wall_clock(), expected);
    assert_eq!(workload.wall_clock(), expected);
}

#[test]
fn each_machine_has_its_wall_clock_and_a_step_moves_only_that_clock() {
    let mut sim = SimWorld::new();
    sim.set_clock_model(Some(ClockModel::new(Duration::ZERO, 0, 42)));
    let first: IpAddr = "10.0.1.1".parse().expect("valid address");
    let second: IpAddr = "10.0.1.2".parse().expect("valid address");
    sim.boot_process_clock(first);
    sim.boot_process_clock(second);
    let first_time = SimTimeProvider::for_ip(sim.downgrade(), first);
    let second_time = SimTimeProvider::for_ip(sim.downgrade(), second);
    let workload = SimTimeProvider::new(sim.downgrade());
    advance_to(&mut sim, Duration::from_secs(100));

    let world = WALL_EPOCH + Duration::from_secs(100);
    assert_eq!(workload.wall_clock(), world);
    let off = |wall: Duration| wall.abs_diff(world);
    assert!(off(first_time.wall_clock()) <= ClockModel::MAX_WALL_OFFSET);
    assert!(off(second_time.wall_clock()) <= ClockModel::MAX_WALL_OFFSET);
    assert_ne!(
        first_time.wall_clock(),
        second_time.wall_clock(),
        "salt 42 gives two offsets"
    );

    let before = (
        first_time.wall_clock(),
        first_time.now(),
        first_time.timer(),
    );
    sim.step_wall_clock(first, -3_000);
    assert_eq!(
        first_time.wall_clock(),
        before.0.saturating_sub(Duration::from_secs(3))
    );
    assert_eq!(first_time.now(), before.1, "a step leaves now() alone");
    assert_eq!(
        workload.wall_clock(),
        world,
        "a step leaves the world's clock alone"
    );

    // A reboot keeps the machine's clock.
    sim.boot_process_clock(first);
    assert_eq!(
        first_time.wall_clock(),
        before.0.saturating_sub(Duration::from_secs(3))
    );

    let steps: Vec<(String, i64)> = sim
        .take_faults()
        .into_iter()
        .filter_map(|record| match record.event {
            SimFaultEvent::WallClockStep { ip, delta_ms, .. } => Some((ip, delta_ms)),
            _ => None,
        })
        .collect();
    assert_eq!(steps, vec![(first.to_string(), -3_000)]);
}

/// Stamps its wall clock every 100 ms, and notes a stamp below its own
/// last one. Its `now()` never goes back.
struct StampingProcess;

#[async_trait]
impl Process for StampingProcess {
    fn name(&self) -> &'static str {
        "stamping"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let mut last: Option<(Duration, Duration)> = None;
        while !ctx.shutdown().is_cancelled() {
            let (wall, now) = (ctx.time().wall_clock(), ctx.time().now());
            if let Some((last_wall, last_now)) = last {
                moonpool_sim::assert_sometimes!(wall < last_wall, "a wall-clock stamp went back");
                assert_always!(now >= last_now, "now() never goes back across a step");
            }
            last = Some((wall, now));
            if ctx.time().sleep(Duration::from_millis(100)).await.is_err() {
                break;
            }
        }
        Ok(())
    }
}

const CHAOS: Duration = Duration::from_secs(60);

/// Waits out the chaos window, then checks the steps: each machine's sum
/// bounded, and after the window only the corrections that bring every
/// machine back to its offset.
struct StepJudge;

#[async_trait]
impl Workload for StepJudge {
    fn name(&self) -> &'static str {
        "step_judge"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.time()
            .sleep(CHAOS + Duration::from_secs(10))
            .await
            .map_err(sleep_error)?;
        let mut sums: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
        for record in ctx.faults().records() {
            if let SimFaultEvent::WallClockStep { ip, delta_ms, .. } = record.event {
                let chaos_ms = u64::try_from(CHAOS.as_millis()).unwrap_or(u64::MAX);
                let sum = sums.entry(ip).or_insert(0);
                *sum += delta_ms;
                assert_always!(sum.abs() <= 5_000, "a machine's steps stay within 5 s");
                if record.time_ms > chaos_ms {
                    assert_always!(*sum == 0, "a step after the chaos window only corrects");
                }
            }
        }
        assert_always!(
            sums.values().all(|sum| *sum == 0),
            "recovery steps every machine back to its offset"
        );
        Ok(())
    }
}

#[test]
fn the_clock_model_steps_wall_clocks_during_the_chaos_window() {
    let report = SimulationBuilder::new()
        .processes(2, || Box::new(StampingProcess))
        .workload_factory(|| Box::new(StepJudge))
        .enable_chaos([Chaos::Clocks(ChaosMode::Random)])
        .chaos_duration(CHAOS)
        .set_iterations(4)
        .set_debug_seeds(vec![1, 2, 3, 4])
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(report.failed_runs, 0, "{report:?}");
    assert!(
        report.assertion_violations.is_empty(),
        "{:?}",
        report.assertion_violations
    );
    assert!(report.reached("clocks: a wall clock stepped forward"));
    assert!(report.reached("clocks: a wall clock stepped back"));
    assert!(report.reached("a wall-clock stamp went back"));
}

const DRIFT_WINDOW: Duration = Duration::from_secs(1);

/// The clock of a workload: it reads the time of the world.
const WORLD: &str = "clock:world";

/// The readings of one machine.
type Samples = Vec<Sample>;

/// One reading of a machine clock.
#[derive(Clone, Copy)]
struct Sample {
    /// The time of the world, read in the same poll.
    world: Duration,
    /// `now()` and `timer()`.
    machine: [Duration; 2],
}

/// Works for a while in each poll, then reads its clock beside the time of
/// the world, and gives both to the judge.
struct ClockReader;

#[async_trait]
impl Process for ClockReader {
    fn name(&self) -> &'static str {
        "clock_reader"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let mut samples = Samples::new();
        while !ctx.shutdown().is_cancelled() {
            let pause = ctx.random().random_range(1..100u64);
            if ctx
                .time()
                .sleep(Duration::from_millis(pause))
                .await
                .is_err()
            {
                break;
            }
            let Some(world) = ctx.state().get::<SimTimeProvider>(WORLD) else {
                continue;
            };
            let work = ctx.random().random_range(0..5_000u64);
            cpu_charge(Duration::from_micros(work));
            // Each read moves the timer on toward its largest drift.
            let timer = (0..16).map(|_| ctx.time().timer()).max();
            samples.push(Sample {
                world: world.now(),
                machine: [ctx.time().now(), timer.expect("it reads")],
            });
            ctx.state()
                .publish(&format!("clock:{}", ctx.my_ip()), samples.clone());
        }
        Ok(())
    }
}

/// Judges each pair of readings of each machine, before and after the end of
/// the chaos window, with the limits of [`SimContext::clock_error`].
struct ErrorJudge;

impl ErrorJudge {
    /// Why two readings of one machine are outside the limits of `error`.
    fn outside(error: ClockError, first: Sample, last: Sample) -> Option<String> {
        let world = last.world.saturating_sub(first.world);
        // The drift moves only timer().
        let rate_only = ClockError {
            max_drift: Duration::ZERO,
            ..error
        };
        for (from, to, error) in [
            (0, 0, rate_only),
            (0, 1, error),
            (1, 0, error),
            (1, 1, error),
        ] {
            // The clock can stand still after a timer that ran ahead.
            let Some(measured) = last.machine[to].checked_sub(first.machine[from]) else {
                continue;
            };
            if !error.world(measured).contains(&world) || !error.measured(world).contains(&measured)
            {
                return Some(format!(
                    "{measured:?} on a machine took {world:?}, outside {error:?}"
                ));
            }
        }
        let [now, timer] = last.machine;
        (timer.saturating_sub(now) > error.timer_ahead())
            .then(|| format!("the timer {timer:?} is too far ahead of {now:?} for {error:?}"))
    }

    /// Why the readings of one machine are outside the limits of `error`.
    fn judge(error: ClockError, samples: &[Sample]) -> Option<String> {
        let (Some(first), Some(last)) = (samples.first(), samples.last()) else {
            return Some("no reading".to_owned());
        };
        let world = last.world.saturating_sub(first.world);
        let measured = last.machine[0].saturating_sub(first.machine[0]);
        moonpool_sim::assert_sometimes!(
            measured.abs_diff(world) > world / 25,
            "a clock runs more than 4 % fast or slow"
        );
        for Sample { machine, .. } in samples {
            moonpool_sim::assert_sometimes!(
                !error.max_drift.is_zero()
                    && machine[1].saturating_sub(machine[0]) > error.timer_ahead() / 10 * 9,
                "a timer runs ahead by almost the whole drift"
            );
        }
        (0..samples.len())
            .flat_map(|last| (0..=last).map(move |first| (first, last)))
            .find_map(|(first, last)| Self::outside(error, samples[first], samples[last]))
    }
}

#[async_trait]
impl Workload for ErrorJudge {
    fn name(&self) -> &'static str {
        "error_judge"
    }

    async fn setup(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.state().publish(WORLD, ctx.time().clone());
        Ok(())
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let red = |why: String| Err(SimulationError::InvalidState(why));
        let error = ctx.clock_error().expect("the simulation runs");
        match (error.max_drift.is_zero(), error.max_rate_error_ppm == 0) {
            (true, true) => assert_reachable!("clock error: none"),
            (false, true) => assert_reachable!("clock error: drift"),
            (true, false) => assert_reachable!("clock error: rate"),
            (false, false) => assert_reachable!("clock error: drift and rate"),
        }
        let samples = |n: usize| {
            let samples = ctx.state().get::<Samples>(&format!("clock:10.0.1.{n}"));
            samples.unwrap_or_default()
        };
        while ctx.time().now() < 2 * DRIFT_WINDOW {
            let pause = ctx.random().random_range(1..100u64);
            ctx.time()
                .sleep(Duration::from_millis(pause))
                .await
                .map_err(sleep_error)?;
            if ctx.clock_error() != Some(error) {
                return red(format!("{error:?} became {:?}", ctx.clock_error()));
            }
            for last in (1..=3).filter_map(|n| samples(n).last().copied()) {
                moonpool_sim::assert_sometimes!(
                    last.world > ctx.time().now(),
                    "a workload sees a reading before the work of its poll ends"
                );
            }
        }
        match (1..=3).find_map(|n| Self::judge(error, &samples(n))) {
            Some(why) => red(why),
            None => Ok(()),
        }
    }
}

#[test]
fn the_clocks_of_a_run_stay_inside_its_clock_error() {
    let report = SimulationBuilder::new()
        .processes(3, || Box::new(ClockReader))
        .workload_factory(|| Box::new(ErrorJudge))
        .enable_chaos([
            Chaos::Network(ChaosMode::Swarm),
            Chaos::Clocks(ChaosMode::Swarm),
            Chaos::Cpu(ChaosMode::Swarm),
        ])
        .chaos_duration(DRIFT_WINDOW)
        .set_iterations(200)
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(report.failed_runs, 0, "{:?}", report.failure_causes);
    assert!(
        report.assertion_violations.is_empty() && report.coverage_violations.is_empty(),
        "{:?} {:?}",
        report.assertion_violations,
        report.coverage_violations
    );
    for reached in [
        "clock error: none",
        "clock error: drift",
        "clock error: rate",
        "clock error: drift and rate",
        "a timer runs ahead by almost the whole drift",
        "a clock runs more than 4 % fast or slow",
        "a workload sees a reading before the work of its poll ends",
    ] {
        assert!(report.reached(reached), "never reached: {reached}");
    }
}

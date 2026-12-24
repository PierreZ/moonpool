//! Several chaos windows in one run (`SimulationBuilder::chaos_rounds`).
//!
//! A seed draws how many windows it runs and how long each quiet gap is.
//! Each window starts a fresh copy of every injector and stops it at the
//! window's end; a gap is quiet (`in_chaos` is false, `chaos_ended_at` names
//! the window's end); the windows follow one another at the drawn gaps; the
//! same seed draws the same windows; and the builder refuses a shape it
//! cannot run.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::{
    FaultContext, FaultInjector, Keep, Process, RebootKind, SimContext, SimulationBuilder,
    SimulationError, SimulationResult, TimeProvider, Workload, chaos_ended_at, chaos_window,
    in_chaos, record, shard,
};

const WINDOW: Duration = Duration::from_secs(5);

type Shared<T> = Arc<Mutex<T>>;

fn lock<T>(shared: &Shared<T>) -> std::sync::MutexGuard<'_, T> {
    shared.lock().expect("Mutex poisoned: prior task panicked")
}

/// One injector run: the window it ran in, when it started, when it stopped.
#[derive(Debug, Clone, PartialEq)]
struct Run {
    window: u32,
    started: Duration,
    stopped: Duration,
}

/// Waits for its window to end, and records the run.
struct Recorder(Shared<Vec<Run>>);

#[async_trait]
impl FaultInjector for Recorder {
    fn name(&self) -> &'static str {
        "recorder"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        let window = chaos_window();
        let started = ctx.time().now();
        ctx.chaos_shutdown().cancelled().await;
        // The cutoff, not the time this task ran again: the run loop may
        // step to the next event first.
        let stopped = chaos_ended_at().expect("a window ends before its injector stops");
        lock(&self.0).push(Run {
            window,
            started,
            stopped,
        });
        Ok(())
    }
}

/// One sample of the run's chaos state.
#[derive(Debug, Clone, PartialEq)]
struct Sample {
    at: Duration,
    in_chaos: bool,
    ended_at: Option<Duration>,
    window: u32,
}

/// Samples the chaos state every 100 ms for 40 s.
struct Sampler(Shared<Vec<Sample>>);

#[async_trait]
impl Workload for Sampler {
    fn name(&self) -> &'static str {
        "sampler"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        for _ in 0..400 {
            lock(&self.0).push(Sample {
                at: ctx.time().now(),
                in_chaos: in_chaos(),
                ended_at: chaos_ended_at(),
                window: chaos_window(),
            });
            ctx.time()
                .sleep(Duration::from_millis(100))
                .await
                .map_err(|e| SimulationError::InvalidState(e.to_string()))?;
        }
        Ok(())
    }
}

struct Seen {
    runs: Vec<Run>,
    samples: Vec<Sample>,
}

fn run_seed(
    seed: u64,
    rounds: std::ops::RangeInclusive<u32>,
    gap: std::ops::RangeInclusive<Duration>,
) -> Seen {
    let runs: Shared<Vec<Run>> = Arc::default();
    let samples: Shared<Vec<Sample>> = Arc::default();
    let factory_runs = runs.clone();
    let report = SimulationBuilder::new()
        .workload(Sampler(samples.clone()))
        .fault_factory(move || Box::new(Recorder(factory_runs.clone())))
        .chaos_duration(WINDOW)
        .chaos_rounds(rounds, gap)
        .set_iterations(1)
        .set_debug_seeds(vec![seed])
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(report.failed_runs, 0, "seed {seed}: {report}");
    let runs = lock(&runs).clone();
    let samples = lock(&samples).clone();
    Seen { runs, samples }
}

#[test]
fn each_window_runs_fresh_injectors_and_each_gap_is_quiet() {
    let gap = Duration::from_secs(3);
    for seed in [1, 2, 42] {
        let Seen { runs, samples } = run_seed(seed, 3..=3, gap..=gap);
        assert_eq!(runs.len(), 3, "seed {seed}: {runs:?}");
        // A window's injector first runs at the next step after the window
        // starts, so its start is late by at most one sampler tick; the
        // cutoffs are exact.
        let tick = Duration::from_millis(101);
        let first_cutoff = runs[0].stopped;
        for (index, run) in runs.iter().enumerate() {
            let index = u32::try_from(index).expect("three windows");
            assert_eq!(run.window, index, "seed {seed}");
            assert_eq!(
                run.stopped,
                first_cutoff + (WINDOW + gap) * index,
                "seed {seed}: window {index} ends one window and one gap after the last"
            );
            let opened = run.stopped.saturating_sub(WINDOW);
            assert!(
                run.started >= opened && run.started <= opened + tick,
                "seed {seed}: window {index} started at {:?}, opened at {opened:?}",
                run.started
            );
        }
        // Inside a window chaos runs; inside a gap or the tail it does not,
        // and the cutoff names the end of the last window.
        for sample in &samples {
            let in_window = runs
                .iter()
                .find(|run| sample.at > run.started && sample.at < run.stopped);
            let after = runs.iter().rev().find(|run| sample.at > run.stopped);
            match (in_window, after) {
                (Some(run), _) => {
                    assert!(sample.in_chaos, "seed {seed}: {sample:?}");
                    assert_eq!(sample.window, run.window, "seed {seed}: {sample:?}");
                }
                (None, Some(run)) if !runs.iter().any(|r| sample.at == r.started) => {
                    let next = runs.iter().find(|r| r.started > run.stopped);
                    if next.is_none_or(|next| sample.at < next.started) {
                        assert!(!sample.in_chaos, "seed {seed}: {sample:?}");
                        assert_eq!(sample.ended_at, Some(run.stopped), "seed {seed}");
                        assert_eq!(sample.window, run.window, "seed {seed}");
                    }
                }
                // A sample at a window's opening tick, or before the first
                // injector ran, is on the edge: the injector's late start
                // (at most one tick) leaves it unjudged.
                (None, _) => {}
            }
        }
        assert!(
            samples.iter().any(|s| !s.in_chaos && s.window < 2),
            "seed {seed}: a gap was sampled"
        );
    }
}

#[test]
fn a_seed_draws_its_windows_and_replays_them() {
    let gap = Duration::from_secs(1)..=Duration::from_secs(4);
    let mut counts = std::collections::BTreeSet::new();
    for seed in 1..=12 {
        let first = run_seed(seed, 1..=3, gap.clone()).runs;
        let again = run_seed(seed, 1..=3, gap.clone()).runs;
        assert_eq!(first, again, "seed {seed} replays its windows");
        for pair in first.windows(2) {
            // The cutoffs are exact: the gap is the time between one cutoff
            // and the opening of the next window.
            let quiet = pair[1]
                .stopped
                .saturating_sub(WINDOW)
                .saturating_sub(pair[0].stopped);
            assert!(
                quiet >= *gap.start() && quiet <= *gap.end(),
                "seed {seed}: gap of {quiet:?}"
            );
        }
        counts.insert(first.len());
    }
    assert!(
        counts.len() > 1,
        "the seeds draw several window counts: {counts:?}"
    );
    assert!(
        counts.iter().all(|count| (1..=3).contains(count)),
        "{counts:?}"
    );
}

/// Ignores its window's end and sleeps through the gap, then records the
/// window it was built for and the window it wakes in.
struct Sleeper {
    sleep: Duration,
    woke: Shared<Vec<(u32, u32)>>,
}

#[async_trait]
impl FaultInjector for Sleeper {
    fn name(&self) -> &'static str {
        "sleeper"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        let own = chaos_window();
        ctx.time()
            .sleep(self.sleep)
            .await
            .map_err(|e| SimulationError::InvalidState(e.to_string()))?;
        lock(&self.woke).push((own, chaos_window()));
        Ok(())
    }
}

#[test]
fn an_injector_that_outlives_its_window_never_strikes_in_the_next() {
    let gap = Duration::from_secs(3);
    for seed in [1, 2, 42] {
        let woke: Shared<Vec<(u32, u32)>> = Arc::default();
        let factory_woke = woke.clone();
        // It wakes 1 s into the next window: its own copy there is fresh.
        let sleep = WINDOW + gap + Duration::from_secs(1);
        let report = SimulationBuilder::new()
            .workload(Sampler(Arc::default()))
            .fault_factory(move || {
                Box::new(Sleeper {
                    sleep,
                    woke: factory_woke.clone(),
                })
            })
            .chaos_duration(WINDOW)
            .chaos_rounds(3..=3, gap..=gap)
            .set_iterations(1)
            .set_debug_seeds(vec![seed])
            .run()
            .expect("simulation configuration is valid");
        assert_eq!(report.failed_runs, 0, "seed {seed}: {report}");
        let woke = lock(&woke).clone();
        assert!(
            woke.iter().all(|(own, now)| own == now),
            "seed {seed}: an injector struck outside its window: {woke:?}"
        );
    }
}

fn refusal(builder: SimulationBuilder) -> String {
    match builder.set_iterations(1).run() {
        Err(SimulationError::InvalidConfiguration(reason)) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn the_builder_refuses_windows_it_cannot_run() {
    let gap = Duration::from_secs(1)..=Duration::from_secs(2);
    let workload = || Sampler(Arc::default());
    let no_duration = refusal(
        SimulationBuilder::new()
            .workload(workload())
            .chaos_rounds(2..=3, gap.clone()),
    );
    assert!(
        no_duration.contains("needs SimulationBuilder::chaos_duration"),
        "{no_duration}"
    );
    let with_run = refusal(
        SimulationBuilder::new()
            .workload(workload())
            .chaos_duration(WINDOW)
            .chaos_until_run_ends()
            .chaos_rounds(2..=3, gap.clone()),
    );
    assert!(with_run.contains("chaos_until_run_ends"), "{with_run}");
    let no_window = refusal(
        SimulationBuilder::new()
            .workload(workload())
            .chaos_duration(WINDOW)
            .chaos_rounds(0..=0, gap),
    );
    assert!(no_window.contains("at least one window"), "{no_window}");
    let no_gap = refusal(
        SimulationBuilder::new()
            .workload(workload())
            .chaos_duration(WINDOW)
            .chaos_rounds(2..=2, Duration::ZERO..=Duration::ZERO),
    );
    assert!(no_gap.contains("quiet gap range above zero"), "{no_gap}");
}

/// One of three replicas of the shard `s`, whose records the code names. The
/// first one holds `s` alone. It lists all three 100 ms before the quiet gap
/// ends, and the two others write their first record `after` that.
struct Newborn {
    after: Duration,
    /// The third replica stops itself in the gap, for good.
    stops: bool,
}

/// When the new copies are listed.
const LISTED: Duration = Duration::from_millis(7_900);

async fn write_first_record(ctx: &SimContext, id: u64) -> SimulationResult<()> {
    let options = OpenOptions::create_write();
    let file = ctx.storage().open("data", options).await?;
    record!("s", id, [("data", 0..512)]);
    file.write_at(0, &[7; 512]).await?;
    file.sync_all().await?;
    ctx.storage().sync_dir(".").await?;
    Ok(())
}

#[async_trait]
impl Process for Newborn {
    fn name(&self) -> &'static str {
        "newborn"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let ip = |last: u8| format!("10.0.1.{last}");
        let me = (1..=3)
            .find(|at| ctx.my_ip() == ip(*at))
            .expect("a replica");
        if me == 1 {
            shard!("s", keep = Keep::AtLeast(1), members = vec![ip(1)]);
            write_first_record(ctx, 1).await?;
        }
        let first = if me == 1 { LISTED } else { LISTED + self.after };
        let now = ctx.time().now();
        if me == 3 && self.stops {
            let _ = ctx.time().sleep(LISTED.saturating_sub(now)).await;
            ctx.crash_self(RebootKind::Crash, None)?;
        } else if ctx.time().sleep(first.saturating_sub(now)).await.is_ok() {
            if me == 1 {
                let members = vec![ip(1), ip(2), ip(3)];
                shard!("s", keep = Keep::AtLeast(3), members = members);
            } else {
                write_first_record(ctx, me.into()).await?;
            }
        }
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

/// Two windows with a gap of 3 s between them, and the shard above. Gives
/// back when the second window started, and whether the check of the shards
/// failed.
fn run_newborn(after: Duration, stops: bool) -> (Duration, bool) {
    let samples: Shared<Vec<Sample>> = Arc::default();
    let gap = Duration::from_secs(3);
    let report = SimulationBuilder::new()
        .processes(3, move || Box::new(Newborn { after, stops }))
        .workload(Sampler(samples.clone()))
        .chaos_duration(WINDOW)
        .chaos_rounds(2..=2, gap..=gap)
        .set_iterations(1)
        .set_debug_seeds(vec![1])
        .run()
        .expect("simulation configuration is valid");
    let red = (report.assertion_violations.iter())
        .any(|broken| broken.contains("every shard is back within its rule"));
    let samples = lock(&samples);
    let second = samples.iter().find(|sample| sample.window == 1);
    (second.expect("a second window").at, red)
}

/// A shard that the code declares just before a gap ends has copies with no
/// record yet. No fault took them: the next window waits for the records.
/// With no end to that, the shard fails the run after one more gap. A shard
/// that is below its rule for another reason fails it at once.
#[test]
fn a_window_waits_for_the_first_records_of_a_new_shard() {
    let gap_ends = WINDOW + Duration::from_secs(3);
    assert_eq!(LISTED + Duration::from_millis(100), gap_ends);
    let near = |at: Duration, want: Duration| {
        assert!(
            at >= want && at < want + Duration::from_millis(250),
            "{at:?} is not just after {want:?}"
        );
    };

    let after = Duration::from_secs(1);
    let (second, red) = run_newborn(after, false);
    assert!(!red, "the records land while the window waits");
    near(second, LISTED + after);

    let (second, red) = run_newborn(Duration::from_secs(20), false);
    assert!(red, "a shard that is never born");
    near(second, gap_ends + Duration::from_secs(3));

    let (second, red) = run_newborn(after, true);
    assert!(red, "a copy that is down for good");
    near(second, gap_ends);
}

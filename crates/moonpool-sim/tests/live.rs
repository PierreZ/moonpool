//! `SimulationBuilder::live`: a live run advanced in steps is the same run as
//! `SimulationBuilder::run`, and a workload can take commands its caller
//! pushes between two steps. `SimulationBuilder::buggify_activation` keeps
//! such a run free of any fault that its caller did not ask for.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_sim::{
    FaultContext, FaultInjector, LiveStatus, Process, RandomProvider, SimContext,
    SimulationBuilder, SimulationError, SimulationReport, SimulationResult, TimeProvider, Workload,
};

/// What the run saw, shared with the factories.
type Seen = Arc<Mutex<Vec<(u64, String)>>>;

fn push(seen: &Seen, at: Duration, what: String) {
    let ms = u64::try_from(at.as_millis()).unwrap_or(u64::MAX);
    seen.lock()
        .expect("Mutex poisoned: prior task panicked")
        .push((ms, what));
}

/// A process that beats at random intervals until it is shut down.
struct Beat(Seen);

#[async_trait]
impl Process for Beat {
    fn name(&self) -> &'static str {
        "beat"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        while !ctx.shutdown().is_cancelled() {
            let pause: u64 = ctx.random().random_range(10..90);
            push(&self.0, ctx.time().now(), format!("beat {pause}"));
            if ctx
                .time()
                .sleep(Duration::from_millis(pause))
                .await
                .is_err()
            {
                break;
            }
        }
        Ok(())
    }
}

/// A workload that sleeps random amounts, then takes the commands queued
/// for it, until it reads `stop`.
struct Operator {
    seen: Seen,
    commands: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Workload for Operator {
    fn name(&self) -> &'static str {
        "operator"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        loop {
            let pause: u64 = ctx.random().random_range(5..50);
            if ctx
                .time()
                .sleep(Duration::from_millis(pause))
                .await
                .is_err()
            {
                return Ok(());
            }
            let taken: Vec<String> = std::mem::take(
                &mut *self
                    .commands
                    .lock()
                    .expect("Mutex poisoned: prior task panicked"),
            );
            for command in taken {
                push(&self.seen, ctx.time().now(), format!("command {command}"));
                if command == "stop" {
                    return Ok(());
                }
            }
        }
    }
}

fn builder(seen: &Seen, commands: &Arc<Mutex<Vec<String>>>) -> SimulationBuilder {
    let beats = seen.clone();
    SimulationBuilder::new()
        .processes(2, move || Box::new(Beat(beats.clone())))
        .workload(Operator {
            seen: seen.clone(),
            commands: commands.clone(),
        })
        .set_iterations(1)
        .set_debug_seeds(vec![42])
}

#[test]
fn a_live_run_is_the_same_run_as_a_whole_run() {
    // The whole run: the stop command is there from the start, and the
    // operator reads it after its first pause.
    let whole: Seen = Arc::default();
    let commands = Arc::new(Mutex::new(vec!["stop".to_string()]));
    builder(&whole, &commands).run().expect("the whole run");

    // The live run, advanced one simulated millisecond at a time.
    let live: Seen = Arc::default();
    let commands = Arc::new(Mutex::new(vec!["stop".to_string()]));
    let mut sim = builder(&live, &commands).live().expect("a live run");
    let clock = sim.clock();
    let mut target = Duration::ZERO;
    let mut steps = 0;
    loop {
        target += Duration::from_millis(1);
        steps += 1;
        match sim.advance(&mut || clock.now() >= target) {
            LiveStatus::Running => assert!(steps < 100_000, "the live run never ends"),
            LiveStatus::Finished(result) => {
                result.expect("the live run passes");
                break;
            }
        }
    }
    assert!(steps > 1, "the live run paused at least once");
    let whole = whole.lock().expect("whole").clone();
    let live = live.lock().expect("live").clone();
    assert!(!whole.is_empty(), "the whole run produced a trace");
    assert_eq!(live, whole, "pausing changes nothing in the run");
}

#[test]
fn a_command_pushed_between_steps_reaches_the_workload() {
    let seen: Seen = Arc::default();
    let commands = Arc::new(Mutex::new(Vec::new()));
    let mut sim = builder(&seen, &commands).live().expect("a live run");
    let clock = sim.clock();

    // Half a simulated second with no command: the run goes on.
    assert!(matches!(
        sim.advance(&mut || clock.now() >= Duration::from_millis(500)),
        LiveStatus::Running
    ));
    assert!(sim.now() >= Duration::from_millis(500));

    commands
        .lock()
        .expect("commands")
        .extend(["hello".to_string(), "stop".to_string()]);
    let status = sim.advance(&mut || false);
    assert!(matches!(status, LiveStatus::Finished(Ok(()))), "{status:?}");
    let seen = seen.lock().expect("seen").clone();
    let hello = seen
        .iter()
        .find(|(_, what)| what == "command hello")
        .expect("the workload read the command");
    assert!(
        hello.0 >= 500,
        "the command arrived after the pause: {hello:?}"
    );
    // Once finished, a live run stays finished.
    assert!(matches!(
        sim.advance(&mut || false),
        LiveStatus::Finished(Ok(()))
    ));
}

/// A live run dropped in the middle of its chaos window leaks nothing: the
/// builder and its factories are freed, the world is gone (the hint sink no
/// longer holds it), and buggify is off again (#460).
#[test]
fn a_live_run_dropped_during_chaos_leaves_no_state_behind() {
    let seen: Seen = Arc::default();
    let commands = Arc::new(Mutex::new(Vec::new()));
    let mut sim = builder(&seen, &commands)
        .enable_chaos([moonpool_sim::Chaos::Attrition {
            config: moonpool_sim::Attrition {
                prob_graceful: 0.0,
                prob_crash: 1.0,
                prob_wipe: 0.0,
                recovery_delay_ms: None,
                grace_period_ms: None,
                interval_ms: None,
                scope: moonpool_sim::AttritionScope::PerProcess,
            },
            mode: moonpool_sim::ChaosMode::Random,
        }])
        .chaos_duration(Duration::from_secs(10))
        .live()
        .expect("a live run");
    let clock = sim.clock();
    assert!(matches!(
        sim.advance(&mut || clock.now() >= Duration::from_millis(500)),
        LiveStatus::Running
    ));
    assert!(
        moonpool_buggify::is_simulated(),
        "buggify is on during the run"
    );
    drop(sim);

    assert_eq!(
        Arc::strong_count(&seen),
        1,
        "the builder's factory and the workload were dropped with the run"
    );
    assert_eq!(clock.now(), Duration::ZERO, "the world is gone");
    assert!(!moonpool_buggify::is_simulated(), "buggify is off again");
}

/// Reaches buggify sites at a fixed pace and notes each one that fires, then
/// a hint, which reboots it when it fires.
struct Fragile(Seen);

#[async_trait]
impl Process for Fragile {
    fn name(&self) -> &'static str {
        "fragile"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let ip = ctx.my_ip().to_string();
        push(&self.0, ctx.time().now(), format!("start {ip}"));
        if moonpool_sim::buggify_knob!(7_u64, 100..200) != 7 {
            push(&self.0, ctx.time().now(), "fired knob".to_string());
        }
        while !ctx.shutdown().is_cancelled() {
            for (site, fired) in [
                ("plain", moonpool_sim::buggify!()),
                ("rate", moonpool_sim::buggify_with_prob!(1.0)),
                ("fault", moonpool_sim::buggify_fault_with_prob!(1.0)),
                ("named", moonpool_sim::buggify_named!("live named", 1.0)),
                ("forced", moonpool_sim::buggify_named!("live forced", 1.0)),
            ] {
                if fired {
                    push(&self.0, ctx.time().now(), format!("fired {site}"));
                }
            }
            moonpool_sim::hint!("live round done", 1.0).await;
            if ctx.time().sleep(Duration::from_millis(20)).await.is_err() {
                break;
            }
        }
        Ok(())
    }
}

/// Crashes a process when its caller asks, and does nothing else.
struct Visitor(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl FaultInjector for Visitor {
    fn name(&self) -> &'static str {
        "visitor"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        while !ctx.chaos_shutdown().is_cancelled() {
            let asked =
                std::mem::take(&mut *self.0.lock().expect("Mutex poisoned: prior task panicked"));
            for ip in asked {
                ctx.crash_for(&ip, Duration::from_millis(100))?;
            }
            ctx.sleep(Duration::from_millis(10)).await?;
        }
        Ok(())
    }
}

/// Runs a live simulation for two simulated seconds with a visitor who
/// crashes the first process after one. Its attrition regime never reboots
/// by itself in that time: it is there for the hint. Returns the sites that fired, with
/// their time, and the starts of the first process.
fn watched(activation: Option<f64>) -> (Vec<(u64, String)>, usize) {
    let seen: Seen = Arc::default();
    let commands = Arc::new(Mutex::new(Vec::new()));
    let clicks = Arc::new(Mutex::new(Vec::new()));
    let (sites, visitor) = (seen.clone(), clicks.clone());
    let mut builder = SimulationBuilder::new()
        .processes(2, move || Box::new(Fragile(sites.clone())))
        .workload(Operator {
            seen: seen.clone(),
            commands,
        })
        .fault_factory(move || Box::new(Visitor(visitor.clone())))
        .enable_chaos([moonpool_sim::Chaos::Attrition {
            config: moonpool_sim::Attrition {
                prob_graceful: 0.0,
                prob_crash: 1.0,
                prob_wipe: 0.0,
                recovery_delay_ms: Some(50..100),
                grace_period_ms: None,
                interval_ms: Some(1_000_000..1_000_001),
                scope: moonpool_sim::AttritionScope::PerProcess,
            },
            mode: moonpool_sim::ChaosMode::Random,
        }])
        .chaos_duration(Duration::from_secs(3_600))
        .set_iterations(1)
        .set_debug_seeds(vec![42]);
    if let Some(chance) = activation {
        builder = builder.buggify_activation(chance);
    }
    let mut sim = builder.live().expect("a live run");
    let clock = sim.clock();
    assert!(matches!(
        sim.advance(&mut || clock.now() >= Duration::from_millis(500)),
        LiveStatus::Running
    ));
    assert!(
        moonpool_buggify::is_simulated(),
        "the code sees a simulation"
    );
    moonpool_sim::set_activation("live forced", true);
    assert!(matches!(
        sim.advance(&mut || clock.now() >= Duration::from_secs(1)),
        LiveStatus::Running
    ));
    let first = seen
        .lock()
        .expect("seen")
        .iter()
        .find_map(|(_, what)| what.strip_prefix("start ").map(str::to_string))
        .expect("a process started");
    clicks.lock().expect("clicks").push(first.clone());
    assert!(matches!(
        sim.advance(&mut || clock.now() >= Duration::from_secs(2)),
        LiveStatus::Running
    ));
    let seen = seen.lock().expect("seen").clone();
    let starts = format!("start {first}");
    let boots = seen.iter().filter(|(_, what)| *what == starts).count();
    let fired = seen
        .into_iter()
        .filter(|(_, what)| what.starts_with("fired "))
        .collect();
    (fired, boots)
}

#[test]
fn a_watched_run_draws_no_fault_by_itself() {
    let (fired, boots) = watched(Some(0.0));
    assert_eq!(
        boots, 2,
        "the visitor's crash lands, and the process returns"
    );
    assert!(
        fired.iter().any(|(_, what)| what == "fired forced"),
        "a site that the caller turns on fires"
    );
    assert!(
        fired
            .iter()
            .all(|(ms, what)| what == "fired forced" && *ms >= 500),
        "no other site fires, from the first step on: {fired:?}"
    );

    // Each site can fire: the same run with every site active. The knob is
    // left out: it draws once for the whole run, at 25%.
    let (fired, boots) = watched(Some(1.0));
    assert!(boots > 2, "the hint reboots the process: {boots} boots");
    for site in ["plain", "rate", "fault", "named", "forced"] {
        let what = format!("fired {site}");
        assert!(fired.iter().any(|(_, seen)| *seen == what), "{site}");
    }
}

#[test]
fn the_default_activation_is_a_half() {
    assert_eq!(watched(None), watched(Some(0.5)));
    assert_ne!(watched(None), watched(Some(0.0)));
}

#[test]
fn an_activation_that_is_no_chance_is_refused() {
    for chance in [-0.1, 1.1, f64::NAN] {
        let result: Result<SimulationReport, SimulationError> =
            builder(&Arc::default(), &Arc::default())
                .buggify_activation(chance)
                .run();
        assert!(
            matches!(
                &result,
                Err(SimulationError::InvalidConfiguration(why)) if why.contains("buggify_activation")
            ),
            "{chance}: {result:?}"
        );
        let live = builder(&Arc::default(), &Arc::default())
            .buggify_activation(chance)
            .live();
        assert!(
            matches!(live, Err(SimulationError::InvalidConfiguration(_))),
            "{chance}: {live:?}"
        );
    }
}

/// The random stream and buggify belong to the thread, so two live runs of one
/// thread would share them, and the drop of one would change the other.
#[test]
fn a_thread_holds_one_live_run() {
    let new = || builder(&Arc::default(), &Arc::default());
    let refused = |error: &SimulationError| matches!(error, SimulationError::InvalidState(why) if why.contains("drop it"));
    let held = new().live().expect("a live run");
    assert!(new().live().is_err_and(|error| refused(&error)));
    assert!(new().run().is_err_and(|error| refused(&error)));
    let elsewhere = std::thread::spawn(|| {
        let live = builder(&Arc::default(), &Arc::default()).live();
        live.is_ok()
    });
    assert!(elsewhere.join().expect("the other thread"));
    drop(held);
    // A builder that is refused holds nothing.
    assert!(new().set_iterations(0).live().is_err());
    drop(new().live().expect("the thread is free again"));
}

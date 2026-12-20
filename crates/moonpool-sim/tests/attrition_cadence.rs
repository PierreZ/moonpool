//! The attrition cadence: the interval between rounds is a knob, and on a
//! share of seeds a round strikes its victim again just after it restarts,
//! while it recovers.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_sim::{
    Attrition, AttritionScope, Chaos, ChaosMode, Process, SimContext, SimulationBuilder,
    SimulationResult, TimeProvider, Workload,
};

/// Every boot of every process: its IP, when it booted, and the last 10 ms
/// tick it saw alive.
type Lives = Arc<Mutex<Vec<(String, Duration, Duration)>>>;

fn lock<T>(shared: &Arc<Mutex<T>>) -> std::sync::MutexGuard<'_, T> {
    shared.lock().expect("Mutex poisoned: prior task panicked")
}

/// Records its boot, then marks itself alive every 10 ms until killed.
struct Ticker(Lives);

#[async_trait]
impl Process for Ticker {
    fn name(&self) -> &'static str {
        "ticker"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let booted = ctx.time().now();
        let at = {
            let mut lives = lock(&self.0);
            lives.push((ctx.my_ip().to_string(), booted, booted));
            lives.len() - 1
        };
        while !ctx.shutdown().is_cancelled() {
            if ctx.time().sleep(Duration::from_millis(10)).await.is_err() {
                break;
            }
            lock(&self.0)[at].2 = ctx.time().now();
        }
        Ok(())
    }
}

struct Wait(Duration);

#[async_trait]
impl Workload for Wait {
    fn name(&self) -> &'static str {
        "wait"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let _ = ctx.time().sleep(self.0).await;
        Ok(())
    }
}

fn run(seed: u64, interval_ms: std::ops::Range<usize>) -> Vec<(String, Duration, Duration)> {
    let lives: Lives = Arc::default();
    let factory = lives.clone();
    let report = SimulationBuilder::new()
        .processes(5, move || Box::new(Ticker(factory.clone())))
        .workload(Wait(Duration::from_secs(40)))
        .enable_chaos([Chaos::Attrition {
            config: Attrition {
                prob_graceful: 0.0,
                prob_crash: 1.0,
                prob_wipe: 0.0,
                recovery_delay_ms: Some(500..1500),
                grace_period_ms: None,
                interval_ms: Some(interval_ms),
                scope: AttritionScope::PerProcess,
            },
            mode: ChaosMode::Random,
        }])
        .chaos_duration(Duration::from_secs(30))
        .set_iterations(1)
        .set_debug_seeds(vec![seed])
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(report.failed_runs, 0, "seed {seed}: {report}");
    lock(&lives).clone()
}

/// A boot killed within `window` of its start that was itself a restart.
fn struck_in_recovery(lives: &[(String, Duration, Duration)], window: Duration) -> usize {
    lives
        .iter()
        .enumerate()
        .filter(|(i, (ip, booted, last))| {
            let restart = lives[..*i].iter().any(|(other, _, _)| other == ip);
            let killed = lives[i + 1..].iter().any(|(other, _, _)| other == ip);
            restart && killed && last.saturating_sub(*booted) < window
        })
        .count()
}

#[test]
fn a_short_interval_strikes_more_often() {
    let rounds = |interval: std::ops::Range<usize>| -> usize {
        (1..=4).map(|seed| run(seed, interval.clone()).len()).sum()
    };
    let often = rounds(200..400);
    let rare = rounds(4000..8000);
    assert!(
        often > 2 * rare,
        "{often} boots at 200-400 ms, {rare} at 4-8 s"
    );
}

/// Rounds 8 to 9 s apart, restarts 0.5 to 1.5 s after a kill: no plain
/// round lands within 520 ms of a restart, so only a strike during
/// recovery does.
#[test]
fn some_seeds_crash_a_process_during_its_recovery() {
    let window = Duration::from_millis(520);
    let struck: usize = (1..=16)
        .map(|seed| struck_in_recovery(&run(seed, 8000..9000), window))
        .sum();
    assert!(
        struck > 0,
        "no process was struck within {window:?} of its restart"
    );
}

#[test]
fn the_same_seed_strikes_on_the_same_schedule() {
    assert_eq!(run(7, 1000..2000), run(7, 1000..2000));
}

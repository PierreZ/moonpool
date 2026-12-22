//! Stale process lifecycle events (#457): a kill or a restart decided for
//! one boot of a process must not hit a later boot, and must not end a
//! hold-down.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_sim::{
    FaultContext, FaultInjector, Process, RebootKind, SimContext, SimulationBuilder,
    SimulationError, SimulationResult, TimeProvider, Workload,
};

/// A process that counts its boots, then waits for its shutdown token.
struct CountedIdle {
    boots: Arc<AtomicUsize>,
}

#[async_trait]
impl Process for CountedIdle {
    fn name(&self) -> &'static str {
        "idle"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        self.boots.fetch_add(1, Ordering::SeqCst);
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

/// Sleeps 10 s, then returns.
struct TenSeconds;

#[async_trait]
impl Workload for TenSeconds {
    fn name(&self) -> &'static str {
        "ten_seconds"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.time()
            .sleep(Duration::from_secs(10))
            .await
            .map_err(|error| SimulationError::InvalidState(error.to_string()))
    }
}

/// One step of a script: what to do to process 0.
#[derive(Clone, Copy)]
enum Step {
    /// A graceful reboot with a 4 s grace period and a 1 ms recovery.
    GracefulReboot,
    /// A crash reboot with a 5 s recovery.
    CrashReboot,
    /// A hold-down crash.
    HoldDown,
    /// An explicit restart.
    Restart,
}

/// Runs `script` on process 0: each step after its delay from the start.
struct Script {
    script: Vec<(Duration, Step)>,
}

#[async_trait]
impl FaultInjector for Script {
    fn name(&self) -> &'static str {
        "script"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        let ip = ctx.process_ips()[0].clone();
        let start = ctx.time().now();
        for (at, step) in self.script.clone() {
            let wait = (start + at).saturating_sub(ctx.time().now());
            ctx.time()
                .sleep(wait)
                .await
                .map_err(|error| SimulationError::InvalidState(error.to_string()))?;
            match step {
                Step::GracefulReboot => {
                    ctx.reboot_with_delays(&ip, RebootKind::Graceful, &(1..2), &(4000..4001))?;
                }
                Step::CrashReboot => {
                    ctx.reboot_with_delays(&ip, RebootKind::Crash, &(5000..5001), &(1..2))?;
                }
                Step::HoldDown => ctx.crash(&ip)?,
                Step::Restart => ctx.restart(&ip)?,
            }
        }
        Ok(())
    }
}

/// Run `script` on one process and return how many times it booted.
fn boots_after(script: Vec<(Duration, Step)>) -> usize {
    let boots = Arc::new(AtomicUsize::new(0));
    let process_boots = Arc::clone(&boots);
    let report = SimulationBuilder::new()
        .processes(1, move || {
            Box::new(CountedIdle {
                boots: Arc::clone(&process_boots),
            })
        })
        .workload(TenSeconds)
        .fault_factory(move || {
            Box::new(Script {
                script: script.clone(),
            })
        })
        .chaos_duration(Duration::from_secs(30))
        .set_iterations(1)
        .set_debug_seeds(vec![42])
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(report.failed_runs, 0, "{:?}", report.seeds_failing);
    boots.load(Ordering::SeqCst)
}

/// The issue's case: a restart during a grace period boots the process
/// again, and the grace-period kill at 4 s must not kill that new boot.
#[test]
fn a_stale_grace_period_kill_spares_the_new_boot() {
    let boots = boots_after(vec![
        (Duration::ZERO, Step::GracefulReboot),
        (Duration::from_secs(1), Step::Restart),
    ]);
    assert_eq!(boots, 2, "the first boot and the restart, no third boot");
}

/// A hold-down crash after a crash reboot: the recovery restart of the
/// reboot must not end the hold-down.
#[test]
fn a_pending_recovery_restart_does_not_end_a_hold_down() {
    let boots = boots_after(vec![
        (Duration::ZERO, Step::CrashReboot),
        (Duration::from_secs(1), Step::HoldDown),
    ]);
    assert_eq!(boots, 1, "the process stays down: no restart boots it");
}

/// A second hold-down of a process already held down leaves it down: the
/// engine refuses the stop of a stopped machine, and nothing restarts it.
#[test]
fn a_second_hold_down_leaves_the_process_down() {
    let boots = boots_after(vec![
        (Duration::ZERO, Step::HoldDown),
        (Duration::from_secs(1), Step::HoldDown),
    ]);
    assert_eq!(boots, 1, "the process stays down: no restart boots it");
}

/// An explicit restart after a crash reboot: the recovery restart of the
/// reboot must not restart the healthy new boot in place.
#[test]
fn a_pending_recovery_restart_spares_an_explicit_restart() {
    let boots = boots_after(vec![
        (Duration::ZERO, Step::CrashReboot),
        (Duration::from_secs(1), Step::Restart),
    ]);
    assert_eq!(boots, 2, "the first boot and the explicit restart");
}

/// The usual chain still runs: a graceful reboot kills after its grace
/// period and restarts after its recovery delay.
#[test]
fn a_graceful_reboot_still_restarts() {
    let boots = boots_after(vec![(Duration::ZERO, Step::GracefulReboot)]);
    assert_eq!(boots, 2, "the first boot and the restart after the grace");
}

/// A process that records the simulated time of each boot, then waits
/// for its shutdown token.
struct TimedIdle {
    boots: Arc<std::sync::Mutex<Vec<Duration>>>,
}

#[async_trait]
impl Process for TimedIdle {
    fn name(&self) -> &'static str {
        "timed_idle"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        self.boots
            .lock()
            .expect("Mutex poisoned: prior task panicked")
            .push(ctx.time().now());
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

/// Sleeps 30 s, then returns: the run goes on long past the chaos end.
struct ThirtySeconds;

#[async_trait]
impl Workload for ThirtySeconds {
    fn name(&self) -> &'static str {
        "thirty_seconds"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.time()
            .sleep(Duration::from_secs(30))
            .await
            .map_err(|error| SimulationError::InvalidState(error.to_string()))
    }
}

/// A graceful reboot of process 0 at 1.5 s with a 10 s grace period and a
/// 1 s recovery delay.
struct LateGracefulReboot;

#[async_trait]
impl FaultInjector for LateGracefulReboot {
    fn name(&self) -> &'static str {
        "late_graceful_reboot"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        let ip = ctx.process_ips()[0].clone();
        ctx.time()
            .sleep(Duration::from_millis(1500))
            .await
            .map_err(|error| SimulationError::InvalidState(error.to_string()))?;
        ctx.reboot_with_delays(&ip, RebootKind::Graceful, &(1000..1001), &(10_000..10_001))?;
        Ok(())
    }
}

/// #342: a graceful reboot decided just before the chaos end does not keep
/// the process down for its whole grace period into the quiet tail. The
/// chaos end at 2 s force-kills it, the restart follows 1 s later, and the
/// grace's own kill at 11.5 s is dropped: two boots, no third.
#[test]
fn the_chaos_end_cuts_a_pending_grace_period_short() {
    let boots = Arc::new(std::sync::Mutex::new(Vec::new()));
    let process_boots = Arc::clone(&boots);
    let report = SimulationBuilder::new()
        .processes(1, move || {
            Box::new(TimedIdle {
                boots: Arc::clone(&process_boots),
            })
        })
        .workload(ThirtySeconds)
        .fault_factory(|| Box::new(LateGracefulReboot))
        .chaos_duration(Duration::from_secs(2))
        .set_iterations(1)
        .set_debug_seeds(vec![42])
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(report.failed_runs, 0, "{:?}", report.seeds_failing);
    let boots = boots
        .lock()
        .expect("Mutex poisoned: prior task panicked")
        .clone();
    assert_eq!(boots.len(), 2, "the first boot and one restart: {boots:?}");
    let restart = boots[1].saturating_sub(boots[0]);
    assert!(
        restart < Duration::from_secs(4),
        "the restart follows the chaos end, not the 10 s grace: {restart:?}"
    );
}

/// Runs through its grace period: it ignores the shutdown.
struct Stubborn;

#[async_trait]
impl Process for Stubborn {
    fn name(&self) -> &'static str {
        "stubborn"
    }

    async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> {
        std::future::pending().await
    }
}

/// Retires process 0 at 1 s, in its grace period, and counts the kills of
/// the whole run.
struct RetireInGrace {
    kills: Arc<AtomicUsize>,
}

#[async_trait]
impl Workload for RetireInGrace {
    fn name(&self) -> &'static str {
        "retire_in_grace"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let sleep = |time| async move {
            ctx.time()
                .sleep(time)
                .await
                .map_err(|error| SimulationError::InvalidState(error.to_string()))
        };
        sleep(Duration::from_secs(1)).await?;
        ctx.deployment().retire("10.0.1.1")?;
        sleep(Duration::from_secs(9)).await?;
        let kills = ctx
            .faults()
            .records()
            .iter()
            .filter(|record| record.event.kind() == "process_force_kill")
            .count();
        self.kills.store(kills, Ordering::SeqCst);
        Ok(())
    }
}

/// A process that retires in its grace period is gone: the kill at the end
/// of the grace period finds nothing and is no second fault.
#[test]
fn a_process_retired_in_its_grace_period_is_not_killed_again() {
    let kills = Arc::new(AtomicUsize::new(usize::MAX));
    let counted = Arc::clone(&kills);
    let report = SimulationBuilder::new()
        .processes(1, || Box::new(Stubborn))
        .workload(RetireInGrace { kills: counted })
        .fault_factory(|| {
            Box::new(Script {
                script: vec![(Duration::ZERO, Step::GracefulReboot)],
            })
        })
        .chaos_duration(Duration::from_secs(30))
        .set_iterations(1)
        .set_debug_seeds(vec![42])
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(report.failed_runs, 0, "{report}");
    assert_eq!(kills.load(Ordering::SeqCst), 0, "the retire is no kill");
}

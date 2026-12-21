//! Plumbing shared by the examples and their `sim-*` binaries.
//!
//! Nothing here is part of what an example demonstrates: it is the error
//! wrapping, shutdown racing, attrition preset and exit-code handling that
//! every example would otherwise repeat verbatim.

use std::future::Future;
use std::process;

use moonpool_sim::{
    Attrition, AttritionScope, Chaos, ChaosMode, ExplorationReport, SimContext, SimulationError,
    SimulationReport, SimulationResult,
};

/// Wrap a message as [`SimulationError::InvalidState`].
pub fn invalid_state(message: impl Into<String>) -> SimulationError {
    SimulationError::InvalidState(message.into())
}

/// Resolve the IP of the process registered under `name`.
///
/// # Errors
///
/// Returns [`SimulationError::InvalidState`] when no such process exists.
pub fn peer_ip(ctx: &SimContext, name: &str) -> SimulationResult<String> {
    ctx.peer(name)
        .ok_or_else(|| invalid_state(format!("{name} process not found")))
}

/// Drive `future` unless the context's shutdown token fires first.
///
/// Returns `None` on shutdown. The race is `biased` toward `future`, so no
/// scheduling randomness is drawn.
pub async fn unless_shutdown<F: Future>(ctx: &SimContext, future: F) -> Option<F::Output> {
    moonpool_sim::select! {
        biased;
        output = future => Some(output),
        () = ctx.shutdown().cancelled() => None,
    }
}

/// Random-mode attrition within `scope`: 30% graceful, 50% crash, 20%
/// wipe, default delays. The fault engine admits each reboot.
#[must_use]
pub fn reboot_attrition(scope: AttritionScope) -> Chaos {
    Chaos::Attrition {
        config: Attrition {
            prob_graceful: 0.3,
            prob_crash: 0.5,
            prob_wipe: 0.2,
            recovery_delay_ms: None,
            grace_period_ms: None,
            interval_ms: None,
            scope,
        },
        mode: ChaosMode::Random,
    }
}

/// The number in the environment variable `name`, if it is set. A value
/// that is set but is not a number stops the run: falling back to the
/// default would run other seeds than the ones asked for, in silence.
#[must_use]
pub fn env<T: std::str::FromStr>(name: &str) -> Option<T> {
    let value = std::env::var(name).ok()?;
    if let Ok(number) = value.trim().parse() {
        return Some(number);
    }
    eprintln!("{name}={value:?} is not a number");
    process::exit(2);
}

/// The seed count in the environment variable `name`, or `default`. Zero
/// stops the run: zero seeds would pass without running anything.
#[must_use]
pub fn seed_count(name: &str, default: usize) -> usize {
    let seeds = env(name).unwrap_or(default);
    if seeds == 0 {
        eprintln!("{name}=0 runs nothing: ask for at least one seed");
        process::exit(2);
    }
    seeds
}

/// The always-assertion the determinism canary fires on each replay.
const CANARY_MATCHED: &str = "determinism canary: replay matched the recorded draw sequence";

/// Print `report` and exit with status 1 when a seed failed or an always
/// assertion broke, the determinism canary's among them, or when no seed
/// was replayed at all. Coverage is not
/// judged: a canary campaign runs a few seeds twice to prove they replay,
/// and the main campaign of the same binary judges what they reach.
pub fn finish_or_exit_on_divergence(report: &SimulationReport) {
    report.eprint();
    eprintln!("(a canary campaign judges replays, not coverage)");
    if report.is_failure() {
        eprintln!(
            "ERROR: canary campaign: {} seeds failed {:?}, {} assertion violations, {} dropped assertion allocations",
            report.seeds_failing.len(),
            report.seeds_failing,
            report.assertion_violations.len(),
            report.dropped_assertion_allocations,
        );
        process::exit(1);
    }
    finish_or_exit_unless_reached(report, CANARY_MATCHED);
}

/// Print the report and exit non-zero when the run did not pass.
///
/// Gates on [`SimulationReport::exit_code`], not on `seeds_failing` alone: an
/// always-violation, an assertion-table overflow, a coverage gap and an
/// unsaturated sweep are recorded at run level and may fail no individual
/// seed.
pub fn finish_or_exit_on_failure(report: &SimulationReport) {
    report.eprint();

    let code = report.exit_code();
    if code != 0 {
        eprintln!(
            "ERROR: {} seeds failed {:?}, {} assertion violations, {} dropped assertion allocations, {} coverage violations, convergence timeout: {}",
            report.seeds_failing.len(),
            report.seeds_failing,
            report.assertion_violations.len(),
            report.dropped_assertion_allocations,
            report.coverage_violations.len(),
            report.convergence_timeout
        );
        process::exit(code);
    }
}

/// Exit non-zero unless the run reached the assertion `msg` at least once.
///
/// For a `reachable` assertion that lives in the simulator, not in the
/// example: one never reached is absent from the report and fails nothing,
/// so a run that stopped exercising the path would stay green.
///
/// # Panics
///
/// When `msg` is longer than the 63 bytes the assertion table keeps of a
/// message: such a message could never be found reached.
pub fn finish_or_exit_unless_reached(report: &SimulationReport, msg: &str) {
    // The assertion table keeps 63 bytes of a message: a longer one is
    // stored cut and never matches here, so the run would fail as unreached.
    assert!(
        msg.len() <= 63,
        "the must-reach message {msg:?} is longer than the 63 bytes the assertion table keeps"
    );
    let reached = report
        .assertion_details
        .iter()
        .any(|detail| detail.msg == msg && detail.pass_count > 0);
    if !reached {
        eprintln!("ERROR: the run never reached \"{msg}\"");
        process::exit(1);
    }
}

/// Print the report and exit non-zero unless exploration found the planted
/// bug.
///
/// For a planted-bug example (maze) whose seeds are *expected* to fail.
/// Running a timeline is not enough: an exploration that expands one level
/// and stalls, or never reaches the bug, must not exit 0.
pub fn finish_or_exit_unless_bug_found(report: &SimulationReport) {
    report.eprint();

    let exploration = explored(report);
    if exploration.bugs_found == 0 {
        eprintln!(
            "ERROR: exploration ran {} timelines but never reached the planted bug",
            exploration.total_timelines
        );
        process::exit(1);
    }
}

/// Print the report and exit non-zero unless exploration either found the
/// planted bug or drove the numeric assertion `msg` to a watermark of at least
/// `floor`.
///
/// For a planted-bug example (dungeon) whose bug is deep enough that a CI
/// budget does not reliably reach it: the depth the exploration did reach is
/// then the regression signal, so a stall at a shallow level fails the run.
pub fn finish_or_exit_below_watermark(report: &SimulationReport, msg: &str, floor: i64) {
    report.eprint();

    let exploration = explored(report);
    if exploration.bugs_found > 0 {
        return;
    }
    let watermark = report
        .assertion_details
        .iter()
        .find(|detail| detail.msg == msg)
        .map(|detail| detail.watermark);
    match watermark {
        Some(watermark) if watermark >= floor => {}
        Some(watermark) => {
            eprintln!(
                "ERROR: exploration ran {} timelines, found no bug, and drove \"{msg}\" only to {watermark} (floor {floor})",
                exploration.total_timelines
            );
            process::exit(1);
        }
        None => {
            eprintln!("ERROR: exploration never evaluated \"{msg}\"");
            process::exit(1);
        }
    }
}

/// The exploration section of `report`, exiting non-zero when exploration did
/// not run or ran no timeline.
fn explored(report: &SimulationReport) -> &ExplorationReport {
    let Some(exploration) = report.exploration.as_ref() else {
        eprintln!("ERROR: exploration did not run");
        process::exit(1);
    };
    if exploration.total_timelines == 0 {
        eprintln!("ERROR: no timelines explored");
        process::exit(1);
    }
    exploration
}

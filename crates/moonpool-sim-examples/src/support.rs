//! Plumbing shared by the examples and their `sim-*` binaries.
//!
//! Nothing here is part of what an example demonstrates: it is the error
//! wrapping, shutdown racing, attrition preset and exploration report that
//! several examples would otherwise repeat verbatim.

use std::future::Future;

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

/// The exploration section of `report`.
///
/// # Errors
///
/// When exploration did not run, or ran no timeline.
pub fn explored(report: &SimulationReport) -> Result<&ExplorationReport, String> {
    match report.exploration.as_ref() {
        None => Err("exploration did not run".into()),
        Some(exploration) if exploration.total_timelines == 0 => {
            Err("no timelines explored".into())
        }
        Some(exploration) => Ok(exploration),
    }
}

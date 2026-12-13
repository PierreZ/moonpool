//! The simulator's side of [`moonpool_buggify::hint!`]: a moment the code
//! under test names becomes a fault only when the seed's own chaos allows
//! one.
//!
//! A [`hint!`](moonpool_buggify::hint!) point that fires asks the
//! simulator's hint sink. The sink finds the calling process by the task
//! being polled (the executor's task owner), then hands the decision to the
//! seed's first attrition regime. That regime's reboot-kind weights and
//! recovery delays apply, exactly as for its own timed reboots, so a seed
//! whose swarm drew the never-reboot regime never reboots on a hint either.
//! The hinting process takes the strongest kind, from the drawn one down,
//! that the fault engine allows there (see [`shard`](super::shard)): a
//! wipe, else a crash, else a kill that keeps the page cache. A hint maps
//! to a reboot kind only: a storage fault needs an I/O to land on, and it
//! rolls there.

use moonpool_buggify::hint::{Sink, Strike};

use crate::runner::fault_injector::{AttritionInjector, FaultContext};
use crate::{assert_reachable, assert_sometimes_each};

/// Strikes a process at its own hint, under the seed's attrition regimes.
pub(crate) struct HintSink {
    ctx: FaultContext,
    regimes: Vec<AttritionInjector>,
}

impl HintSink {
    /// A sink deciding through `regimes`, the run's resolved attrition
    /// regimes in registration order.
    pub(crate) fn new(ctx: FaultContext, regimes: Vec<AttritionInjector>) -> Self {
        Self { ctx, regimes }
    }
}

impl Sink for HintSink {
    fn strike(&self, label: &'static str) -> Strike {
        let Some(owner) = crate::executor::current_owner() else {
            assert_reachable!("hint: a hint outside a process is ignored");
            return Strike::None;
        };
        let ip = owner.to_string();
        let Some(regime) = self.regimes.first() else {
            assert_reachable!("hint: no attrition regime runs");
            return Strike::None;
        };
        let strike = match regime.reboot_on_hint(&self.ctx, &ip) {
            Ok(true) => Strike::Killed,
            Ok(false) => Strike::None,
            Err(error) => {
                tracing::warn!(%error, %ip, label, "hint not taken");
                Strike::None
            }
        };
        if strike == Strike::Killed {
            tracing::info!(%ip, label, "hint: rebooting the process at its own hint");
            assert_reachable!("hint: a process rebooted at its own hint");
        }
        assert_sometimes_each!(
            "hint_struck",
            [("killed", i64::from(strike == Strike::Killed))]
        );
        strike
    }
}

//! Wall-clock steps: NTP or an operator sets a machine's clock.
//!
//! Under [`Chaos::Clocks`](crate::Chaos::Clocks), when the seed runs with the
//! clock model and a chaos window, this injector waits a drawn interval,
//! picks one live process and steps the wall clock of its machine forward or
//! back by a drawn amount. Its monotonic clocks (`now()`, `timer()`) do not
//! move, as on a real machine. A lease or a certificate checked against
//! `wall_clock()` then expires early, or lives on, or a later stamp is
//! below an earlier one.
//!
//! The steps stop with the chaos window and are not undone: a machine whose
//! clock was stepped keeps that clock, as after a real correction.

use std::net::IpAddr;
use std::time::Duration;

use async_trait::async_trait;

use super::fault_injector::{FaultContext, FaultInjector};
use crate::sim::{sim_random_bool, sim_random_range};
use crate::{SimulationResult, assert_reachable};

/// The wait between two steps, in milliseconds.
const INTERVAL_MS: std::ops::Range<u64> = 2_000..20_000;

/// The size of a step, in milliseconds: from more than NTP's 128 ms step
/// threshold to a few seconds.
const STEP_MS: std::ops::Range<i64> = 200..5_000;

/// The built-in injector that steps wall clocks.
pub(crate) struct ClockStepInjector;

#[async_trait]
impl FaultInjector for ClockStepInjector {
    fn name(&self) -> &'static str {
        "clock_step"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        loop {
            let wait = sim_random_range(INTERVAL_MS);
            ctx.sleep(Duration::from_millis(wait)).await?;
            if ctx.chaos_shutdown().is_cancelled() {
                return Ok(());
            }
            let mut pool: Vec<IpAddr> = ctx
                .process_ips()
                .into_iter()
                .filter(|ip| !ctx.is_dead(ip))
                .filter_map(|ip| ip.parse().ok())
                .collect();
            pool.sort_unstable();
            pool.dedup();
            if pool.is_empty() {
                continue;
            }
            let ip = pool[sim_random_range(0..pool.len())];
            let size = sim_random_range(STEP_MS);
            let delta_ms = if sim_random_bool(0.5) {
                assert_reachable!("clocks: a wall clock stepped forward");
                size
            } else {
                assert_reachable!("clocks: a wall clock stepped back");
                -size
            };
            tracing::info!(%ip, delta_ms, "clock_step: wall clock stepped");
            ctx.step_wall_clock(ip, delta_ms);
        }
    }
}

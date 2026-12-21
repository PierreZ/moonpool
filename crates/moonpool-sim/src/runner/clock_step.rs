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
//! Each step moves the machine's steps to a new target in
//! `± MAX_STEPPED_MS`, so the skew stays bounded however long the window.
//! The steps stop with the chaos window, and recovery mode steps each
//! machine back to its offset.

use std::net::IpAddr;
use std::time::Duration;

use async_trait::async_trait;

use super::fault_injector::{FaultContext, FaultInjector};
use crate::sim::sim_random_range;
use crate::{SimulationResult, assert_reachable};

/// The wait between two steps, in milliseconds.
const INTERVAL_MS: std::ops::Range<u64> = 2_000..20_000;

/// The bound of the sum of a machine's steps, in milliseconds, either way.
const MAX_STEPPED_MS: i64 = 5_000;

/// The smallest step, in milliseconds: more than NTP's 128 ms step
/// threshold.
const MIN_STEP_MS: i64 = 200;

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
            let target = sim_random_range(-MAX_STEPPED_MS..MAX_STEPPED_MS + 1);
            let delta_ms = target - ctx.wall_clock_steps_ms(ip);
            if delta_ms.abs() < MIN_STEP_MS {
                continue;
            }
            if delta_ms > 0 {
                assert_reachable!("clocks: a wall clock stepped forward");
            } else {
                assert_reachable!("clocks: a wall clock stepped back");
            }
            tracing::info!(%ip, delta_ms, "clock_step: wall clock stepped");
            ctx.step_wall_clock(ip, delta_ms);
        }
    }
}

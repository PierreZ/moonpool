//! Process pauses: a process freezes, keeps everything, and wakes up late.
//!
//! A GC pause, a VM migration, a `SIGSTOP` or a laptop lid: the process stops
//! running for a while and then goes on as if nothing happened. Its memory
//! and its disk stay as they were, its timers fire into the void, its peers
//! see no answer, and when it wakes every task that woke runs at once, with
//! a view of the world that is as old as the pause. A leader that held a
//! lease before the pause still believes it holds it; a lock owner still
//! believes it owns the lock. A crash is easy to see; a pause is not.
//!
//! Each pause is short (a GC, [`Pause::short_ms`]) or, one time in four by
//! default, long (a migration, [`Pause::long_ms`], longer than the usual RPC
//! and lease timeouts), so both come up on most seeds. At most
//! [`Pause::max_paused`] processes are paused at once.
//!
//! A pause costs no copy: the process loses no byte, so the fault engine
//! does not judge it, as it does not judge a gray failure. A kill ends a
//! pause (the next boot starts awake), and
//! [`SimWorld::enter_recovery_mode`](crate::SimWorld::enter_recovery_mode)
//! wakes every paused process, so the quiet tail runs with no pause.

use std::net::IpAddr;
use std::ops::Range;
use std::time::Duration;

use async_trait::async_trait;

use super::fault_injector::{FaultContext, FaultInjector};
use super::gray_failure::GrayVictims;
use crate::sim::{sim_random_bool, sim_random_range};
use crate::{SimulationResult, assert_reachable};

/// A pause regime (see [`Chaos::Pause`](crate::Chaos::Pause)).
///
/// The injector waits a drawn interval, picks one live process that the
/// `victims` filter admits and that is not paused, and pauses it for a
/// drawn length. It skips the strike when [`max_paused`](Self::max_paused)
/// processes are paused already.
#[derive(Debug, Clone, PartialEq)]
pub struct Pause {
    /// Which processes may be paused (as for a gray failure).
    pub victims: GrayVictims,
    /// The budget: at most this many processes are paused at the same time.
    pub max_paused: usize,
    /// The wait between two strikes, in milliseconds (`500..5000` by
    /// default).
    pub interval_ms: Range<u64>,
    /// The length of a short pause, in milliseconds (`10..1000` by default:
    /// a GC pause).
    pub short_ms: Range<u64>,
    /// The length of a long pause, in milliseconds (`1000..10_000` by
    /// default: longer than the usual RPC and lease timeouts).
    pub long_ms: Range<u64>,
    /// The chance that a pause is long (`0.25` by default).
    pub long_probability: f64,
}

impl Pause {
    /// A regime that pauses at most `max_paused` processes of any group at
    /// once, with the default interval and lengths.
    #[must_use]
    pub fn new(max_paused: usize) -> Self {
        Self {
            victims: GrayVictims::Any,
            max_paused,
            interval_ms: 500..5000,
            short_ms: 10..1000,
            long_ms: 1000..10_000,
            long_probability: 0.25,
        }
    }

    /// The same regime, restricted to the processes `victims` admits.
    #[must_use]
    pub fn victims(self, victims: GrayVictims) -> Self {
        Self { victims, ..self }
    }

    /// Why this regime cannot run, if it cannot.
    pub(crate) fn invalid(&self, registered: &[&str]) -> Option<String> {
        if let GrayVictims::Group(group) = &self.victims
            && !registered.contains(&group.as_str())
        {
            return Some(format!(
                "a Pause names the unregistered group '{group}' \
                 (declare a group spawned mid-run with SimulationBuilder::spawnable_group)"
            ));
        }
        if self.max_paused == 0 {
            return Some("a Pause with max_paused 0 never pauses a process".into());
        }
        if self.interval_ms.is_empty() || self.interval_ms.start == 0 {
            return Some(format!(
                "a Pause interval must be a non-empty range that starts above 0 (got {:?})",
                self.interval_ms
            ));
        }
        for (name, range) in [("short", &self.short_ms), ("long", &self.long_ms)] {
            if range.is_empty() || range.start == 0 {
                return Some(format!(
                    "a Pause {name} length must be a non-empty range that starts above 0 (got {range:?})"
                ));
            }
        }
        if !(0.0..=1.0).contains(&self.long_probability) {
            return Some(format!(
                "a Pause long_probability must lie in 0..=1 (got {})",
                self.long_probability
            ));
        }
        None
    }

    /// The per-seed swarm coin: one draw, always. A seed whose coin falls
    /// off runs no pause.
    pub(crate) fn swarm_for_seed(&self) -> Option<Self> {
        sim_random_bool(0.5).then(|| self.clone())
    }

    /// One pause length: two draws, always (the coin, then the length).
    fn draw_duration(&self) -> Duration {
        let long = sim_random_bool(self.long_probability);
        let range = if long { &self.long_ms } else { &self.short_ms };
        Duration::from_millis(sim_random_range(range.clone()))
    }
}

/// The built-in injector behind [`Chaos::Pause`](crate::Chaos::Pause).
pub(crate) struct PauseInjector {
    config: Pause,
}

impl PauseInjector {
    pub(crate) fn new(config: Pause) -> Self {
        Self { config }
    }

    /// The processes with live tasks that the victim filter admits and that are
    /// not paused, in
    /// ascending IP order, and how many of the admitted ones are paused.
    fn pool(&self, ctx: &FaultContext) -> (Vec<IpAddr>, usize) {
        let mut ips: Vec<IpAddr> = ctx
            .process_ips()
            .into_iter()
            .filter(|ip| !ctx.is_dead(ip))
            .filter_map(|ip| ip.parse().ok())
            .filter(|ip| crate::executor::has_tasks(*ip))
            .filter(|ip| self.config.victims.admits(*ip, ctx.process_info()))
            .collect();
        ips.sort_unstable();
        ips.dedup();
        let paused = ips.iter().filter(|ip| ctx.is_paused(**ip)).count();
        ips.retain(|ip| !ctx.is_paused(*ip));
        (ips, paused)
    }
}

#[async_trait]
impl FaultInjector for PauseInjector {
    fn name(&self) -> &'static str {
        "pause"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        loop {
            let wait = sim_random_range(self.config.interval_ms.clone());
            ctx.sleep(Duration::from_millis(wait)).await?;
            if ctx.chaos_shutdown().is_cancelled() {
                // Recovery mode woke every paused process already.
                return Ok(());
            }
            let (pool, paused) = self.pool(ctx);
            if paused >= self.config.max_paused {
                assert_reachable!("pause: the budget keeps a process awake");
                continue;
            }
            if pool.is_empty() {
                assert_reachable!("pause: no live process to pause");
                continue;
            }
            let ip = pool[sim_random_range(0..pool.len())];
            let length = self.config.draw_duration();
            if paused > 0 {
                assert_reachable!("pause: two processes are paused at once");
            }
            if length >= Duration::from_secs(3) {
                assert_reachable!("pause: a pause outlasts a 3 s timeout");
            } else {
                assert_reachable!("pause: a short pause");
            }
            tracing::info!(
                %ip,
                duration_ms = u64::try_from(length.as_millis()).unwrap_or(u64::MAX),
                "pause: process paused"
            );
            let _ = ctx.pause(ip, length);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::Pause;
    use crate::sim::rng::{rng_call_count, set_sim_seed};

    #[test]
    fn swarm_costs_one_draw_and_varies() {
        set_sim_seed(3);
        let before = rng_call_count();
        let _ = Pause::new(1).swarm_for_seed();
        assert_eq!(rng_call_count() - before, 1);
        let on = (0..64_u64)
            .filter(|seed| {
                set_sim_seed(*seed);
                Pause::new(1).swarm_for_seed().is_some()
            })
            .count();
        assert!(on > 0 && on < 64, "the coin falls both ways ({on}/64 on)");
    }

    #[test]
    fn lengths_cover_short_and_long_pauses() {
        let pause = Pause::new(1);
        let lengths: Vec<Duration> = (0..256_u64)
            .map(|seed| {
                set_sim_seed(seed);
                pause.draw_duration()
            })
            .collect();
        assert!(lengths.iter().all(|length| {
            *length >= Duration::from_millis(10) && *length <= Duration::from_secs(10)
        }));
        assert!(
            lengths
                .iter()
                .any(|length| *length < Duration::from_millis(100))
        );
        assert!(
            lengths
                .iter()
                .any(|length| *length > Duration::from_secs(3))
        );
    }

    #[test]
    fn invalid_regimes_are_refused() {
        assert!(Pause::new(1).invalid(&[]).is_none());
        assert!(Pause::new(0).invalid(&[]).is_some());
        let empty = Pause {
            short_ms: 5..5,
            ..Pause::new(1)
        };
        assert!(empty.invalid(&[]).is_some());
        let unknown = Pause::new(1).victims(crate::GrayVictims::group("acceptor"));
        assert!(unknown.invalid(&["matchmaker"]).is_some());
        assert!(unknown.invalid(&["acceptor"]).is_none());
    }
}

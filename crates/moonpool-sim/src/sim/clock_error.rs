//! How wrong the clocks of a run can be: [`ClockError`].
//!
//! Two parts of the simulation make a clock wrong. The
//! [`ClockDrift`](crate::NetworkFault::ClockDrift) family lets `timer()` run
//! ahead of `now()`, as `timer()` of `FoundationDB`'s `sim2` does. The
//! [`ClockModel`](super::ClockModel) gives each machine its own rate. Both
//! are drawn per seed. A judge that compares a time of a machine with a time
//! of the world reads the two limits of its own run here, and needs no copy
//! of a constant.

use std::{ops::RangeInclusive, time::Duration};

use super::{SimWorld, clock::PPM, world::SimInner};

/// The largest error of the machine clocks of one run, from
/// [`SimContext::clock_error`](crate::SimContext::clock_error).
///
/// Each method takes one duration and gives the limits of another one. The
/// limits hold for every machine of the run, before and after the end of the
/// chaos window. They hold for a duration between two readings of **one
/// boot** of one machine, because each boot starts its clock again. Each of
/// the two readings can be a `now()` or a `timer()`. The wall clock has other
/// errors, and these limits do not cover it.
///
/// Only `timer()` drifts. When both readings are a `now()`, leave the drift
/// out for tighter limits: `ClockError { max_drift: Duration::ZERO, ..error }`.
///
/// # The time of a reading
///
/// The world time must be the time of the two readings. With the CPU model
/// ([`Chaos::Cpu`](crate::Chaos::Cpu)) a process reads its clock after the
/// work of its poll, so the reading is later than the time of the scheduler
/// by the CPU time of that poll so far. That time has no upper limit: it
/// grows with each byte that the poll sends or writes, and a gray failure
/// multiplies it. A workload, and the time of a trace event, have the time of
/// the scheduler. So a value that a process puts in
/// [`SimContext::state`](crate::SimContext::state) or in a trace event can
/// be ahead of them. Two ways are safe:
///
/// - The process reads the time of the world in the same poll, beside its own
///   clock. A workload publishes a clone of its `ctx.time()`, and a process
///   that reads this clone gets the world time of the reading.
/// - The value comes over the network. Its bytes leave after the reading, so
///   the time of the receiver is an upper limit for the time of the reading.
///
/// [`timer_ahead`](Self::timer_ahead) compares two clocks of one machine and
/// needs no world time.
///
/// # Rounding
///
/// A clock reading is a whole number of nanoseconds, rounded down. The
/// limits include this rounding: each one is the last whole nanosecond that
/// the drift and the rates allow. So a clock with no error gives
/// exact limits, `d..=d`. A caller that rounds its times more (to
/// milliseconds, for example) adds its own rounding.
///
/// ```
/// use moonpool_sim::ClockError;
/// use std::time::Duration;
///
/// let error = ClockError {
///     max_drift: Duration::from_millis(100),
///     max_rate_error_ppm: 50_000,
/// };
/// // A lease of 19 s on a slow clock, whose timer starts 100 ms ahead.
/// let longest = *error.world(Duration::from_secs(19)).end();
/// assert_eq!(longest.as_millis(), 20_100);
/// assert_eq!(error.timer_ahead(), Duration::from_millis(105));
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClockError {
    /// The most world time that `timer()` runs ahead of `now()`. Zero when
    /// the run has no clock drift.
    pub max_drift: Duration,
    /// The largest rate error of a machine clock, in parts per million: each
    /// rate is in `1 ± max_rate_error_ppm / 10⁶`. Zero when the run has no
    /// clock model.
    pub max_rate_error_ppm: u32,
}

impl ClockError {
    /// The world time that can pass while the clock of a machine measures
    /// `measured`.
    ///
    /// The shortest time is the one of the fastest clock, and the longest
    /// the one of the slowest clock, each with the whole drift against it.
    /// This is about readings: a task that sleeps can wake later than its
    /// clock says. The world time is the one of the readings (see
    /// [the time of a reading](Self#the-time-of-a-reading)).
    #[must_use]
    pub fn world(&self, measured: Duration) -> RangeInclusive<Duration> {
        let (slow, fast) = self.rates();
        let drift = self.max_drift.as_nanos();
        let measured = measured.as_nanos();
        // Two readings that are rounded down are less than 1 ns away from
        // the time between them, so each limit is strict.
        let shortest = measured.checked_sub(1).map_or(0, |d| d * PPM / fast + 1);
        let longest = match slow {
            0 => u128::MAX,
            slow => ((measured + 1) * PPM).div_ceil(slow) - 1,
        };
        duration(shortest.saturating_sub(drift))..=duration(longest.saturating_add(drift))
    }

    /// What the clock of a machine can measure while `world` passes in the
    /// world between the two readings (see
    /// [the time of a reading](Self#the-time-of-a-reading)): the other
    /// direction of [`world`](Self::world).
    ///
    /// Two machines that measure the same `world` differ by at most the
    /// length of this range.
    #[must_use]
    pub fn measured(&self, world: Duration) -> RangeInclusive<Duration> {
        let (slow, fast) = self.rates();
        let drift = self.max_drift.as_nanos();
        let world = world.as_nanos();
        let shortest = world.saturating_sub(drift) * slow / PPM;
        let longest = ((world + drift) * fast).div_ceil(PPM);
        duration(shortest)..=duration(longest)
    }

    /// The most that the `timer()` of a machine runs ahead of the `now()` of
    /// the **same** machine, in the time of that machine: the drift, at the
    /// rate of the fastest clock.
    ///
    /// It is also the most by which a duration measured with one of the two
    /// differs from the same duration, between the same two moments, measured
    /// with the other.
    #[must_use]
    pub fn timer_ahead(&self) -> Duration {
        let (_, fast) = self.rates();
        duration((self.max_drift.as_nanos() * fast).div_ceil(PPM))
    }

    /// The slowest and the fastest rate, in millionths of the world's rate.
    fn rates(&self) -> (u128, u128) {
        let error = u128::from(self.max_rate_error_ppm);
        (PPM.saturating_sub(error), PPM + error)
    }
}

/// `nanos` as a duration, or the longest duration when it does not fit.
fn duration(nanos: u128) -> Duration {
    let second = Duration::from_secs(1).as_nanos();
    match (u64::try_from(nanos / second), u32::try_from(nanos % second)) {
        (Ok(seconds), Ok(rest)) => Duration::new(seconds, rest),
        _ => Duration::MAX,
    }
}

impl SimInner {
    /// The drift of `timer()` that the network configuration allows from now
    /// on.
    fn configured_drift(&self) -> Duration {
        let chaos = &self.network.config().chaos;
        if chaos.clock_drift_enabled {
            chaos.clock_drift_max
        } else {
            Duration::ZERO
        }
    }

    /// Keep the drift that the network configuration allows, just before the
    /// configuration changes: the timer stays ahead by what it gained.
    pub(crate) fn keep_clock_drift(&mut self) {
        self.past_drift = self.past_drift.max(self.configured_drift());
    }
}

impl SimWorld {
    /// The largest error of the machine clocks of this world (see
    /// [`ClockError`]).
    ///
    /// Recovery mode stops the drift, but the timer stays ahead by what it
    /// gained, so the error of the run stays the same. The rate is the one of
    /// the model now: a [`set_clock_model`](Self::set_clock_model) after the
    /// first boot is outside its contract, and the processes that run keep
    /// the rate of their boot.
    #[must_use]
    pub fn clock_error(&self) -> ClockError {
        let inner = self.inner.read();
        ClockError {
            max_drift: inner.past_drift.max(inner.configured_drift()),
            max_rate_error_ppm: inner
                .clocks
                .model()
                .map_or(0, |model| model.max_rate_error_ppm),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NetworkConfiguration, ProcessClock};

    const MS: Duration = Duration::from_millis(1);
    const NS: Duration = Duration::from_nanos(1);

    fn error(drift_ms: u64, max_rate_error_ppm: u32) -> ClockError {
        ClockError {
            max_drift: Duration::from_millis(drift_ms),
            max_rate_error_ppm,
        }
    }

    #[test]
    fn a_run_with_no_error_gives_exact_limits() {
        for d in [Duration::ZERO, NS, 7 * MS, Duration::from_hours(1)] {
            assert_eq!(error(0, 0).world(d), d..=d);
            assert_eq!(error(0, 0).measured(d), d..=d);
        }
        assert_eq!(error(0, 0).timer_ahead(), Duration::ZERO);
    }

    #[test]
    fn the_drift_widens_both_sides() {
        let drift = error(100, 0);
        assert_eq!(drift.world(500 * MS), 400 * MS..=600 * MS);
        assert_eq!(drift.measured(500 * MS), 400 * MS..=600 * MS);
        assert_eq!(drift.world(50 * MS), Duration::ZERO..=150 * MS);
        assert_eq!(drift.timer_ahead(), 100 * MS);
    }

    #[test]
    fn the_rate_scales_both_sides() {
        let rate = error(0, 50_000);
        // 21 s on a clock that is 5 % fast, 19 s on one that is 5 % slow. A
        // reading is rounded down, so the limits are 1 ns wider.
        assert_eq!(*rate.world(21_000 * MS).start(), 20_000 * MS);
        assert_eq!(*rate.world(19_000 * MS).end(), 20_000 * MS + NS);
        assert_eq!(rate.measured(20_000 * MS), 19_000 * MS..=21_000 * MS);
        assert_eq!(rate.timer_ahead(), Duration::ZERO);
    }

    #[test]
    fn a_fast_clock_makes_the_drift_longer() {
        let both = error(100, 50_000);
        assert_eq!(*both.world(21_000 * MS).start(), 19_900 * MS);
        assert_eq!(*both.world(19_000 * MS).end(), 20_100 * MS + NS);
        assert_eq!(both.measured(20_000 * MS), 18_905 * MS..=21_105 * MS);
        assert_eq!(both.timer_ahead(), 105 * MS);
    }

    #[test]
    fn a_clock_read_only_with_now_has_no_drift() {
        let error = ClockError {
            max_drift: Duration::ZERO,
            ..error(149, 0)
        };
        assert_eq!(error.world(1_000 * MS), 1_000 * MS..=1_000 * MS);
        assert_eq!(error.measured(1_000 * MS), 1_000 * MS..=1_000 * MS);
    }

    /// A caller can use a very long duration for "no deadline".
    #[test]
    fn a_very_long_duration_stays_inside_its_limits() {
        for d in [Duration::from_hours(600 * 8_766), Duration::MAX] {
            assert_eq!(error(0, 0).world(d), d..=d);
            assert_eq!(error(0, 0).measured(d), d..=d);
            assert!(error(100, 50_000).world(d).contains(&d));
            assert!(error(100, 50_000).measured(d).contains(&d));
        }
    }

    #[test]
    fn a_rate_that_can_stand_still_has_no_longest_time() {
        assert_eq!(*error(0, 1_000_000).world(MS).end(), Duration::MAX);
        assert_eq!(*error(0, 1_000_000).measured(MS).start(), Duration::ZERO);
    }

    /// Every pair of readings of small clocks, at the nanosecond: the limits
    /// hold, and each one is reached, so no limit is wider than it must be.
    #[test]
    fn the_limits_are_the_last_nanosecond() {
        let error = ClockError {
            max_drift: 3 * NS,
            max_rate_error_ppm: 250_000,
        };
        let ns = |n: u64| Duration::from_nanos(n);
        let nanos = |d: Duration| usize::try_from(d.as_nanos()).expect("small");
        // For each measured duration the world durations that were seen, and
        // the other way.
        let mut of_measured = vec![(Duration::MAX, Duration::ZERO); 64];
        let mut of_worlds = vec![(Duration::MAX, Duration::ZERO); 64];
        for rate_error_ppm in [-250_000, 250_000] {
            let clock = ProcessClock {
                boot_at: Duration::ZERO,
                epoch: ns(5),
                rate_error_ppm,
            };
            for (from, passed) in (0..8).flat_map(|from| (0..40).map(move |w| (from, w))) {
                for (first, last) in (0..=3).flat_map(|a| (0..=3).map(move |b| (a, b))) {
                    let start = clock.local(ns(from + first));
                    let end = clock.local(ns(from + passed + last));
                    // A timer never goes back.
                    let Some(measured) = end.checked_sub(start) else {
                        continue;
                    };
                    let world = ns(passed);
                    assert!(error.world(measured).contains(&world));
                    assert!(error.measured(world).contains(&measured));
                    let seen = &mut of_measured[nanos(measured)];
                    *seen = (seen.0.min(world), seen.1.max(world));
                    let seen = &mut of_worlds[nanos(world)];
                    *seen = (seen.0.min(measured), seen.1.max(measured));
                }
            }
        }
        for (n, seen) in (0..).zip(&of_measured[..20]) {
            assert_eq!(error.world(ns(n)), seen.0..=seen.1, "measured {n} ns");
        }
        for (n, seen) in (0..).zip(&of_worlds[..40]) {
            assert_eq!(error.measured(ns(n)), seen.0..=seen.1, "world {n} ns");
        }
    }

    #[test]
    fn the_error_of_a_world_keeps_a_drift_that_recovery_stopped() {
        let mut config = NetworkConfiguration::fast_local();
        assert!(!config.chaos.clock_drift_enabled);
        let sim = SimWorld::new_with_network_config_and_seed(config.clone(), 1);
        assert_eq!(sim.clock_error(), ClockError::default());

        config.chaos.clock_drift_enabled = true;
        config.chaos.clock_drift_max = 70 * MS;
        let mut sim = SimWorld::new_with_network_config_and_seed(config, 1);
        sim.set_clock_model(Some(crate::ClockModel::new(MS, 20_000, 1)));
        assert_eq!(sim.clock_error(), error(70, 20_000));
        sim.enter_recovery_mode();
        assert_eq!(sim.clock_error(), error(70, 20_000));
        sim.set_network_config(NetworkConfiguration::fast_local());
        assert_eq!(sim.clock_error(), error(70, 20_000));
    }
}

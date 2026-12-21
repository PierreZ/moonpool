//! Simulation time provider implementation.

use std::{net::IpAddr, time::Duration};

use moonpool_core::{TimeError, TimeProvider};

use crate::sim::WeakSimWorld;

/// Simulation time provider that integrates with `SimWorld`.
///
/// A provider made with [`for_ip`](Self::for_ip) reads the clock of the
/// process at that address when the world has a
/// [`ClockModel`](crate::ClockModel): `now()` and `timer()` are process
/// time, and each sleep and timeout lasts its duration in process time. Else
/// it reads world time.
#[derive(Debug, Clone)]
pub struct SimTimeProvider {
    sim: WeakSimWorld,
    ip: Option<IpAddr>,
}

impl SimTimeProvider {
    /// Create a new simulation time provider.
    #[must_use]
    pub fn new(sim: WeakSimWorld) -> Self {
        Self { sim, ip: None }
    }

    /// Create a time provider for the process at `ip`: it reads the
    /// process's own clock while one exists (see
    /// [`SimWorld::process_clock`](crate::SimWorld::process_clock)).
    #[must_use]
    pub fn for_ip(sim: WeakSimWorld, ip: IpAddr) -> Self {
        Self { sim, ip: Some(ip) }
    }

    fn clock(&self) -> Option<crate::ProcessClock> {
        self.sim.process_clock(self.ip?)
    }

    /// The world duration of `duration` of this provider's time.
    fn world_duration(&self, duration: Duration) -> Duration {
        self.clock()
            .map_or(duration, |clock| clock.world_duration(duration))
    }

    /// This provider's reading of world time `world`.
    fn local(&self, world: Duration) -> Duration {
        self.clock().map_or(world, |clock| clock.local(world))
    }
}

impl TimeProvider for SimTimeProvider {
    async fn sleep(&self, duration: Duration) -> Result<(), TimeError> {
        let sleep_future = self
            .sim
            .sleep(self.world_duration(duration))
            .map_err(|_| TimeError::Shutdown)?;
        sleep_future.await.map_err(|_| TimeError::Shutdown)
    }

    fn now(&self) -> Duration {
        // Return exact simulation time (equivalent to FDB's now())
        self.local(self.sim.now().unwrap_or(Duration::ZERO))
    }

    fn timer(&self) -> Duration {
        // Return drifted timer time (equivalent to FDB's timer())
        // Can be up to clock_drift_max ahead of now()
        self.local(self.sim.timer().unwrap_or(Duration::ZERO))
    }

    fn wall_clock(&self) -> Duration {
        // The machine's wall clock, not the boot's: no epoch, no rate.
        self.sim.wall_clock(self.ip)
    }

    async fn timeout<F, T>(&self, duration: Duration, future: F) -> Result<T, TimeError>
    where
        F: std::future::Future<Output = T> + Send,
        T: Send,
    {
        let sleep_future = self
            .sim
            .sleep(self.world_duration(duration))
            .map_err(|_| TimeError::Shutdown)?;

        // Race the future against the timeout. Both become ready via distinct
        // simulation events, so the event queue's deterministic ordering (not
        // branch order) decides the winner; `biased;` makes that explicit and
        // keeps the select free of any offset draw.
        moonpool_core::select! {
            biased;
            result = future => Ok(result),
            sleep_result = sleep_future => match sleep_result {
                Ok(()) => Err(TimeError::Elapsed),
                Err(_) => Err(TimeError::Shutdown),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::SimWorld;

    #[test]
    fn test_sim_time_provider_basic() {
        // Simulated providers run on the moonpool executor, never on tokio.
        crate::executor::Executor::new(0).block_on(sim_time_provider_basic());
    }

    async fn sim_time_provider_basic() {
        let sim = SimWorld::new();
        let time_provider = SimTimeProvider::new(sim.downgrade());

        // Test now - should return simulation time (starts at zero)
        let now = time_provider.now();
        assert_eq!(now, Duration::ZERO);

        // Test timer - should be >= now
        let timer = time_provider.timer();
        assert!(timer >= now);

        // Test timeout - quick completion (no simulation advancement needed)
        let result = time_provider
            .timeout(Duration::from_millis(100), async { 42 })
            .await;
        assert_eq!(result, Ok(42));
        assert_eq!(sim.pending_event_count(), 0);
        assert_eq!(sim.current_time(), Duration::ZERO);
    }

    #[test]
    fn test_sim_time_provider_with_simulation() {
        let sim = SimWorld::new();
        let time_provider = SimTimeProvider::new(sim.downgrade());

        // Test now - should return simulation time (starts at zero)
        let now = time_provider.now();
        assert_eq!(now, Duration::ZERO);

        // Test timer - should be >= now but <= now + clock_drift_max
        let timer = time_provider.timer();
        assert!(timer >= now);
        // Default clock_drift_max is 100ms
        assert!(timer <= now + Duration::from_millis(100));
    }

    #[test]
    fn test_clock_drift_bounds() {
        let sim = SimWorld::new();
        let time_provider = SimTimeProvider::new(sim.downgrade());

        // Call timer multiple times to exercise drift logic
        for _ in 0..100 {
            let now = time_provider.now();
            let timer = time_provider.timer();

            // timer should always be >= now
            assert!(timer >= now, "timer ({timer:?}) < now ({now:?})");

            // timer should not exceed now + clock_drift_max (100ms default)
            assert!(
                timer <= now + Duration::from_millis(100),
                "timer ({:?}) > now + 100ms ({:?})",
                timer,
                now + Duration::from_millis(100)
            );
        }
    }
}

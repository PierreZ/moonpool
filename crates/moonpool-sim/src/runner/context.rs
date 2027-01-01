//! The simulation context handed to processes and workloads.
//!
//! [`SimContext`] is the single entry point from inside the simulation to
//! its infrastructure: the providers, the topology, the shared state, the
//! shutdown signal, the observability timeline, per-node metrics, and a
//! process's own crash.
//!
//! # Usage
//!
//! ```rust
//! use moonpool_sim::{NetworkProvider, SimContext, SimulationResult};
//!
//! async fn client(ctx: &SimContext) -> SimulationResult<()> {
//!     // Process IPs come from the topology; groups are named after their
//!     // process type.
//!     let Some(server) = ctx.topology().ips_in_group("server").first().cloned() else {
//!         return Ok(());
//!     };
//!     let _stream = ctx.network().connect(&server).await?;
//!     // Tell the other actors of this run what happened.
//!     ctx.state().publish("connected", true);
//!     Ok(())
//! }
//! ```

use std::net::IpAddr;
use std::sync::Arc;

use moonpool_core::metrics::MetricsSource;

use crate::chaos::state_handle::StateHandle;
use crate::observability::SimulationLayerHandle;
use crate::providers::{SimProviders, SimTaskProvider};
use crate::sim::WeakSimWorld;

use moonpool_core::Providers;

use super::app_metrics::MetricsHandle;
use super::deployment::Deployment;
use super::topology::WorkloadTopology;

/// A providers bundle the runner can hand to processes and workloads.
///
/// Any `Clone + Send + Sync + 'static` type qualifies: the bundle need not
/// implement [`Providers`], so it may carry provider traits of its own.
pub trait ProviderBundle: Clone + Send + Sync + 'static {}

impl<T: Clone + Send + Sync + 'static> ProviderBundle for T {}

/// Builds the providers bundle of one process boot or one workload (see
/// [`SimulationBuilder::with_providers`](crate::SimulationBuilder::with_providers)).
pub type ProviderFactory<P> = dyn Fn(&ProviderEnv) -> P;

/// What the runner hands a [`ProviderFactory`] to build one actor's bundle.
///
/// A bundle must stay driven by the simulation to keep the run
/// deterministic and the faults effective: build its network, storage and
/// time on top of the simulated providers for [`world`](Self::world) and
/// [`ip`](Self::ip), and spawn through [`task`](Self::task), which a
/// process kill cancels.
#[derive(Clone)]
pub struct ProviderEnv {
    world: WeakSimWorld,
    ip: IpAddr,
    task: SimTaskProvider,
}

impl ProviderEnv {
    /// An environment for the actor at `ip`, with an unscoped task provider.
    ///
    /// The runner builds its own; call this only to drive a
    /// [`SimWorld`](crate::SimWorld) by hand.
    #[must_use]
    pub fn new(world: WeakSimWorld, ip: IpAddr) -> Self {
        Self {
            world,
            ip,
            task: SimTaskProvider::default(),
        }
    }

    /// Replace the task provider (the runner's scoped, panic-reporting one).
    pub(crate) fn with_task(mut self, task: SimTaskProvider) -> Self {
        self.task = task;
        self
    }

    /// A weak handle on the simulation.
    #[must_use]
    pub fn world(&self) -> &WeakSimWorld {
        &self.world
    }

    /// The actor's IP.
    #[must_use]
    pub fn ip(&self) -> IpAddr {
        self.ip
    }

    /// The actor's task provider. It reports the panics of the tasks it
    /// spawns, which fail the seed. A process's is also bound to its boot
    /// scope, so a kill or a reboot cancels its tasks; a workload is never
    /// killed.
    #[must_use]
    pub fn task(&self) -> &SimTaskProvider {
        &self.task
    }
}

/// Simulation context provided to processes and workloads.
///
/// Generic over its providers bundle `P`, [`SimProviders`] unless the
/// builder was made with
/// [`with_providers`](crate::SimulationBuilder::with_providers). For code
/// generic over `P: Providers`, pass `ctx.providers()`: that is how shipped
/// code, written against the provider traits, runs in simulation.
///
/// A process gets a fresh context on every boot, with fresh providers. A
/// workload keeps one context for the whole iteration. A clone shares every
/// handle, so a workload can hand its context to a task it spawns (a client
/// program that runs on from `run()` into `check()` under
/// [`chaos_until_run_ends`](crate::SimulationBuilder::chaos_until_run_ends)).
#[derive(Clone)]
pub struct SimContext<P: ProviderBundle = SimProviders> {
    providers: P,
    env: ProviderEnv,
    topology: WorkloadTopology,
    state: StateHandle,
    obs: SimulationLayerHandle,
    metrics: MetricsHandle,
    deployment: Deployment<P>,
}

impl<P: ProviderBundle> SimContext<P> {
    /// Create a new simulation context, `providers` built from `env`.
    ///
    /// The runner builds one per process boot and per workload; call this
    /// only to drive a [`SimWorld`](crate::SimWorld) by hand.
    #[must_use]
    pub fn new(
        providers: P,
        env: ProviderEnv,
        topology: WorkloadTopology,
        state: StateHandle,
        obs: SimulationLayerHandle,
        metrics: MetricsHandle,
    ) -> Self {
        Self {
            providers,
            env,
            topology,
            state,
            obs,
            metrics,
            deployment: Deployment::detached(),
        }
    }

    /// Attach the run's deployment handle.
    pub(crate) fn with_deployment(mut self, deployment: Deployment<P>) -> Self {
        self.deployment = deployment;
        self
    }

    /// The handle a workload changes the deployment with: spawn a process,
    /// start a group, retire a process (see [`Deployment`]).
    ///
    /// A process gets a handle too, but its calls refuse: only a client
    /// changes the deployment. A hand-built context's handle is detached and
    /// refuses as well.
    #[must_use]
    pub fn deployment(&self) -> &Deployment<P> {
        &self.deployment
    }

    /// Get the full providers bundle for passing to generic code.
    ///
    /// Code that takes `P: Providers` (the same type parameter production
    /// fills with `TokioProviders`) gets this bundle in simulation.
    #[must_use]
    pub fn providers(&self) -> &P {
        &self.providers
    }

    /// Get the runner's task provider, which spawns on the deterministic
    /// executor: [`ProviderEnv::task`] of this actor.
    ///
    /// A custom bundle has a task provider of its own only if its factory
    /// gave it this one (as [`SimProviders::from_env`] does); otherwise a
    /// panic in a task the bundle spawns does not fail the seed.
    ///
    /// Tasks a process spawns belong to that process: a reboot aborts them,
    /// and the CPU gate charges their polls to its core.
    #[must_use]
    pub fn task(&self) -> &SimTaskProvider {
        self.env.task()
    }

    /// Run `body`, a future that need not be `Send`, as a local task of
    /// this process or workload, and return its answer.
    ///
    /// [`Process::run`](crate::Process::run) and
    /// [`Workload::run`](crate::Workload::run) return `Send` futures. Code
    /// written for a thread-per-core runtime (the local provider traits)
    /// holds `!Send` values across its awaits, so it cannot run inside them
    /// directly. This runs it on the same deterministic executor and waits
    /// for its answer over a channel. `body` gets its own clone of the
    /// context, because a task outlives any borrow.
    ///
    /// The task belongs to the caller's boot scope: a crash or a reboot
    /// ends it with the process. When the task ends without an answer (it
    /// was aborted), the returned future never completes: the runner is
    /// about to drop it.
    ///
    /// ```no_run
    /// # use moonpool_sim::{SimContext, SimulationResult};
    /// # async fn local_node(_ctx: &SimContext) -> SimulationResult<()> { Ok(()) }
    /// # struct Node;
    /// # impl Node {
    /// async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
    ///     ctx.run_local("node", |ctx| async move { local_node(&ctx).await }).await
    /// }
    /// # }
    /// ```
    pub async fn run_local<T, F>(&self, name: &str, body: impl FnOnce(SimContext<P>) -> F) -> T
    where
        T: Send + 'static,
        F: std::future::Future<Output = T> + 'static,
    {
        use moonpool_core::LocalTaskProvider;

        let (answer, answered) = futures::channel::oneshot::channel();
        let future = body(self.clone());
        let task = LocalTaskProvider::spawn_local_task(self.task(), name, async move {
            // The caller is gone only when its process is: nothing to tell.
            let _ = answer.send(future.await);
        });
        // The body dies with its caller: a kill aborts the root and drops
        // this future, and the guard drops the body at that moment, as if
        // it ran in the root itself (its scope alone would drop it only at
        // its next poll).
        let _guard = AbortOnDrop(task);
        match answered.await {
            Ok(answer) => answer,
            Err(_) => std::future::pending().await,
        }
    }

    /// The cumulative counters of the simulated disk of the process at `ip`
    /// now, the simulator's ground truth (see
    /// [`SimWorld::disk_counters`](crate::SimWorld::disk_counters)). `None`
    /// once the simulation is gone.
    #[must_use]
    pub fn disk_counters(&self, ip: std::net::IpAddr) -> Option<moonpool_core::DiskCounters> {
        let world = self.env.world().upgrade().ok()?;
        Some(world.disk_counters(ip))
    }

    /// The last system samples the process at `ip` was handed, oldest first
    /// (see [`SimWorld::system_samples`](crate::SimWorld::system_samples)).
    #[must_use]
    pub fn system_samples(&self, ip: std::net::IpAddr) -> Vec<moonpool_core::SystemSample> {
        self.env
            .world()
            .upgrade()
            .map_or_default(|world| world.system_samples(ip))
    }

    /// How slow the process at `ip` is now: its gray-failure factors (see
    /// [`SimWorld::slowness`](crate::SimWorld::slowness)). Healthy once the
    /// simulation is gone.
    #[must_use]
    pub fn slowness(&self, ip: std::net::IpAddr) -> crate::Slowness {
        self.env
            .world()
            .upgrade()
            .map_or(crate::Slowness::HEALTHY, |world| world.slowness(ip))
    }

    /// The largest error of the machine clocks of this run, as its seed drew
    /// it: a judge turns a time that a process measured into limits of world
    /// time, and back (see [`ClockError`](crate::ClockError)). `None` once
    /// the simulation is gone.
    ///
    /// It is the same value from the setup of the workloads to the end of the
    /// run. An invariant has no context: a workload gives it the value.
    #[must_use]
    pub fn clock_error(&self) -> Option<crate::ClockError> {
        Some(self.env.world().upgrade().ok()?.clock_error())
    }

    /// Show `tap` every delivery of stream bytes for the rest of this
    /// iteration (see [`NetworkTap`](crate::NetworkTap)). An oracle uses it
    /// to learn from the network, not from the code under test, what
    /// crossed it. Does nothing once the simulation is gone.
    pub fn tap_network(&self, tap: crate::NetworkTap) {
        if let Ok(world) = self.env.world().upgrade() {
            world.tap_network(tap);
        }
    }

    /// Get this actor's IP address: `10.0.{group}.{n}` for a process,
    /// `10.0.0.{n}` for a workload.
    #[must_use]
    pub fn my_ip(&self) -> &str {
        &self.topology.my_ip
    }

    /// Get this actor's client ID.
    ///
    /// For a workload: sequential from 0 among the instances of its builder
    /// entry (FDB-style); a single `.workload(instance)` is always client 0.
    /// For a process: its rank within its own process group now, read live
    /// (a spawned process takes the next rank; a retire moves the ranks
    /// above it down).
    #[must_use]
    pub fn client_id(&self) -> usize {
        self.topology.client_id()
    }

    /// Get the total number of instances sharing this actor's entry.
    ///
    /// For single `.workload()` entries this is 1.
    /// For `.workloads(count, factory)` entries this is the resolved count.
    /// For a process, it is the size of its process group now.
    #[must_use]
    pub fn client_count(&self) -> usize {
        self.topology.client_count()
    }

    /// Find a peer workload's IP address by its [`Workload::name`](crate::Workload::name).
    ///
    /// For process IPs, use [`topology`](Self::topology) and
    /// [`WorkloadTopology::ips_in_group`].
    #[must_use]
    pub fn peer(&self, name: &str) -> Option<String> {
        self.topology.peer_by_name(name)
    }

    /// Get every peer workload as `(name, ip)` pairs.
    #[must_use]
    pub fn peers(&self) -> Vec<(String, String)> {
        self.topology
            .peer_names
            .iter()
            .zip(self.topology.peer_ips.iter())
            .map(|(name, ip)| (name.clone(), ip.clone()))
            .collect()
    }

    /// Get the shutdown cancellation token.
    ///
    /// It fires for everyone once the first workload returns from
    /// [`Workload::run`](crate::Workload::run), or when a stall guard trips.
    /// A process's token also fires at the start of a graceful reboot, and
    /// the process then has a grace period to return. Long-running loops should
    /// `select!` on `shutdown().cancelled()`.
    #[must_use]
    pub fn shutdown(&self) -> &tokio_util::sync::CancellationToken {
        &self.topology.shutdown_signal
    }

    /// Crash this process now, as a power loss would, from inside it: see
    /// [`SelfCrash::crash`], which this is a shorthand for.
    ///
    /// # Errors
    ///
    /// As [`self_crash`](Self::self_crash) and [`SelfCrash::crash`].
    pub fn crash_self(
        &self,
        kind: crate::RebootKind,
        recovery_delay: Option<std::time::Duration>,
    ) -> crate::SimulationResult<()> {
        self.self_crash()?.crash(kind, recovery_delay)
    }

    /// A handle this process can crash itself with, from code that holds no
    /// [`SimContext`]: it is `Clone + Send + Sync + 'static`, so it can ride
    /// into a driver's hooks or a spawned task.
    ///
    /// # Errors
    ///
    /// [`SimulationError::InvalidState`](crate::SimulationError::InvalidState)
    /// from a workload: only a process can crash itself.
    pub fn self_crash(&self) -> crate::SimulationResult<SelfCrash> {
        let ip: std::net::IpAddr = self.my_ip().parse().map_err(|error| {
            crate::SimulationError::InvalidState(format!("invalid IP '{}': {error}", self.my_ip()))
        })?;
        if self.topology.membership.group_for(ip).is_none() {
            return Err(crate::SimulationError::InvalidState(
                "crash_self: only a process can crash itself, not a workload".to_string(),
            ));
        }
        Ok(SelfCrash {
            sim: self.env.world().clone(),
            ip,
        })
    }

    /// Get the topology this actor sees: process IPs by group, tag and
    /// failure domain, peer workloads, and its own tags and locality.
    #[must_use]
    pub fn topology(&self) -> &WorkloadTopology {
        &self.topology
    }

    /// Get the shared state handle for this run.
    ///
    /// Processes, workloads and fault injectors share it. It is fresh for each iteration and survives process
    /// reboots.
    #[must_use]
    pub fn state(&self) -> &StateHandle {
        &self.state
    }

    /// The run's shards, read-only: every `shard!` declaration, what the
    /// fault engine did, and the copies each shard can still lose (see
    /// [`Shards`](crate::Shards)). A harness checks the
    /// [events](crate::Shards::events) against its own model.
    #[must_use]
    pub fn shards(&self) -> crate::Shards {
        crate::Shards::new(crate::runner::shard::ShardBook::of(&self.state).unwrap_or_default())
    }

    /// The environment this context's providers were built from.
    pub(crate) fn env(&self) -> &ProviderEnv {
        &self.env
    }

    /// Get a clonable handle to the observability layer.
    ///
    /// The handle implements [`crate::TraceQuery`], so workloads can read
    /// the captured timeline (e.g. in `check()`) the same way invariants do.
    /// To get events INTO the timeline, emit plain `tracing` events — e.g.
    /// `tracing::info!(term, leader = %ip, "leader_elected")` — from inside
    /// a process or workload task; the orchestrator's actor spans attribute
    /// them automatically.
    #[must_use]
    pub fn observability(&self) -> &SimulationLayerHandle {
        &self.obs
    }

    /// The faults of the current seed so far, typed: wipes and disk
    /// failures per process, its boots, whether it is down
    /// ([`FaultHistory`](crate::FaultHistory)). A judge that reads them here
    /// breaks the build when a fault is renamed, where a string filter on
    /// the timeline would count zero.
    #[must_use]
    pub fn faults(&self) -> crate::FaultHistory {
        crate::FaultHistory::of_run(self.obs.clone(), self.topology.membership().clone())
    }

    /// Get this node's application metrics source, downcast to its type.
    ///
    /// The source is the one
    /// [`metrics_factory`](super::builder::SimulationBuilder::metrics_factory)
    /// built for [`my_ip`](Self::my_ip), so each simulated node counts
    /// independently. Returns `None` when no factory was configured, or when
    /// `S` is not the type the factory produced.
    ///
    /// ```no_run
    /// # use moonpool_sim::{MetricSample, MetricsSource, SimContext};
    /// # // A stand-in for moonpool-prometheus's `PrometheusSource`.
    /// # struct PrometheusSource;
    /// # struct Counter;
    /// # impl Counter { fn inc(&self) {} }
    /// # impl PrometheusSource {
    /// #     fn counter(&self, _: &str, _: &str) -> std::io::Result<Counter> { Ok(Counter) }
    /// # }
    /// # impl MetricsSource for PrometheusSource {
    /// #     fn collect(&self) -> Vec<MetricSample> { Vec::new() }
    /// # }
    /// # fn serve(ctx: &SimContext) -> std::io::Result<()> {
    /// let metrics = ctx.metrics::<PrometheusSource>().expect("metrics configured");
    /// metrics.counter("requests_total", "Requests served")?.inc();
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// The source outlives process reboots (it is keyed by IP, not by process
    /// instance), so a metric registered on first boot is still registered
    /// after a restart — look counters up rather than re-registering them.
    #[must_use]
    pub fn metrics<S: MetricsSource>(&self) -> Option<Arc<S>> {
        self.metrics.get(self.my_ip())
    }

    /// Get the raw handle to every node's metrics sources.
    ///
    /// Workloads use this to read a *server's* counters in `check()`;
    /// [`metrics`](Self::metrics) is the usual per-node accessor.
    #[must_use]
    pub fn metrics_handle(&self) -> &MetricsHandle {
        &self.metrics
    }
}

impl<P: Providers> SimContext<P> {
    /// Get the bundle's network provider; the simulated one, bound to this
    /// actor's IP, by default.
    ///
    /// Bind with [`my_ip`](Self::my_ip) as the address; connect to an IP
    /// from the [`topology`](Self::topology).
    #[must_use]
    pub fn network(&self) -> &P::Network {
        self.providers.network()
    }

    /// Get the bundle's time provider; by default logical time that moves
    /// only when the world steps.
    ///
    /// Use it for every sleep, timeout and timestamp. Durations measured
    /// with it replay identically; wall-clock time does not.
    #[must_use]
    pub fn time(&self) -> &P::Time {
        self.providers.time()
    }

    /// Get the bundle's random provider; by default the seeded one.
    ///
    /// Every draw comes from the simulation's one random stream, so it is
    /// part of the seed's replay. Never use an OS random source in
    /// simulated code.
    #[must_use]
    pub fn random(&self) -> &P::Random {
        self.providers.random()
    }

    /// Get the bundle's storage provider; by default the simulated one,
    /// scoped to this actor's IP.
    ///
    /// Files opened through it belong to this process: its crashes resolve
    /// their unsynced writes, a wipe deletes them, and storage chaos aims at
    /// them. Files survive a process reboot; in-memory state does not.
    #[must_use]
    pub fn storage(&self) -> &P::Storage {
        self.providers.storage()
    }
}

/// A process's handle on its own crash ([`SimContext::self_crash`]).
#[derive(Debug, Clone)]
pub struct SelfCrash {
    sim: crate::sim::WeakSimWorld,
    ip: std::net::IpAddr,
}

impl SelfCrash {
    /// Crash this process now, as a power loss would.
    ///
    /// Schedules the same force kill a fault injector's
    /// [`reboot`](crate::FaultContext::reboot) or
    /// [`crash`](crate::FaultContext::crash) does, one scheduler tick from
    /// now: the process's tasks are aborted, its connections reset, and its
    /// storage goes through crash resolution, so every write not yet synced,
    /// including one whose sync is in flight, resolves by crash physics
    /// ([`RebootKind::CrashAndWipe`](crate::RebootKind::CrashAndWipe) also
    /// wipes the disk). It is how a process reaches a crash at an exact
    /// point of its own protocol (mid-append, between two syncs) without a
    /// round trip through a fault injector.
    ///
    /// With `recovery_delay` the process restarts that long after the kill;
    /// without it, it stays down until a fault injector
    /// [restarts](crate::FaultContext::restart) it. No randomness is drawn.
    /// The process counts as dead from the kill until it restarts.
    ///
    /// The fault engine records the crash and never refuses it: the code
    /// decided it. A wipe empties every copy the process holds, and a crash
    /// with no `recovery_delay` loses them until the restart.
    ///
    /// Call it, then keep awaiting the work it interrupts: the kill lands
    /// before that work's next storage completion.
    ///
    /// # Errors
    ///
    /// [`SimulationError::InvalidState`](crate::SimulationError::InvalidState)
    /// for [`RebootKind::Graceful`](crate::RebootKind::Graceful) (a process
    /// shuts itself down gracefully by returning), and
    /// [`SimulationError::SimulationShutdown`](crate::SimulationError::SimulationShutdown)
    /// once the simulation is gone.
    pub fn crash(
        &self,
        kind: crate::RebootKind,
        recovery_delay: Option<std::time::Duration>,
    ) -> crate::SimulationResult<()> {
        let cause = match kind {
            crate::RebootKind::Crash => crate::sim::ProcessKillKind::Crash,
            crate::RebootKind::KillKeepCache => crate::sim::ProcessKillKind::KillKeepCache,
            crate::RebootKind::CrashAndWipe => crate::sim::ProcessKillKind::CrashAndWipe,
            crate::RebootKind::Graceful => {
                return Err(crate::SimulationError::InvalidState(
                    "crash_self: a graceful shutdown is the process returning".to_string(),
                ));
            }
        };
        crate::assert_reachable!("crash: a process crashed itself");
        let recovery_delay_ms =
            recovery_delay.map(|delay| u64::try_from(delay.as_millis()).unwrap_or(u64::MAX));
        let sim = self.sim.upgrade()?;
        let fault = match (kind, recovery_delay) {
            (crate::RebootKind::CrashAndWipe, _) => Some(crate::engine::Fault::Wipe(self.ip)),
            (_, None) => Some(crate::engine::Fault::Stop(self.ip)),
            (crate::RebootKind::Crash, Some(_)) => Some(crate::engine::Fault::Reboot(self.ip)),
            _ => None,
        };
        if let Some(fault) = fault {
            sim.record_fault(&fault);
        }
        let generation = sim.process_generation(self.ip);
        sim.schedule_event(
            crate::sim::Event::ProcessForceKill {
                ip: self.ip,
                recovery_delay_ms,
                cause,
                generation,
            },
            std::time::Duration::from_nanos(1),
        );
        tracing::info!(ip = %self.ip, ?kind, "process crashed itself");
        Ok(())
    }
}

/// Aborts a task when dropped (see [`SimContext::run_local`]).
struct AbortOnDrop(crate::executor::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

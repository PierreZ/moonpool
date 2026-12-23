//! The moonpool deterministic executor: a single-threaded, seeded-random
//! async task scheduler purpose-built for simulation.
//!
//! # Why moonpool owns an executor
//!
//! The simulation used to run on a tokio current-thread runtime whose only
//! deterministic-scheduling lever was the unstable `RngSeed` API, forcing
//! `--cfg tokio_unstable` onto every downstream consumer (issue #151). The
//! deeper finding behind this module: tokio's current-thread scheduler is a
//! plain FIFO queue, so its seed never randomized task *scheduling* at all.
//! Owning the executor removes the unstable flag AND unlocks something tokio
//! cannot offer: task polling order that is a deterministic function of the
//! simulation seed, so the seed space explores task interleavings.
//!
//! # Why there is no reactor
//!
//! A production runtime pairs its executor with a reactor: an epoll/kqueue
//! loop that turns OS events into waker calls, plus a timer wheel. In the
//! simulation none of that exists; [`SimWorld`](crate::SimWorld)'s event
//! queue *is* the reactor. Virtual time, network delivery, storage
//! completion: every external event is a queue entry whose processing wakes
//! the parked task through its ordinary [`Waker`]. The executor therefore
//! only needs to answer one question: "of the tasks that are runnable right
//! now, which do I poll next?"
//!
//! # Scheduling: randomized AND deterministic
//!
//! Those two words are not in tension. Deterministic means "same seed, same
//! execution, bit for bit", not "one fixed schedule". The ready queue is a
//! `Vec` and the next task is chosen by `swap_remove` at a seeded-random
//! index (madsim uses the same distribution). The index is a draw on the
//! simulation's one random stream ([`sim_random_range`]), the same stream
//! every process, workload and fault injector draws from: scheduling is
//! counted like any other decision, so a fork-explorer recipe (`count@seed`)
//! replays the task order along with everything else.
//!
//! The payoff: when one simulation event wakes two tasks, FIFO would run
//! them in registration order on every seed forever, structurally hiding
//! any race between them. Here, which task runs first is a per-seed choice:
//! each seed replays exactly, and the *population* of seeds covers both
//! orders. Ordering bugs live exactly there.
//!
//! # The driver contract: `block_on` + `until_stalled`
//!
//! [`Executor::block_on`](crate::executor::Executor::block_on) pins the main future (the simulation orchestrator)
//! on the stack. It is not in the ready queue and is never scheduled
//! randomly; it is the *driver*, alternating with the task pool:
//!
//! ```text
//! loop {
//!     poll driver ─ Ready? ──────────────► return
//!     run_until_stalled()   // poll ready tasks in seeded-random order
//!                           // until no task is runnable
//!     (driver not woken AND queue empty) ─► panic: genuine deadlock
//! }
//! ```
//!
//! The orchestrator's step loops await [`until_stalled()`](crate::executor::until_stalled) between
//! `sim.step()` calls. Because the driver is only re-polled after a full
//! drain, resuming from `until_stalled().await` guarantees every task that
//! was runnable has been polled to `Pending` or completion. This is strictly
//! stronger than the contract the old tokio version relied on (`yield_now`
//! re-queuing the driver at the back of a FIFO), and it stays correct under
//! randomized scheduling, where "back of the queue" does not exist.
//!
//! Inside a task, use [`yield_now()`](crate::executor::yield_now): it reschedules the task at a seeded
//! random position. `until_stalled()` is driver-only (debug-asserted): if a
//! task awaited it, the drain-until-empty semantics would deadlock against
//! itself.
//!
//! # Task lifecycle, panics, and kill-on-drop
//!
//! Spawning goes through [`async_task`]: each task splits into a `Runnable`
//! (scheduled into the ready queue by its waker) and a
//! [`JoinHandle`] wrapping the `FallibleTask` (awaitable output). Three
//! contracts mirror tokio because the orchestrator depends on them:
//!
//! - **Detach on drop**: dropping a `JoinHandle` lets the task keep running.
//! - **Abort**: [`JoinHandle::abort`](crate::executor::JoinHandle::abort) cancels the task; awaiting the handle
//!   then yields `Err(JoinError::Cancelled)`.
//! - **Panic isolation**: every spawned future is wrapped in
//!   `catch_unwind`, so a panicking task never unwinds into the executor's
//!   run loop; its handle yields `Err(JoinError::Panicked)` and sibling
//!   tasks are unaffected.
//!
//! Dropping the executor kills every remaining task, replicating the
//! "dropping the per-iteration tokio runtime kills leaked tasks" contract
//! that isolates simulation iterations. The mechanism (borrowed from
//! async-executor): an ordered registry keeps one waker per live task; `Drop`
//! wakes them in task-id order, which schedules every parked task into the
//! ready queue, then pops and drops `Runnable`s until the queue is empty.
//! Stable cancellation order matters because future destructors may wake or
//! spawn other tasks. Dropping a
//! `Runnable` cancels its task and drops the future, and if that drop wakes
//! further tasks they land in the queue and are consumed by the same loop.
//!
//! # Fork safety
//!
//! The explorer only forks between complete simulation timelines, when no
//! executor exists and no task is being polled. Forked workers are nevertheless
//! opt-in: a host process with unrelated threads may leave library locks held
//! in the child. The default explorer configuration therefore runs in-process;
//! enable workers only in a standalone, single-threaded simulation binary.
//!
//! [`moonpool-explorer`]: https://docs.rs/moonpool-explorer

mod join;

pub use join::{JoinHandle, YieldNow, until_stalled, yield_now};

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll, Wake, Waker};

use crate::sim::rng::sim_random_range;
use futures::FutureExt;
use parking_lot::Mutex;

/// Ceiling on polls within one `run_until_stalled` drain (all builds).
///
/// A task that unconditionally re-wakes itself forever (a busy `yield_now`
/// loop with no exit, or a select over a source it synchronously re-readies,
/// which tokio's cooperative budget used to interrupt) would make
/// drain-until-empty spin endlessly and starve the driver, so `sim.step()`
/// and every deadlock detector become unreachable. Panicking with the task's
/// name and the seed beats hanging, and one counter increment per poll is
/// noise next to the poll itself, so the bound is unconditional rather than
/// debug-only: release CI is exactly where a silent hang hurts most.
const DRAIN_POLL_BOUND: u64 = 1_000_000;

/// Ceiling on the polls of one task between two outside world events.
///
/// Under the CPU model a self-wake is not a drain-local spin: each poll
/// costs simulated time and the wake comes back as a `CpuWake` event, so
/// [`DRAIN_POLL_BOUND`] never trips. The world counts the events that come
/// from outside the CPU model ([`note_world_event`]); a task polled this many
/// times with none between them busy-yields in both modes, and fails the
/// same way.
const TASK_POLL_BOUND: u64 = 1_000_000;

thread_local! {
    /// Outside world events processed on this thread (see
    /// [`TASK_POLL_BOUND`]).
    static WORLD_EPOCH: Cell<u64> = const { Cell::new(0) };
}

/// Count one world event that does not come from the CPU model (a timer, a
/// network or storage completion, a process event).
pub(crate) fn note_world_event() {
    WORLD_EPOCH.with(|epoch| epoch.set(epoch.get().wrapping_add(1)));
}

/// Per-task metadata attached through `async_task::Builder::metadata`.
///
/// The `id` keys the kill-on-drop waker registry; the `name` makes the
/// per-poll trace events readable when debugging a seed.
#[derive(Debug)]
pub(crate) struct TaskMeta {
    /// Registry key, unique per spawn within one executor.
    pub(crate) id: u64,
    /// Human-readable task name (from `spawn`'s `name` argument).
    pub(crate) name: Arc<str>,
    /// The simulated process this task belongs to: set on a process's root
    /// task, inherited by every task spawned while one of its tasks polls.
    /// `None` for the driver's, the workloads' and the injectors' tasks.
    pub(crate) owner: Option<std::net::IpAddr>,
    /// The boot of the owner this task belongs to. A kill ends the boot
    /// ([`end_boot`]); a runnable of an ended boot is dropped before its
    /// next poll, so a task spawned with the bare [`spawn`] dies with its
    /// process too.
    pub(crate) boot: u64,
}

/// A schedulable task holding our metadata.
pub(crate) type ExecRunnable = async_task::Runnable<TaskMeta>;

thread_local! {
    /// The executor currently driving this thread (installed by `block_on`).
    static CURRENT: RefCell<Option<Handle>> = const { RefCell::new(None) };

    /// True while a task is being polled by `run_until_stalled` (as opposed
    /// to the driver). Guards the driver-only `until_stalled()` primitive.
    static IN_TASK: Cell<bool> = const { Cell::new(false) };

    /// The owner of the task being polled, if any (see [`TaskMeta::owner`]).
    static CURRENT_OWNER: Cell<Option<std::net::IpAddr>> = const { Cell::new(None) };
}

/// The simulated process whose task is being polled right now, if any.
///
/// It is how a hint from code under test
/// ([`moonpool_buggify::hint!`]) finds the process to reboot without
/// being handed one.
pub(crate) fn current_owner() -> Option<std::net::IpAddr> {
    CURRENT_OWNER.with(Cell::get)
}

/// Report whether the current code is running inside a task poll (true) or
/// in the driver (false).
pub(crate) fn in_task() -> bool {
    IN_TASK.with(Cell::get)
}

/// State shared between the executor, its spawn handles, and task wakers.
struct Shared {
    /// The ready queue. `Vec` (not `VecDeque`) because the next task is
    /// chosen by seeded `swap_remove`, not FIFO order.
    queue: Mutex<Vec<ExecRunnable>>,
    /// One waker per live (spawned, not yet completed/cancelled) task,
    /// keyed by `TaskMeta::id`; ordered for deterministic kill-on-drop.
    wakers: Mutex<BTreeMap<u64, Waker>>,
    /// How many live tasks each process owner has (none: no entry).
    owned: Mutex<BTreeMap<std::net::IpAddr, usize>>,
    /// Next task id.
    next_id: AtomicU64,
    /// The OS thread that runs the executor. A wake from another thread
    /// would race the seeded queue and break replay, so it panics.
    thread: std::thread::ThreadId,
    /// The current boot of each process owner (see [`TaskMeta::boot`]).
    boots: Mutex<BTreeMap<std::net::IpAddr, u64>>,
}

impl Shared {
    fn boot_of(&self, ip: std::net::IpAddr) -> u64 {
        self.boots.lock().get(&ip).copied().unwrap_or(0)
    }
}

/// Removes a task's waker from the registry when its future is dropped
/// (completion, cancellation, or executor drop).
struct Unregister {
    id: u64,
    owner: Option<std::net::IpAddr>,
    shared: Arc<Shared>,
}

impl Drop for Unregister {
    fn drop(&mut self) {
        self.shared.wakers.lock().remove(&self.id);
        if let Some(owner) = self.owner {
            let mut owned = self.shared.owned.lock();
            if let Some(tasks) = owned.get_mut(&owner) {
                *tasks -= 1;
                if *tasks == 0 {
                    owned.remove(&owner);
                }
            }
        }
    }
}

/// Wakes the driver by setting a flag `block_on` checks between drains.
struct DriverWaker {
    woken: AtomicBool,
}

impl Wake for DriverWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        // Release pairs with the Acquire load in block_on's stall check, so a
        // wake fired just before the check is never missed on ordering
        // grounds. Wakes are expected from this thread only (the executor is
        // single-threaded); see the stall panic message for the contract.
        self.woken.store(true, Ordering::Release);
    }
}

/// Spawning access to a live executor (cloneable, thread-local installed).
#[derive(Clone)]
struct Handle {
    shared: Arc<Shared>,
}

impl Handle {
    fn spawn<T, F>(&self, name: &str, owner: Option<std::net::IpAddr>, future: F) -> JoinHandle<T>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let (meta, wrapped, schedule) = self.prepare(name, owner, future);
        let (runnable, task) = async_task::Builder::new()
            .metadata(meta)
            .spawn(move |_| wrapped, schedule);
        self.register(runnable, task)
    }

    /// [`spawn`](Self::spawn) for a future that is not `Send`.
    ///
    /// The task goes through the same id allocation, waker registry and ready
    /// queue as a `Send` one, and draws nothing from the simulation stream,
    /// so scheduling is unchanged. `async_task` checks that the task is only
    /// polled and dropped on this thread, which holds: the executor runs on
    /// the one thread that installed it.
    fn spawn_local<T, F>(
        &self,
        name: &str,
        owner: Option<std::net::IpAddr>,
        future: F,
    ) -> JoinHandle<T>
    where
        F: Future<Output = T> + 'static,
        T: 'static,
    {
        let (meta, wrapped, schedule) = self.prepare(name, owner, future);
        let (runnable, task) = async_task::Builder::new()
            .metadata(meta)
            .spawn_local(move |_| wrapped, schedule);
        self.register(runnable, task)
    }

    /// Allocate the task id and wrap `future` for either spawn.
    fn prepare<T, F>(
        &self,
        name: &str,
        owner: Option<std::net::IpAddr>,
        future: F,
    ) -> (
        TaskMeta,
        impl Future<Output = join::TaskResult<T>> + use<T, F>,
        impl Fn(ExecRunnable) + Send + Sync + 'static,
    )
    where
        F: Future<Output = T> + 'static,
    {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let boot = owner.map_or(0, |ip| self.shared.boot_of(ip));
        let meta = TaskMeta {
            id,
            name: Arc::from(name),
            owner,
            boot,
        };

        // catch_unwind: a panicking task must resolve its JoinHandle with
        // JoinError::Panicked instead of unwinding into the run loop.
        let caught = AssertUnwindSafe(future).catch_unwind();
        // The guard unregisters the task's waker whenever the future is
        // dropped, keeping the kill-on-drop registry bounded by live tasks.
        // Constructed HERE (not inside the async block) so it lives in the
        // future's captures: a task aborted before its first poll drops the
        // capture and still unregisters; a guard built inside the block would
        // never exist for a never-polled future and leak the entry.
        if let Some(owner) = owner {
            *self.shared.owned.lock().entry(owner).or_insert(0) += 1;
        }
        let unregister = Unregister {
            id,
            owner,
            shared: Arc::clone(&self.shared),
        };
        let wrapped = async move {
            let _unregister = unregister;
            caught.await
        };

        let schedule_shared = Arc::clone(&self.shared);
        let schedule = move |runnable: ExecRunnable| {
            assert!(
                std::thread::current().id() == schedule_shared.thread,
                "a simulation task was woken from another OS thread: the \
                 executor is single-threaded, and a foreign wake breaks replay"
            );
            schedule_shared.queue.lock().push(runnable);
        };

        (meta, wrapped, schedule)
    }

    /// Register a freshly built task's waker and queue its first poll.
    fn register<T>(
        &self,
        runnable: ExecRunnable,
        task: async_task::Task<join::TaskResult<T>, TaskMeta>,
    ) -> JoinHandle<T> {
        let id = runnable.metadata().id;
        self.shared.wakers.lock().insert(id, runnable.waker());
        runnable.schedule();

        JoinHandle::new(task.fallible())
    }
}

/// Installs a [`Handle`] as the thread's current executor for the duration
/// of a `block_on` call.
struct CurrentGuard;

impl CurrentGuard {
    fn install(handle: Handle) -> Self {
        CURRENT.with(|current| {
            let mut current = current.borrow_mut();
            assert!(
                current.is_none(),
                "Executor::block_on is not reentrant: an executor is already running on this thread"
            );
            *current = Some(handle);
        });
        Self
    }
}

impl Drop for CurrentGuard {
    fn drop(&mut self) {
        CURRENT.with(|current| current.borrow_mut().take());
    }
}

/// Spawn a named task onto the executor currently running on this thread.
///
/// The returned [`JoinHandle`] mirrors tokio semantics: awaiting it yields
/// the task's output (or a [`JoinError`](moonpool_core::JoinError) if the
/// task was aborted or panicked), dropping it detaches the task, and
/// [`JoinHandle::abort`] cancels it.
///
/// # Panics
///
/// Panics when called outside [`Executor::block_on`], mirroring
/// `tokio::spawn` outside a runtime.
pub fn spawn<T, F>(name: &str, future: F) -> JoinHandle<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .expect("executor::spawn called outside Executor::block_on")
            .spawn(name, current_owner(), future)
    })
}

/// Spawn a named task whose future is not `Send` onto the executor currently
/// running on this thread.
///
/// The same task as [`spawn`] in every other respect: the same handle
/// semantics, the same owner inheritance, the same seeded scheduling. The
/// executor runs on one thread, so a future holding `Rc` or `RefCell` is
/// safe here.
///
/// # Panics
///
/// As [`spawn`].
pub fn spawn_local<T, F>(name: &str, future: F) -> JoinHandle<T>
where
    F: Future<Output = T> + 'static,
    T: 'static,
{
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .expect("executor::spawn_local called outside Executor::block_on")
            .spawn_local(name, current_owner(), future)
    })
}

/// Spawn the root task of the simulated process at `owner`: every task it
/// spawns inherits the owner. A test that drives a `SimWorld` by hand uses it
/// for code that declares records: a declaration belongs to a boot of its
/// process.
///
/// # Panics
///
/// As [`spawn`].
pub fn spawn_owned<T, F>(name: &str, owner: std::net::IpAddr, future: F) -> JoinHandle<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .expect("executor::spawn called outside Executor::block_on")
            .spawn(name, Some(owner), future)
    })
}

/// End the current boot of the process at `owner`: every task of that boot
/// still alive, however it was spawned, is dropped before its next poll.
/// Outside an executor this does nothing.
pub(crate) fn end_boot(owner: std::net::IpAddr) {
    CURRENT.with(|current| {
        if let Some(handle) = current.borrow().as_ref() {
            *handle.shared.boots.lock().entry(owner).or_insert(0) += 1;
        }
    });
}

/// Whether a task of the process at `owner` is alive: not once its `run` and
/// every task it spawned ended. `false` outside an executor.
pub(crate) fn has_tasks(owner: std::net::IpAddr) -> bool {
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .is_some_and(|handle| handle.shared.owned.lock().contains_key(&owner))
    })
}

/// The deterministic single-threaded executor.
///
/// One instance is created per simulation iteration; its scheduling draws
/// come from the simulation stream the runner seeded ([`set_sim_seed`]).
/// Dropping it cancels every task that is still alive (see the
/// [module docs](self) for the kill-on-drop mechanics).
///
/// [`set_sim_seed`]: crate::set_sim_seed
///
/// # Examples
///
/// ```
/// let mut executor = moonpool_sim::executor::Executor::new(42);
/// let sum = executor.block_on(async {
///     let task = moonpool_sim::executor::spawn("adder", async { 1 + 2 });
///     task.await.expect("task completed")
/// });
/// assert_eq!(sum, 3);
/// ```
pub struct Executor {
    shared: Arc<Shared>,
    /// The iteration seed, kept for stall diagnostics.
    seed: u64,
    /// Polls per task since the last outside world event, and that event's
    /// epoch (see [`TASK_POLL_BOUND`]).
    task_polls: (u64, BTreeMap<u64, u64>),
}

impl Executor {
    /// Create an executor; `seed` names the iteration in stall diagnostics.
    ///
    /// Scheduling randomness is not seeded here: it is drawn from the
    /// thread-local simulation stream, which the caller seeds with
    /// [`set_sim_seed`](crate::set_sim_seed).
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self {
            shared: Arc::new(Shared {
                queue: Mutex::new(Vec::new()),
                wakers: Mutex::new(BTreeMap::new()),
                next_id: AtomicU64::new(0),
                thread: std::thread::current().id(),
                boots: Mutex::new(BTreeMap::new()),
                owned: Mutex::new(BTreeMap::new()),
            }),
            seed,
            task_polls: (0, BTreeMap::new()),
        }
    }

    /// Run `main` as the driver future to completion, interleaving it with
    /// the task pool (see the [module docs](self) for the drive loop).
    ///
    /// `main` needs no `Send` bound: it is pinned on this stack and never
    /// enters the ready queue.
    ///
    /// # Panics
    ///
    /// - if called while another `block_on` is running on this thread;
    /// - on a genuine deadlock: the driver is not woken, returns `Pending`,
    ///   and no task is runnable (with the seed in the message, replacing
    ///   tokio's silent forever-park).
    pub fn block_on<F: Future>(&mut self, main: F) -> F::Output {
        let main = std::pin::pin!(main);
        match self.drive(main, &mut || false) {
            Some(output) => output,
            None => unreachable!("a drive that never stops returns only the output"),
        }
    }

    /// Run `main` as the driver future, as [`Executor::block_on`] does, and
    /// stop early once `stop` answers `true`: `stop` is asked after each
    /// pass over the task pool. Returns the output once `main` completes,
    /// or `None` when `stop` paused the drive first.
    ///
    /// A paused drive is resumed by calling `drive` again with the same
    /// pinned future: the task pool and every timer keep their state in
    /// between. This is how a live simulation advances in steps
    /// (`SimulationBuilder::live`).
    ///
    /// # Panics
    ///
    /// The same as [`Executor::block_on`].
    pub fn drive<F: Future + ?Sized>(
        &mut self,
        mut main: std::pin::Pin<&mut F>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Option<F::Output> {
        let _guard = CurrentGuard::install(Handle {
            shared: Arc::clone(&self.shared),
        });

        let driver_waker = Arc::new(DriverWaker {
            woken: AtomicBool::new(false),
        });
        let waker = Waker::from(Arc::clone(&driver_waker));
        let mut cx = Context::from_waker(&waker);
        // A paused drive stops right after a pass over the task pool, where
        // a running drive would poll the driver next: a resumed drive polls
        // it first, so pausing changes no poll order.
        loop {
            driver_waker.woken.store(false, Ordering::Relaxed);
            if let Poll::Ready(output) = main.as_mut().poll(&mut cx) {
                return Some(output);
            }

            self.run_until_stalled();

            if stop() {
                return None;
            }

            assert!(
                driver_waker.woken.load(Ordering::Acquire) || !self.shared.queue.lock().is_empty(),
                "deterministic executor stalled (seed {}): the driver future is not \
                 woken and no task is runnable, so every remaining future awaits a \
                 wake that can never arrive (note: the executor is single-threaded; \
                 a wake signaled from another OS thread is unsupported and can race \
                 this check)",
                self.seed
            );
        }
    }

    /// Poll ready tasks in seeded-random order until none is runnable.
    ///
    /// The queue lock is released around every `runnable.run()`; wakes fired
    /// during a poll re-acquire it to enqueue.
    /// Count a poll of `runnable`'s task and panic when it passes
    /// [`TASK_POLL_BOUND`] with no outside world event since its count began.
    fn count_task_poll(&mut self, runnable: &ExecRunnable) {
        let epoch = WORLD_EPOCH.with(Cell::get);
        let (seen, counts) = &mut self.task_polls;
        if *seen != epoch {
            *seen = epoch;
            counts.clear();
        }
        let count = counts.entry(runnable.metadata().id).or_insert(0);
        *count += 1;
        assert!(
            *count < TASK_POLL_BOUND,
            "task '{}' was polled {} times with no outside world event between \
             (seed {}): it appears to busy-yield forever",
            runnable.metadata().name,
            TASK_POLL_BOUND,
            self.seed,
        );
    }

    fn run_until_stalled(&mut self) {
        let mut polls: u64 = 0;

        loop {
            let runnable = {
                let mut queue = self.shared.queue.lock();
                if queue.is_empty() {
                    break;
                }
                // A single runnable is a forced choice: no draw on the
                // dominant one-event-wakes-one-task path, so the shared
                // stream only moves where there was something to decide.
                let index = if queue.len() == 1 {
                    0
                } else {
                    sim_random_range(0..queue.len())
                };
                queue.swap_remove(index)
            };
            crate::sim::rng::note_activity(runnable.metadata().id);

            // A process's task polls only when its CPU slot is free (the
            // CPU model, `crate::sim::cpu`); otherwise the world parks the
            // runnable until its `CpuFree` event. Not runnable, so not here.
            let owner = runnable.metadata().owner;
            // A task of an ended boot dies here, unpolled: dropping its
            // runnable cancels it.
            if let Some(ip) = owner
                && runnable.metadata().boot != self.shared.boot_of(ip)
            {
                drop(runnable);
                continue;
            }
            let runnable = match owner {
                Some(ip) => match crate::sim::cpu::admit(ip, runnable) {
                    Some(runnable) => runnable,
                    None => continue,
                },
                None => runnable,
            };

            self.count_task_poll(&runnable);
            polls += 1;
            assert!(
                polls < DRAIN_POLL_BOUND,
                "executor drain exceeded {} polls (seed {}): task '{}' appears to \
                 busy-yield forever without an external wake",
                DRAIN_POLL_BOUND,
                self.seed,
                runnable.metadata().name,
            );

            tracing::trace!(
                task_id = runnable.metadata().id,
                task = %runnable.metadata().name,
                "executor poll"
            );

            IN_TASK.with(|flag| flag.set(true));
            CURRENT_OWNER.with(|current| current.set(owner));
            runnable.run();
            CURRENT_OWNER.with(|current| current.set(None));
            IN_TASK.with(|flag| flag.set(false));
            if let Some(ip) = owner {
                crate::sim::cpu::finish_poll(ip);
            }
        }
    }
}

impl Drop for Executor {
    fn drop(&mut self) {
        // Re-install this executor as CURRENT for the drain (block_on's guard
        // is long gone): a task future whose Drop spawns through the provider
        // then gets a valid, immediately-cancelled task (tokio's shutdown
        // behavior) instead of a panic inside async-task's abort-on-panic
        // destructor guard, which would abort the whole process. Skip if some
        // executor is already installed (dropping mid-block_on of another).
        let installed = CURRENT.with(|current| {
            let mut current = current.borrow_mut();
            if current.is_none() {
                *current = Some(Handle {
                    shared: Arc::clone(&self.shared),
                });
                true
            } else {
                false
            }
        });

        // Wake every live task: completed tasks ignore it, parked tasks get
        // their Runnable scheduled into the queue.
        let wakers: Vec<Waker> = {
            let mut registered = self.shared.wakers.lock();
            std::mem::take(&mut *registered).into_values().collect()
        };
        for waker in wakers {
            waker.wake();
        }
        // The runnables the CPU model parked are not in the queue: drop them
        // here too, so their tasks die with the executor.
        for runnable in crate::sim::cpu::take_all_parked() {
            drop(runnable);
        }

        // Drop Runnables until the queue is empty: dropping one cancels its
        // task and drops the future; if that wakes further tasks (or spawns
        // new, instantly-doomed ones) they are scheduled into the queue and
        // consumed by this same loop.
        loop {
            let runnable = self.shared.queue.lock().pop();
            match runnable {
                Some(runnable) => drop(runnable),
                None => break,
            }
        }

        if installed {
            CURRENT.with(|current| current.borrow_mut().take());
        }
    }
}

impl std::fmt::Debug for Executor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Executor")
            .field("seed", &self.seed)
            .field("ready_tasks", &self.shared.queue.lock().len())
            .field("live_tasks", &self.shared.wakers.lock().len())
            .finish_non_exhaustive()
    }
}

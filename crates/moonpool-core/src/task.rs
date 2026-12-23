//! Tasks: [`TaskProvider`], with [`TokioTaskProvider`] for production, and
//! [`LocalTaskProvider`] for tasks that stay on their thread and need not be
//! `Send`.
//!
//! Application code spawns through this trait, never through
//! `tokio::spawn`. In simulation the spawned task runs on moonpool's
//! deterministic single-threaded executor, which picks the next ready task
//! from the seed and charges the task to the process that spawned it. A
//! reboot of that process cancels its tasks.
//!
//! ```rust
//! use moonpool_core::{Detach, TaskProvider};
//!
//! fn start_heartbeat<T: TaskProvider>(tasks: &T) {
//!     // The name shows in traces; detach states that nobody joins it.
//!     tasks.spawn_task("heartbeat", async { /* loop { send; sleep } */ }).detach();
//! }
//! ```

use std::future::Future;

/// Error returned by [`TaskProvider::JoinHandle`] when a task did not complete
/// normally.
///
/// This is the runtime-agnostic error surfaced by the [`TaskProvider`] trait.
/// Implementations convert their runtime-specific join error into one of these
/// variants.
#[derive(Debug, thiserror::Error)]
pub enum JoinError {
    /// The task was cancelled (for example, the runtime aborted it).
    #[error("task was cancelled")]
    Cancelled,
    /// The task panicked.
    #[error("task panicked")]
    Panicked,
}

/// Explicit fire-and-forget for spawned tasks.
///
/// Consuming a join handle with [`detach`](Self::detach) leaves the task
/// running to completion in the background; its completion can no longer be
/// observed through the handle. Dropping the handle has the same runtime
/// behavior (tokio parity: tasks are never cancelled implicitly), but
/// `detach()` states the intent at the call site — and satisfies the
/// `must_use` lint that a discarded generic [`TaskProvider::JoinHandle`]
/// (an `impl Future`) would otherwise trigger.
pub trait Detach {
    /// Detach the task behind this handle, leaving it running.
    fn detach(self);
}

/// Provider for spawning tasks.
///
/// Production uses [`TokioTaskProvider`]. Simulation uses
/// `moonpool_sim::SimTaskProvider`. The simulation runs on one OS thread, but
/// spawned futures are still `Send`, so application code can use
/// `Arc<RwLock<…>>`, `DashMap` and other `Send + Sync` types without
/// change.
pub trait TaskProvider: Clone + Send + Sync + 'static {
    /// Future returned by [`Self::spawn_task`].
    ///
    /// Resolves with `Ok(())` on normal completion, or a [`JoinError`] if the
    /// task was cancelled or panicked. Consume it with [`Detach::detach`] for
    /// explicit fire-and-forget.
    type JoinHandle: Future<Output = Result<(), JoinError>> + Detach + Send + 'static;

    /// Spawn a named task.
    fn spawn_task<F>(&self, name: &str, future: F) -> Self::JoinHandle
    where
        F: Future<Output = ()> + Send + 'static;

    /// Yield control to allow other tasks to run.
    ///
    /// This is equivalent to `tokio::task::yield_now()` but abstracted
    /// to enable simulation control and deterministic behavior.
    fn yield_now(&self) -> impl Future<Output = ()> + Send;
}

/// Local (non-`Send`) task provider: spawns futures that stay on the
/// spawning thread.
///
/// A thread-per-core runtime (compio, monoio) runs every
/// task on the thread that spawned it, so the future need not be `Send` and
/// may hold `Rc`, `RefCell` and the runtime's own thread-bound handles.
///
/// ## Relationship to [`TaskProvider`]
///
/// Unlike the other local traits, there is **no blanket impl** in either
/// direction:
///
/// - a [`TaskProvider`] cannot spawn a `!Send` future (`tokio::spawn` moves
///   it to any worker thread), so it is not a `LocalTaskProvider`;
/// - a `LocalTaskProvider` pins tasks to one thread and may return `!Send`
///   handles, so it is not a [`TaskProvider`].
///
/// A backend that can do both implements both:
/// `moonpool_sim::SimTaskProvider` implements both traits, because the
/// simulator runs every task on one thread anyway. `CompioTaskProvider`
/// (feature `compio-providers`) is the production one.
///
/// The method is named [`spawn_local_task`](Self::spawn_local_task), not
/// `spawn_task`, so a type implementing both traits never makes a call site
/// ambiguous. [`yield_now`](Self::yield_now) shares its name with
/// [`TaskProvider::yield_now`]: with both traits in scope, call it through
/// the trait (`LocalTaskProvider::yield_now(&tasks)`).
pub trait LocalTaskProvider: Clone + 'static {
    /// Future returned by [`Self::spawn_local_task`].
    ///
    /// Resolves with `Ok(())` on normal completion, or a [`JoinError`] if the
    /// task was cancelled or panicked. Consume it with [`Detach::detach`] for
    /// explicit fire-and-forget. It need not be `Send`.
    type JoinHandle: Future<Output = Result<(), JoinError>> + Detach + 'static;

    /// Spawn a named task on the current thread. The future need not be
    /// `Send`.
    fn spawn_local_task<F>(&self, name: &str, future: F) -> Self::JoinHandle
    where
        F: Future<Output = ()> + 'static;

    /// Yield control to allow other tasks on this thread to run. See
    /// [`TaskProvider::yield_now`].
    fn yield_now(&self) -> impl Future<Output = ()>;
}

/// Tokio-based task provider.
///
/// This provider creates tasks via `tokio::spawn`. The task runs inside a
/// `tracing` span at trace level named `task`, with the task name in its
/// `name` field, so every event from inside the task carries the name. The
/// name is not attached to the tokio task itself.
#[cfg(feature = "tokio-providers")]
#[derive(Clone, Debug)]
pub struct TokioTaskProvider;

/// `JoinHandle` produced by [`TokioTaskProvider`].
///
/// Wraps tokio's `JoinHandle<()>` and converts the runtime-specific
/// `tokio::task::JoinError` into the runtime-agnostic [`JoinError`] variants
/// when polled.
#[cfg(feature = "tokio-providers")]
#[derive(Debug)]
pub struct TokioJoinHandle(tokio::task::JoinHandle<()>);

#[cfg(feature = "tokio-providers")]
impl Future for TokioJoinHandle {
    type Output = Result<(), JoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.0).poll(cx).map_err(|e| {
            if e.is_cancelled() {
                JoinError::Cancelled
            } else {
                JoinError::Panicked
            }
        })
    }
}

#[cfg(feature = "tokio-providers")]
impl Detach for TokioJoinHandle {
    fn detach(self) {
        // tokio join handles already detach on drop; consuming self is all
        // that is needed.
    }
}

#[cfg(feature = "tokio-providers")]
impl TaskProvider for TokioTaskProvider {
    type JoinHandle = TokioJoinHandle;

    fn spawn_task<F>(&self, name: &str, future: F) -> Self::JoinHandle
    where
        F: Future<Output = ()> + Send + 'static,
    {
        use tracing::Instrument as _;

        let span = tracing::trace_span!("task", name = %name);
        let fut = async move {
            tracing::trace!("task starting");
            future.await;
            tracing::trace!("task completed");
        }
        .instrument(span);
        TokioJoinHandle(tokio::spawn(fut))
    }

    async fn yield_now(&self) {
        tokio::task::yield_now().await;
    }
}

/// Compio task provider: spawns `!Send` futures on the current thread's
/// compio runtime.
///
/// Compio runs one runtime per thread and never moves a task off it, so a
/// spawned future may hold `Rc`, `RefCell` and compio's own thread-bound
/// files and sockets. It implements [`LocalTaskProvider`] only. Spawning
/// **panics** outside a compio runtime, as `compio::runtime::spawn` does.
///
/// ```rust
/// use std::rc::Rc;
///
/// use moonpool_core::{CompioTaskProvider, LocalTaskProvider};
///
/// compio::runtime::Runtime::new().expect("runtime").block_on(async {
///     let shared = Rc::new(41);
///     let handle = CompioTaskProvider.spawn_local_task("rc", async move {
///         assert_eq!(*shared + 1, 42);
///     });
///     handle.await.expect("task completed");
/// });
/// ```
#[cfg(feature = "compio-providers")]
#[derive(Clone, Copy, Debug, Default)]
pub struct CompioTaskProvider;

/// `JoinHandle` produced by [`CompioTaskProvider`].
///
/// Wraps compio's `JoinHandle<()>` with the runtime-agnostic contract:
/// [`JoinError`] on cancellation or panic, and **detach on drop**. Compio's
/// own handle cancels its task when dropped; this one detaches it instead,
/// as Tokio's and the simulator's handles do, so dropping a handle never
/// cancels work.
#[cfg(feature = "compio-providers")]
#[derive(Debug)]
pub struct CompioJoinHandle(Option<compio::runtime::JoinHandle<()>>);

#[cfg(feature = "compio-providers")]
impl Future for CompioJoinHandle {
    type Output = Result<(), JoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let Some(handle) = self.0.as_mut() else {
            return std::task::Poll::Ready(Err(JoinError::Cancelled));
        };
        let output = std::task::ready!(std::pin::Pin::new(handle).poll(cx));
        // Compio's handle must not be polled again after it completes.
        self.0 = None;
        std::task::Poll::Ready(output.map_err(|error| match error {
            compio::runtime::JoinError::Cancelled => JoinError::Cancelled,
            compio::runtime::JoinError::Panicked(_) => JoinError::Panicked,
        }))
    }
}

#[cfg(feature = "compio-providers")]
impl Detach for CompioJoinHandle {
    fn detach(mut self) {
        if let Some(handle) = self.0.take() {
            handle.detach();
        }
    }
}

#[cfg(feature = "compio-providers")]
impl Drop for CompioJoinHandle {
    fn drop(&mut self) {
        // Detach on drop (Tokio parity); compio's handle would cancel.
        if let Some(handle) = self.0.take() {
            handle.detach();
        }
    }
}

#[cfg(feature = "compio-providers")]
impl LocalTaskProvider for CompioTaskProvider {
    type JoinHandle = CompioJoinHandle;

    fn spawn_local_task<F>(&self, name: &str, future: F) -> Self::JoinHandle
    where
        F: Future<Output = ()> + 'static,
    {
        let task_name = name.to_string();
        let fut = async move {
            tracing::trace!("Task {} starting", task_name);
            future.await;
            tracing::trace!("Task {} completed", task_name);
        };
        CompioJoinHandle(Some(compio::runtime::spawn(fut)))
    }

    async fn yield_now(&self) {
        YieldOnce(false).await;
    }
}

/// Pends once, waking itself, then completes: one trip through the run
/// queue. Compio has no `yield_now` of its own.
#[cfg(feature = "compio-providers")]
struct YieldOnce(bool);

#[cfg(feature = "compio-providers")]
impl Future for YieldOnce {
    type Output = ();

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        if self.0 {
            return std::task::Poll::Ready(());
        }
        self.0 = true;
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    }
}

#[cfg(all(test, feature = "tokio-providers"))]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use super::{TaskProvider, TokioTaskProvider};

    /// Collects what the fmt subscriber writes.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("Mutex poisoned: prior test panicked")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn events_inside_a_task_carry_the_task_name() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        TokioTaskProvider
            .spawn_task("probe-task", async {
                tracing::info!("inside the task");
            })
            .await
            .expect("task completed");

        let text = String::from_utf8(
            captured
                .0
                .lock()
                .expect("Mutex poisoned: prior test panicked")
                .clone(),
        )
        .expect("fmt output is UTF-8");
        let line = text
            .lines()
            .find(|line| line.contains("inside the task"))
            .expect("the event was written");
        assert!(line.contains("probe-task"), "no task name in {line:?}");
    }
}

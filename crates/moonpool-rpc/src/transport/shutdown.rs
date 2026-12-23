//! Graceful shutdown: close admission, drain within a deadline on provider
//! time, end what remains with honest execution knowledge, close every
//! connection.

use std::sync::Weak;
use std::sync::atomic::Ordering;
use std::time::Duration;

use moonpool_core::LocalTimeProvider;

use crate::RpcProviders;

use super::connection::CloseReason;
use super::{Command, PendingCall, Shared};
use crate::error::{ErrorReason, Execution, RpcError};
use crate::stats::Counters;

/// How often a draining runtime checks whether it drained, on provider
/// time.
const DRAIN_POLL: Duration = Duration::from_millis(10);

/// What a graceful shutdown ([`RpcHandle::shutdown`](crate::RpcHandle::shutdown))
/// did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShutdownReport {
    /// The runtime was already gone (its driver dropped): nothing was done.
    pub already_stopped: bool,
    /// Everything admitted and pending finished before the deadline.
    pub drained: bool,
    /// Calls and reply streams this runtime was still waiting on at the
    /// deadline, failed with [`ErrorReason::Shutdown`] and the execution
    /// knowledge they had ([`Execution::NotAdmitted`] if never sent,
    /// [`Execution::MaybeExecuted`] otherwise).
    pub calls_ended: usize,
    /// Replies and streams still owed to callers at the deadline: their
    /// sessions closed under them, so each caller sees a disconnect after
    /// admission (`MaybeExecuted`), never a fabricated outcome.
    pub replies_abandoned: usize,
    /// Connections open at the deadline and closed by the shutdown.
    pub connections_closed: usize,
    /// Every connection's driver finished (streams closed, a TLS session's
    /// `close_notify` sent) within the close bound, and the listener is
    /// closed.
    pub closed_cleanly: bool,
}

impl<P: RpcProviders> Shared<P> {
    /// Stop admitting and starting work.
    fn stop_admission(&self) {
        self.closing.store(true, Ordering::Release);
        tracing::info!(address = ?self.address, "rpc_shutdown_started");
        // Wakes the driver, which closes the listener.
        let _ = self.commands.unbounded_send(Command::StopAccepting);
    }

    /// Move the shutdown as far as it goes now, starting it with `grace` if
    /// none began. Returns the outcome, or how long to wait before the next
    /// step.
    fn advance_shutdown(&self, grace: Duration) -> Result<ShutdownReport, Duration> {
        loop {
            let now = self.now();
            let mut progress = self.lock_shutdown();
            match *progress {
                Progress::Running => {
                    self.stop_admission();
                    *progress = Progress::Draining {
                        until: now.saturating_add(grace),
                    };
                }
                Progress::Draining { until } => {
                    let drained = self.drained();
                    if !drained && now < until {
                        return Err(DRAIN_POLL.min(until.saturating_sub(now)));
                    }
                    *progress = Progress::Terminating;
                    // Ended calls and dropped requests run foreign code.
                    drop(progress);
                    let report = self.terminate(drained);
                    *self.lock_shutdown() = Progress::Closing {
                        report,
                        until: now.saturating_add(self.config.handshake_timeout),
                    };
                }
                Progress::Terminating => return Err(DRAIN_POLL),
                Progress::Closing { mut report, until } => {
                    report.closed_cleanly = self.quiet();
                    if !report.closed_cleanly && now < until {
                        return Err(DRAIN_POLL.min(until.saturating_sub(now)));
                    }
                    *progress = Progress::Finished(report);
                }
                Progress::Finished(report) => return Ok(report),
            }
        }
    }

    /// Nothing is pending, owed, produced or queued any more.
    fn drained(&self) -> bool {
        let pending = self.lock().pending.is_empty();
        pending
            && self.counters.inflight_requests.load(Ordering::Relaxed) == 0
            && self.counters.live_server_streams.load(Ordering::Relaxed) == 0
            && self.counters.queued_bytes.load(Ordering::Relaxed) == 0
    }

    /// End everything left: fail every pending call honestly and close
    /// every connection.
    fn terminate(&self, drained: bool) -> ShutdownReport {
        let mut report = ShutdownReport {
            drained,
            ..ShutdownReport::default()
        };
        report.replies_abandoned = self.counters.inflight_requests.load(Ordering::Relaxed)
            + self.counters.live_server_streams.load(Ordering::Relaxed);
        let mut state = self.lock();
        let pending: Vec<(u64, PendingCall)> = state.pending.take_all();
        let mut ended = Vec::with_capacity(pending.len());
        for (call_id, mut call) in pending {
            // A request still queued behind others is withdrawn, so "never
            // sent" stays provable.
            if let super::Origin::Connection(id) = call.origin
                && !call.transmitted
                && let Some(connection) = state.connections.get(&id)
            {
                call.transmitted = !connection.retract(call_id);
            }
            let execution = if call.may_have_executed() {
                Execution::MaybeExecuted
            } else {
                Execution::NotAdmitted
            };
            ended.push((call, RpcError::new(ErrorReason::Shutdown, execution)));
        }
        let connections: Vec<_> = state.connections.values().cloned().collect();
        // Every endpoint closes: its queued, never-received requests are
        // dropped (their callers' sessions close below) and its receivers
        // see the end of their stream.
        let mut registrations = state.registry.drain();
        registrations.extend(std::mem::take(&mut state.well_known).into_values());
        drop(state);
        report.calls_ended = ended.len();
        report.connections_closed = connections.len();
        for (call, error) in ended {
            Counters::bump(&self.counters.calls_ended_by_shutdown);
            call.completion.finish(Err(error));
        }
        for connection in connections {
            // Each driver then reports the end (nothing pending is left to
            // fail) and ends the streams it produced.
            let _ = connection.close(CloseReason::Local);
        }
        // After the sessions closed, so nothing (a broken promise) is
        // written for the dropped requests.
        drop(registrations);
        self.watch.notify();
        tracing::info!(
            drained = report.drained,
            calls_ended = report.calls_ended,
            replies_abandoned = report.replies_abandoned,
            connections_closed = report.connections_closed,
            "rpc_shutdown_drained"
        );
        report
    }

    fn lock_shutdown(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.shutdown
            .lock()
            .expect("Mutex poisoned: prior task panicked")
    }

    /// Whether every driver child (listener, connections) ended.
    fn quiet(&self) -> bool {
        self.counters.live_tasks.load(Ordering::Relaxed) == 0 && self.lock().connections.is_empty()
    }
}

/// How far the graceful shutdown got. It belongs to the runtime, not to the
/// future that began it: every caller of `shutdown` moves it on, so it
/// finishes also when that future is dropped.
#[derive(Debug, Clone, Copy)]
pub(super) enum Progress {
    /// No shutdown began.
    Running,
    /// Admission is closed; the drain ends at `until` at the latest.
    Draining { until: Duration },
    /// One caller ends what remains (it does not wait meanwhile).
    Terminating,
    /// The connections close, until `until` at the latest.
    Closing {
        report: ShutdownReport,
        until: Duration,
    },
    /// The outcome that every caller reports.
    Finished(ShutdownReport),
}

/// The graceful shutdown of the runtime behind `weak`.
pub(super) async fn shutdown<P: RpcProviders>(
    weak: Weak<Shared<P>>,
    grace: Duration,
) -> ShutdownReport {
    loop {
        // Never hold the runtime across a wait: dropping the driver must
        // still drop it (an abrupt shutdown overtakes a graceful one).
        let Some(shared) = weak.upgrade() else {
            return ShutdownReport {
                already_stopped: true,
                ..ShutdownReport::default()
            };
        };
        let pause = match shared.advance_shutdown(grace) {
            Ok(report) => return report,
            Err(pause) => pause,
        };
        let time = shared.time().clone();
        drop(shared);
        let _ = time.sleep(pause).await;
    }
}

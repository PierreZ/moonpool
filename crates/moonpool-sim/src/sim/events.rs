//! Deterministic event scheduling for the simulation engine.

use std::{
    cmp::Ordering,
    collections::{BTreeSet, BinaryHeap},
    error::Error,
    fmt,
    time::Duration,
};

use serde::Serialize;
use tracing::instrument;

use crate::network::sim::NetworkEvent;
pub use crate::storage::StorageOperation;
use crate::storage::sim::StorageEvent;

/// Events that can be scheduled in the simulation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Event {
    /// Timer event for waking sleeping tasks.
    Timer {
        /// The unique identifier for the task to wake.
        task_id: u64,
    },
    /// A targeted network event.
    Network(NetworkEvent),
    /// A targeted storage event.
    Storage(StorageEvent),
    /// Shutdown event to wake all tasks for graceful termination.
    Shutdown,
    /// The chaos window closes. The event only makes the clock stop at the
    /// cutoff, where the runner ends the chaos.
    ChaosEnd,
    /// The CPU slot of the process at `ip` is free: its parked runnables go
    /// back on the ready queue (see [`SimWorld::set_cpu_model`](crate::SimWorld::set_cpu_model)).
    CpuFree {
        /// The process whose slot is free.
        ip: std::net::IpAddr,
    },
    /// Wakes a process's poll caused, released at the poll's local clock
    /// under the CPU model.
    CpuWake {
        /// The deferred batch.
        id: u64,
    },
    /// Process restart event: a rebooted process is ready to boot again.
    ProcessRestart {
        /// The IP address of the process to restart.
        ip: std::net::IpAddr,
        /// The process generation the event was decided in (see
        /// [`SimWorld::process_generation`](crate::SimWorld::process_generation)).
        /// The runner drops the event when the generation of the process
        /// moved on before it ran: a newer boot or hold-down supersedes it.
        generation: u64,
    },
    /// A process spawned mid-run by a workload's
    /// [`Deployment`](crate::Deployment) boots.
    ProcessSpawn {
        /// The IP the spawn reserved.
        ip: std::net::IpAddr,
    },
    /// A process retired mid-run by a workload's
    /// [`Deployment`](crate::Deployment) is killed for good.
    ProcessRetire {
        /// The IP of the retired process.
        ip: std::net::IpAddr,
    },
    /// Graceful shutdown initiated for a process.
    ProcessGracefulShutdown {
        /// The IP address of the process being gracefully shut down.
        ip: std::net::IpAddr,
        /// Grace period in milliseconds before force-kill.
        grace_period_ms: u64,
        /// Recovery delay in milliseconds after force-kill before restart.
        recovery_delay_ms: u64,
        /// The process generation the event was decided in (see
        /// [`SimWorld::process_generation`](crate::SimWorld::process_generation)).
        /// The runner drops the event when the generation of the process
        /// moved on before it ran: a newer boot or hold-down supersedes it.
        generation: u64,
    },
    /// Force-kill a process: the task is aborted before any other side effect
    /// of the kill can wake it again.
    ProcessForceKill {
        /// The IP address of the process to force-kill.
        ip: std::net::IpAddr,
        /// Recovery delay in milliseconds before restart. `None` holds the
        /// process down indefinitely: no restart is scheduled until an
        /// explicit [`Event::ProcessRestart`] arrives (scripted fault
        /// injection via `FaultContext::restart`).
        recovery_delay_ms: Option<u64>,
        /// Why the process is dying, and what that costs its storage.
        cause: ProcessKillKind,
        /// The process generation the event was decided in (see
        /// [`SimWorld::process_generation`](crate::SimWorld::process_generation)).
        /// The runner drops the event when the generation of the process
        /// moved on before it ran: a newer boot or hold-down supersedes it.
        generation: u64,
    },
}

/// Why a process task is force-killed, and what the kill does to its storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessKillKind {
    /// A graceful reboot's grace period expired: persistent storage survives,
    /// the boot's in-flight I/O fails and its handles close.
    GracePeriodExpired,
    /// A [`RebootKind::Crash`](crate::RebootKind::Crash) reboot: unsynced
    /// storage state is lost.
    Crash,
    /// A [`RebootKind::CrashAndWipe`](crate::RebootKind::CrashAndWipe) reboot:
    /// every persistent file owned by the process is deleted as well.
    CrashAndWipe,
    /// A [`RebootKind::KillKeepCache`](crate::RebootKind::KillKeepCache)
    /// reboot: unsynced storage state lands as written.
    KillKeepCache,
    /// [`FaultContext::restart`](crate::FaultContext::restart) of a
    /// process that was still running: the old boot is killed (task, task
    /// scope, connections; the disk keeps what it holds, as when the
    /// process exits on its own, but the boot's in-flight I/O fails and its
    /// handles close) and the fresh boot follows one tick later.
    RestartInPlace,
}

impl Event {
    /// Returns whether the event only maintains simulation infrastructure.
    #[must_use]
    pub fn is_infrastructure_event(&self) -> bool {
        matches!(self, Event::Network(event) if event.is_infrastructure())
            || matches!(self, Event::ChaosEnd | Event::ProcessRestart { .. })
    }

    /// Returns whether the event acts on a process's lifecycle: a boot, a
    /// restart, a spawn, a retirement, a graceful shutdown or a kill.
    #[must_use]
    pub fn is_process_lifecycle_event(&self) -> bool {
        matches!(
            self,
            Event::ProcessRestart { .. }
                | Event::ProcessSpawn { .. }
                | Event::ProcessRetire { .. }
                | Event::ProcessGracefulShutdown { .. }
                | Event::ProcessForceKill { .. }
        )
    }
}

/// Stable identifier assigned to a scheduled item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScheduleId(u64);

impl ScheduleId {
    /// Returns the deterministic sequence number backing this identifier.
    #[must_use]
    pub fn sequence(self) -> u64 {
        self.0
    }
}

/// Error returned when an item cannot be scheduled deterministically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleError {
    /// Adding a relative delay overflowed [`Duration`].
    TimeOverflow,
    /// The global deterministic sequence space is exhausted.
    SequenceOverflow,
}

impl fmt::Display for ScheduleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimeOverflow => formatter.write_str("scheduled time overflowed Duration"),
            Self::SequenceOverflow => formatter.write_str("scheduler sequence space exhausted"),
        }
    }
}

impl Error for ScheduleError {}

/// An item scheduled for execution at a deterministic time and sequence.
#[derive(Debug, Clone)]
pub struct Scheduled<E> {
    time: Duration,
    value: E,
    id: ScheduleId,
}

impl<E> Scheduled<E> {
    /// Returns the scheduled execution time.
    #[must_use]
    pub fn time(&self) -> Duration {
        self.time
    }

    /// Returns the stable schedule identifier.
    #[must_use]
    pub fn id(&self) -> ScheduleId {
        self.id
    }

    /// Returns the deterministic sequence number.
    #[must_use]
    pub fn sequence(&self) -> u64 {
        self.id.sequence()
    }

    /// Returns a reference to the scheduled value.
    #[must_use]
    pub fn value(&self) -> &E {
        &self.value
    }

    /// Consumes the entry and returns its value.
    #[must_use]
    pub fn into_value(self) -> E {
        self.value
    }
}

impl<E> PartialEq for Scheduled<E> {
    fn eq(&self, other: &Self) -> bool {
        self.time == other.time && self.id == other.id
    }
}

impl<E> Eq for Scheduled<E> {}

impl<E> PartialOrd for Scheduled<E> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<E> Ord for Scheduled<E> {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .time
            .cmp(&self.time)
            .then_with(|| other.id.cmp(&self.id))
    }
}

/// Tombstones a heap may hold beyond twice its live entries before a cancel
/// compacts it.
const COMPACT_SLACK: usize = 64;

/// A deterministic delayed-item scheduler.
///
/// The scheduler exclusively owns logical time, global sequence allocation,
/// queue ordering, and cancellation. A cancelled entry leaves the `live` set
/// at once and stays in the heap as a tombstone: `pop` discards tombstones
/// without advancing logical time, and the heap is compacted when tombstones
/// outnumber live entries. Removing each entry eagerly cost a scan and a
/// rebuild of the whole heap per cancel, and every timeout that loses its
/// race cancels one. The order of live entries is the same either way.
#[derive(Debug)]
pub struct Scheduler<E> {
    now: Duration,
    next_sequence: u64,
    heap: BinaryHeap<Scheduled<E>>,
    live: BTreeSet<ScheduleId>,
}

impl<E> Scheduler<E> {
    /// Creates an empty scheduler at time zero.
    #[must_use]
    pub fn new() -> Self {
        Self {
            now: Duration::ZERO,
            next_sequence: 0,
            heap: BinaryHeap::new(),
            live: BTreeSet::new(),
        }
    }

    /// Returns the current logical time.
    #[must_use]
    pub fn now(&self) -> Duration {
        self.now
    }

    /// Schedules a value after `delay` from the current logical time.
    ///
    /// # Errors
    ///
    /// Returns [`ScheduleError::TimeOverflow`] if `delay` would exceed the
    /// representable duration, or [`ScheduleError::SequenceOverflow`] if every
    /// schedule identifier has been consumed.
    #[instrument(level = "trace", skip(self, value))]
    pub fn schedule_after(
        &mut self,
        delay: Duration,
        value: E,
    ) -> Result<ScheduleId, ScheduleError> {
        let time = self
            .now
            .checked_add(delay)
            .ok_or(ScheduleError::TimeOverflow)?;
        self.schedule_at(time, value)
    }

    /// Schedules a value at an absolute logical time.
    ///
    /// Times before the current logical time are clamped to the current time.
    ///
    /// # Errors
    ///
    /// Returns [`ScheduleError::SequenceOverflow`] if every schedule identifier
    /// has been consumed.
    #[instrument(level = "trace", skip(self, value))]
    pub fn schedule_at(&mut self, time: Duration, value: E) -> Result<ScheduleId, ScheduleError> {
        let time = time.max(self.now);

        let next_sequence = self
            .next_sequence
            .checked_add(1)
            .ok_or(ScheduleError::SequenceOverflow)?;
        let id = ScheduleId(self.next_sequence);
        self.next_sequence = next_sequence;
        self.live.insert(id);
        self.heap.push(Scheduled { time, value, id });
        Ok(id)
    }

    /// Cancels a live scheduled item.
    ///
    /// Returns `true` only when the identifier still referred to a queued item.
    #[instrument(level = "trace", skip(self))]
    pub fn cancel(&mut self, id: ScheduleId) -> bool {
        if !self.live.remove(&id) {
            return false;
        }
        if self.heap.len() > 2 * self.live.len() + COMPACT_SLACK {
            let live = &self.live;
            self.heap.retain(|scheduled| live.contains(&scheduled.id));
        }
        true
    }

    /// Pops the next live item and advances logical time to its timestamp.
    ///
    /// The new time is also published to the simulation stream's logical
    /// clock, the time half of a determinism-canary fingerprint.
    #[instrument(level = "trace", skip(self))]
    pub fn pop(&mut self) -> Option<Scheduled<E>> {
        let scheduled = loop {
            let scheduled = self.heap.pop()?;
            if self.live.remove(&scheduled.id) {
                break scheduled;
            }
        };
        self.now = scheduled.time;
        crate::sim::rng::note_logical_time(self.now);
        Some(scheduled)
    }

    /// Returns when the next live item is due. Tombstones ahead of it are
    /// dropped on the way.
    pub fn next_time(&mut self) -> Option<Duration> {
        while let Some(scheduled) = self.heap.peek() {
            if self.live.contains(&scheduled.id) {
                return Some(scheduled.time);
            }
            self.heap.pop();
        }
        None
    }

    /// Moves live items to new times, in one pass over the queue.
    ///
    /// `new_time` answers for each live item from its identifier and its
    /// time: `None` keeps the time. A time before the current logical time
    /// is clamped to it. An item keeps its identifier and so its sequence:
    /// items that land at the same time keep the order they were scheduled
    /// in. Tombstones are dropped on the way.
    #[instrument(level = "trace", skip(self, new_time))]
    pub fn retime(&mut self, mut new_time: impl FnMut(ScheduleId, Duration) -> Option<Duration>) {
        let now = self.now;
        let live = &self.live;
        let heap = std::mem::take(&mut self.heap)
            .into_vec()
            .into_iter()
            .filter(|scheduled| live.contains(&scheduled.id))
            .map(|mut scheduled| {
                if let Some(time) = new_time(scheduled.id, scheduled.time) {
                    scheduled.time = time.max(now);
                }
                scheduled
            })
            .collect();
        self.heap = heap;
    }

    /// Returns the number of live queued items.
    #[must_use]
    pub fn len(&self) -> usize {
        self.live.len()
    }

    /// Returns whether no live items remain queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.live.is_empty()
    }

    /// Iterates over live queued items in unspecified heap order.
    pub fn iter(&self) -> impl Iterator<Item = &Scheduled<E>> {
        self.heap
            .iter()
            .filter(|scheduled| self.live.contains(&scheduled.id))
    }
}

impl<E> Default for Scheduler<E> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{ScheduleError, Scheduled, Scheduler};
    use std::time::Duration;

    #[test]
    fn next_time_skips_a_cancelled_item() {
        let mut scheduler = Scheduler::new();
        assert_eq!(scheduler.next_time(), None);
        let first = scheduler
            .schedule_at(Duration::from_secs(1), "first")
            .expect("first item should schedule");
        scheduler
            .schedule_at(Duration::from_secs(2), "second")
            .expect("second item should schedule");
        assert_eq!(scheduler.next_time(), Some(Duration::from_secs(1)));
        assert!(scheduler.cancel(first));
        assert_eq!(scheduler.next_time(), Some(Duration::from_secs(2)));
        assert_eq!(scheduler.now(), Duration::ZERO, "a look moves no time");
        assert_eq!(scheduler.pop().map(Scheduled::into_value), Some("second"));
    }

    #[test]
    fn same_time_items_are_fifo() {
        let mut scheduler = Scheduler::new();
        scheduler
            .schedule_at(Duration::from_secs(1), "first")
            .expect("first item should schedule");
        scheduler
            .schedule_at(Duration::from_secs(1), "second")
            .expect("second item should schedule");
        scheduler
            .schedule_at(Duration::from_secs(1), "third")
            .expect("third item should schedule");

        let values = (0..3)
            .map(|_| {
                scheduler
                    .pop()
                    .expect("scheduled item should exist")
                    .into_value()
            })
            .collect::<Vec<_>>();
        assert_eq!(values, ["first", "second", "third"]);
    }

    #[test]
    fn retimed_items_move_and_keep_their_order() {
        let mut scheduler = Scheduler::new();
        let early = scheduler
            .schedule_at(Duration::from_secs(1), "early")
            .expect("early item should schedule");
        let slow = scheduler
            .schedule_at(Duration::from_secs(10), "slow")
            .expect("slow item should schedule");
        let slower = scheduler
            .schedule_at(Duration::from_secs(20), "slower")
            .expect("slower item should schedule");
        let gone = scheduler
            .schedule_at(Duration::from_secs(3), "gone")
            .expect("gone item should schedule");
        assert!(scheduler.cancel(gone));
        scheduler.retime(|id, at| {
            assert_ne!(id, gone, "a cancelled item is never asked about");
            (id == slow || id == slower).then(|| at.min(Duration::from_secs(2)))
        });
        assert_eq!(scheduler.len(), 3);
        let order = std::iter::from_fn(|| scheduler.pop())
            .map(|item| (item.time(), *item.value(), item.id()))
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            vec![
                (Duration::from_secs(1), "early", early),
                (Duration::from_secs(2), "slow", slow),
                (Duration::from_secs(2), "slower", slower),
            ]
        );
    }

    #[test]
    fn a_retimed_item_may_jump_ahead_but_never_before_now() {
        let mut scheduler = Scheduler::new();
        scheduler
            .schedule_at(Duration::from_secs(1), "first")
            .expect("first item should schedule");
        let middle = scheduler
            .schedule_at(Duration::from_secs(5), "middle")
            .expect("middle item should schedule");
        let last = scheduler
            .schedule_at(Duration::from_secs(9), "last")
            .expect("last item should schedule");
        let first = scheduler.pop().expect("first item is due");
        assert_eq!(*first.value(), "first");
        scheduler.retime(|id, _| {
            if id == last {
                Some(Duration::from_secs(2))
            } else if id == middle {
                Some(Duration::ZERO)
            } else {
                None
            }
        });
        let order = std::iter::from_fn(|| scheduler.pop())
            .map(|item| (item.time(), *item.value()))
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            vec![
                (Duration::from_secs(1), "middle"),
                (Duration::from_secs(2), "last"),
            ]
        );
    }

    #[test]
    fn cancellation_does_not_advance_time() {
        let mut scheduler = Scheduler::new();
        let cancelled = scheduler
            .schedule_at(Duration::from_secs(5), "cancelled")
            .expect("item should schedule");
        scheduler
            .schedule_at(Duration::from_secs(10), "live")
            .expect("item should schedule");

        assert!(scheduler.cancel(cancelled));
        assert!(!scheduler.cancel(cancelled));
        assert_eq!(scheduler.len(), 1);
        assert_eq!(scheduler.pop().map(Scheduled::into_value), Some("live"));
        assert_eq!(scheduler.now(), Duration::from_secs(10));
    }

    #[test]
    fn repeated_cancellation_keeps_the_heap_bounded() {
        let mut scheduler = Scheduler::new();
        for value in 0..10_000 {
            let id = scheduler
                .schedule_after(Duration::from_secs(1), value)
                .expect("item should schedule");
            assert!(scheduler.cancel(id));
        }

        assert!(scheduler.is_empty());
        assert!(scheduler.heap.len() <= super::COMPACT_SLACK);
        assert!(scheduler.pop().is_none());
        assert_eq!(scheduler.now(), Duration::ZERO);
    }

    #[test]
    fn tombstones_are_invisible_to_pop_and_iter() {
        let mut scheduler = Scheduler::new();
        let early = scheduler
            .schedule_after(Duration::from_secs(1), "early")
            .expect("item should schedule");
        scheduler
            .schedule_after(Duration::from_secs(5), "late")
            .expect("item should schedule");
        assert!(scheduler.cancel(early));

        assert_eq!(scheduler.len(), 1);
        let values: Vec<_> = scheduler
            .iter()
            .map(|scheduled| *scheduled.value())
            .collect();
        assert_eq!(values, ["late"]);
        assert_eq!(scheduler.pop().map(Scheduled::into_value), Some("late"));
        assert_eq!(scheduler.now(), Duration::from_secs(5));
        assert!(scheduler.pop().is_none());
    }

    #[test]
    fn scheduling_in_the_past_runs_now_without_regressing_time() {
        let mut scheduler = Scheduler::new();
        scheduler
            .schedule_at(Duration::from_secs(2), ())
            .expect("item should schedule");
        scheduler.pop().expect("scheduled item should exist");

        scheduler
            .schedule_at(Duration::from_secs(1), ())
            .expect("overdue item should schedule at now");
        let overdue = scheduler.pop().expect("overdue item should exist");
        assert_eq!(overdue.time(), Duration::from_secs(2));
        assert_eq!(scheduler.now(), Duration::from_secs(2));
    }

    #[test]
    fn time_and_sequence_overflow_are_rejected() {
        let mut scheduler = Scheduler::new();
        scheduler.now = Duration::MAX;
        assert_eq!(
            scheduler.schedule_after(Duration::from_nanos(1), ()),
            Err(ScheduleError::TimeOverflow)
        );

        scheduler.next_sequence = u64::MAX;
        assert_eq!(
            scheduler.schedule_at(Duration::MAX, ()),
            Err(ScheduleError::SequenceOverflow)
        );
    }
}

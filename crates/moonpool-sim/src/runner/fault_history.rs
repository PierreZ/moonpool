//! A typed, read-only view of the faults of the current seed.
//!
//! A workload that judges a run by the faults it met (how often a disk was
//! wiped, whether a process is down) used to filter the timeline on strings
//! (`kind == "process_force_kill"`, `cause == "crash_and_wipe"`). A renamed
//! variant turned such a judge into one that counts zero, silently.
//! [`FaultHistory`] reads the same records as [`SimFaultEvent`] values, so a
//! rename breaks the build instead.
//!
//! ```rust
//! use moonpool_sim::{SimContext, SimFaultEvent};
//!
//! fn wipes(ctx: &SimContext, ip: std::net::IpAddr) -> usize {
//!     ctx.faults().wipes(ip)
//! }
//!
//! fn disk_errors(ctx: &SimContext) -> usize {
//!     ctx.faults()
//!         .count(|record| matches!(record.event, SimFaultEvent::StorageWriteFault { .. }))
//! }
//! ```

use std::net::IpAddr;

use crate::chaos::SimFaultEvent;
use crate::chaos::fault_events::WRITE_FULL;
use crate::observability::SimulationLayerHandle;
use crate::runner::membership::Membership;
use crate::sim::{ProcessKillKind, SimFaultRecord};

/// The faults of the current seed, typed (from
/// [`SimContext::faults`](crate::SimContext::faults)).
///
/// It reads the runner's record of the seed at each call: a fault recorded
/// after the call is seen by the next one. Each call scans the seed's
/// faults, so a loop that polls it costs in step with their number.
#[derive(Clone)]
pub struct FaultHistory {
    obs: SimulationLayerHandle,
    /// The run's processes, to give one started with the seed its first
    /// boot; `None` for a history read without a run.
    membership: Option<Membership>,
}

/// One boot of a process: from its start to the kill or retirement that
/// ended it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Boot {
    /// When the boot started, in simulated milliseconds. A process that the
    /// runner started with the seed has its first boot at 0.
    pub started_ms: u64,
    /// When the boot ended, and how, or `None` while it runs.
    ///
    /// A graceful reboot ends at the process's own exit when it exits in
    /// its grace period, else at the kill when the grace period expires.
    pub ended: Option<BootEnd>,
}

/// How a [`Boot`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootEnd {
    /// When, in simulated milliseconds.
    pub at_ms: u64,
    /// The kill that ended it, or `None` when the process's `run` returned
    /// by itself (also in the grace period of a graceful reboot) or the
    /// process was retired.
    pub kill: Option<ProcessKillKind>,
}

impl FaultHistory {
    /// The history the records of `obs` hold, for a run with no process
    /// list: only lifecycle records make boots.
    #[must_use]
    pub fn new(obs: SimulationLayerHandle) -> Self {
        Self {
            obs,
            membership: None,
        }
    }

    /// The history of a run whose processes `membership` lists: a process
    /// started with the seed has its first boot at 0, fault or not.
    pub(crate) fn of_run(obs: SimulationLayerHandle, membership: Membership) -> Self {
        Self {
            obs,
            membership: Some(membership),
        }
    }

    /// Every fault of the seed so far, in timeline order.
    #[must_use]
    pub fn records(&self) -> Vec<SimFaultRecord> {
        self.obs.with_faults(<[SimFaultRecord]>::to_vec)
    }

    /// How many faults of the seed so far match `matches`. It reads a copy
    /// of the faults, so `matches` may log or read the history again.
    pub fn count(&self, matches: impl Fn(&SimFaultRecord) -> bool) -> usize {
        self.records()
            .iter()
            .filter(|record| matches(record))
            .count()
    }

    /// How many faults match `matches`, read in place: `matches` must not
    /// come back to the layer (log, query it).
    fn count_in_place(&self, matches: impl Fn(&SimFaultRecord) -> bool) -> usize {
        self.obs
            .with_faults(|records| records.iter().filter(|record| matches(record)).count())
    }

    /// How many times the disk of the process at `ip` was wiped (every file
    /// it owned deleted): by a crash-and-wipe reboot, or a direct
    /// `SimWorld::wipe_storage_for_process`.
    #[must_use]
    pub fn wipes(&self, ip: IpAddr) -> usize {
        let ip = ip.to_string();
        self.count_in_place(|record| is_wipe(&record.event, Some(&ip)))
    }

    /// The time of the last wipe of any process at or before `until_ms`, in
    /// simulated milliseconds; `None` when none struck by then.
    #[must_use]
    pub fn last_wipe_ms(&self, until_ms: u64) -> Option<u64> {
        self.obs.with_faults(|records| {
            records
                .iter()
                .filter(|record| record.time_ms <= until_ms && is_wipe(&record.event, None))
                .map(|record| record.time_ms)
                .max()
        })
    }

    /// How many times the disk of the process at `ip` failed for good.
    #[must_use]
    pub fn disk_failures(&self, ip: IpAddr) -> usize {
        let ip = ip.to_string();
        self.count_in_place(|record| {
            matches!(&record.event, SimFaultEvent::StorageDiskFailure { ip: at } if *at == ip)
        })
    }

    /// How many writes of the process at `ip` found its disk full
    /// (`ENOSPC`).
    #[must_use]
    pub fn full_disk_writes(&self, ip: IpAddr) -> usize {
        let ip = ip.to_string();
        self.count_in_place(|record| {
            matches!(
                &record.event,
                SimFaultEvent::StorageWriteFault { ip: at, write_kind, .. }
                    if *at == ip && write_kind == WRITE_FULL
            )
        })
    }

    /// The boots of the process at `ip` so far, oldest first. A process
    /// the runner started with the seed has its first boot at 0; spawns,
    /// restarts, exits, kills and retirements build the rest. A graceful
    /// shutdown only starts a grace period. Empty for an address that is no
    /// process.
    #[must_use]
    pub fn boots(&self, ip: IpAddr) -> Vec<Boot> {
        let started_with_seed = self.membership.as_ref().is_some_and(|membership| {
            (membership.process_ips().contains(&ip.to_string()) || membership.is_retired(ip))
                && !membership.was_spawned(ip)
        });
        let ip = ip.to_string();
        self.obs.with_faults(|records| {
            let mut boots: Vec<Boot> = Vec::new();
            if started_with_seed {
                first_boot(&mut boots);
            }
            for record in records {
                let at_ms = record.time_ms;
                match &record.event {
                    SimFaultEvent::ProcessSpawn { ip: at, .. } if *at == ip => {
                        boots.push(Boot {
                            started_ms: at_ms,
                            ended: None,
                        });
                    }
                    SimFaultEvent::ProcessRestart { ip: at } if *at == ip => {
                        first_boot(&mut boots);
                        end_open(&mut boots, at_ms, None);
                        boots.push(Boot {
                            started_ms: at_ms,
                            ended: None,
                        });
                    }
                    SimFaultEvent::ProcessForceKill { ip: at, cause } if *at == ip => {
                        first_boot(&mut boots);
                        end_open(&mut boots, at_ms, Some(*cause));
                    }
                    SimFaultEvent::ProcessExit { ip: at }
                    | SimFaultEvent::ProcessRetire { ip: at }
                        if *at == ip =>
                    {
                        first_boot(&mut boots);
                        end_open(&mut boots, at_ms, None);
                    }
                    _ => {}
                }
            }
            boots
        })
    }

    /// Whether the process at `ip` is down now: its last boot ended (a
    /// kill, an exit, a retirement) and no restart followed yet. A process
    /// in the grace period of a graceful reboot is up; so is one whose kill
    /// an injector decided and that lands at the next tick.
    #[must_use]
    pub fn is_down(&self, ip: IpAddr) -> bool {
        self.boots(ip)
            .last()
            .is_some_and(|boot| boot.ended.is_some())
    }

    /// The processes of the run that are down now (see
    /// [`is_down`](Self::is_down)), retired ones included; empty for a
    /// history read without a run.
    #[must_use]
    pub fn down(&self) -> Vec<IpAddr> {
        let Some(membership) = &self.membership else {
            return Vec::new();
        };
        let mut ips: Vec<IpAddr> = membership
            .process_ips()
            .iter()
            .filter_map(|ip| ip.parse().ok())
            .collect();
        ips.extend(self.obs.with_faults(|records| {
            records
                .iter()
                .filter_map(|record| match &record.event {
                    SimFaultEvent::ProcessRetire { ip } => ip.parse::<IpAddr>().ok(),
                    _ => None,
                })
                .collect::<Vec<_>>()
        }));
        ips.sort_unstable();
        ips.dedup();
        ips.retain(|ip| self.is_down(*ip));
        ips
    }
}

impl std::fmt::Debug for FaultHistory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FaultHistory")
            .field("faults", &self.obs.with_faults(<[SimFaultRecord]>::len))
            .field("of_run", &self.membership.is_some())
            .finish()
    }
}

/// Whether `event` wiped a disk (of the process at `ip`, when given).
fn is_wipe(event: &SimFaultEvent, ip: Option<&str>) -> bool {
    matches!(event, SimFaultEvent::StorageWipe { ip: at } if ip.is_none_or(|ip| at == ip))
}

/// The boot the seed started the process with, when no event did.
fn first_boot(boots: &mut Vec<Boot>) {
    if boots.is_empty() {
        boots.push(Boot {
            started_ms: 0,
            ended: None,
        });
    }
}

/// End the running boot, if one runs.
fn end_open(boots: &mut [Boot], at_ms: u64, kill: Option<ProcessKillKind>) {
    if let Some(boot) = boots.last_mut()
        && boot.ended.is_none()
    {
        boot.ended = Some(BootEnd { at_ms, kill });
    }
}

#[cfg(test)]
mod tests {
    use super::{Boot, BootEnd, FaultHistory};
    use crate::chaos::SimFaultEvent;
    use crate::observability::SimulationLayer;
    use crate::sim::ProcessKillKind;

    const IP: &str = "10.0.1.1";

    fn kill(cause: ProcessKillKind) -> SimFaultEvent {
        SimFaultEvent::ProcessForceKill {
            ip: IP.to_owned(),
            cause,
        }
    }

    fn restart() -> SimFaultEvent {
        SimFaultEvent::ProcessRestart { ip: IP.to_owned() }
    }

    /// Kills and restarts make boots; a wipe counts, and the process is
    /// down between a kill and its restart.
    #[test]
    fn boots_wipes_and_down() {
        let (handle, _guard) = SimulationLayer::new().install();
        let history = FaultHistory::new(handle.clone());
        let ip = IP.parse().expect("valid IP");
        handle.record_sim_fault(100, &kill(ProcessKillKind::Crash));
        assert!(history.is_down(ip));
        handle.record_sim_fault(300, &restart());
        handle.record_sim_fault(500, &kill(ProcessKillKind::CrashAndWipe));
        handle.record_sim_fault(500, &SimFaultEvent::StorageWipe { ip: IP.to_owned() });
        handle.record_sim_fault(700, &restart());

        assert!(!history.is_down(ip));
        assert_eq!(history.wipes(ip), 1);
        assert_eq!(history.last_wipe_ms(600), Some(500));
        assert_eq!(history.last_wipe_ms(400), None);
        assert_eq!(
            history.boots(ip),
            [
                Boot {
                    started_ms: 0,
                    ended: Some(BootEnd {
                        at_ms: 100,
                        kill: Some(ProcessKillKind::Crash)
                    }),
                },
                Boot {
                    started_ms: 300,
                    ended: Some(BootEnd {
                        at_ms: 500,
                        kill: Some(ProcessKillKind::CrashAndWipe)
                    }),
                },
                Boot {
                    started_ms: 700,
                    ended: None
                },
            ]
        );
        // Another process's faults are not this one's.
        let other = "10.0.1.2".parse().expect("valid IP");
        assert_eq!(history.wipes(other), 0);
        assert_eq!(history.boots(other), []);
    }

    /// A graceful reboot whose process exits in its grace period ends at
    /// the exit, with no kill; the grace kill that follows changes nothing.
    #[test]
    fn a_graceful_exit_ends_at_the_exit() {
        let (handle, _guard) = SimulationLayer::new().install();
        let history = FaultHistory::new(handle.clone());
        let ip = IP.parse().expect("valid IP");
        handle.record_sim_fault(
            100,
            &SimFaultEvent::ProcessGracefulShutdown {
                ip: IP.to_owned(),
                grace_period_ms: 50,
            },
        );
        handle.record_sim_fault(130, &SimFaultEvent::ProcessExit { ip: IP.to_owned() });
        handle.record_sim_fault(150, &kill(ProcessKillKind::GracePeriodExpired));
        handle.record_sim_fault(200, &restart());
        assert_eq!(
            history.boots(ip),
            [
                Boot {
                    started_ms: 0,
                    ended: Some(BootEnd {
                        at_ms: 130,
                        kill: None
                    }),
                },
                Boot {
                    started_ms: 200,
                    ended: None
                },
            ]
        );
    }

    /// The history is reset with the timeline for a new seed.
    #[test]
    fn a_new_seed_starts_empty() {
        let (handle, _guard) = SimulationLayer::new().install();
        let history = FaultHistory::new(handle.clone());
        handle.record_sim_fault(100, &kill(ProcessKillKind::Crash));
        handle.reset_for_seed();
        assert_eq!(history.records().len(), 0);
    }
}

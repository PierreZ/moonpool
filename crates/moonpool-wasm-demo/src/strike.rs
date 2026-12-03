//! A fault that strikes: run the seeds of the transfer, with one fault
//! family on, until the simulator records that the fault hit.
//!
//! A fault of the simulator is rare by design, and the transfer is short, so
//! most seeds of one family show nothing. The fault catalogue of the site
//! asks for the first seed where its fault strikes, and plays that run.
//! [`STRIKES`] lists the faults that the transfer can show: the family that
//! stays on, and the `SimFaultEvent` kinds that prove the strike.

use serde::{Deserialize, Serialize};

use crate::engine::{ChaosSet, ConfigError, Fault, Run, RunConfig, run};

/// The chaos surface of a fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// One family of `NETWORK_FAULTS`, alone.
    Network(&'static str),
    /// One family of `STORAGE_FAULTS`, alone, on a bank that never reboots.
    Storage(&'static str),
    /// One family of `STORAGE_FAULTS`, alone, with reboots: the family
    /// needs a crash to strike.
    StorageAtCrash(&'static str),
    /// Reboots only.
    Reboots,
}

/// One fault that the transfer can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Strike {
    /// The variant of `NetworkFault`, `StorageFault` or `RebootKind`.
    pub fault: &'static str,
    /// What is on while the seeds run.
    pub surface: Surface,
    /// The kinds of `SimFaultEvent` that prove the strike.
    pub kinds: &'static [&'static str],
    /// The `cause` field that the event must have, when the kind is shared
    /// by two faults (a crash and the end of a grace period both kill).
    pub cause: Option<&'static str>,
}

const fn strike(fault: &'static str, surface: Surface, kinds: &'static [&'static str]) -> Strike {
    Strike {
        fault,
        surface,
        kinds,
        cause: None,
    }
}

/// The faults that the transfer can show.
pub const STRIKES: &[Strike] = &[
    strike("Clog", Surface::Network("clog"), &["interface_clogged"]),
    strike(
        "Partition",
        Surface::Network("partition"),
        &[
            "partition_created",
            "send_partition_created",
            "recv_partition_created",
        ],
    ),
    strike("BitFlip", Surface::Network("bit_flip"), &["bit_flip"]),
    strike("BlackHole", Surface::Network("black_hole"), &["black_hole"]),
    strike("Eio", Surface::Storage("eio"), &["storage_write_fault"]),
    strike(
        "Corruption",
        Surface::Storage("corruption"),
        &["storage_write_fault", "storage_read_fault"],
    ),
    strike(
        "PhantomWrite",
        Surface::Storage("phantom_write"),
        &["storage_write_fault"],
    ),
    strike(
        "SyncFailure",
        Surface::StorageAtCrash("sync_failure"),
        &["storage_sync_fault"],
    ),
    strike(
        "CrashDamage",
        Surface::StorageAtCrash("crash_damage"),
        &["storage_crash_sectors"],
    ),
    strike("Graceful", Surface::Reboots, &["process_graceful_shutdown"]),
    Strike {
        fault: "Crash",
        surface: Surface::Reboots,
        kinds: &["process_force_kill"],
        cause: Some("crash"),
    },
];

impl Strike {
    /// The strike of a fault, by the name of its variant.
    #[must_use]
    pub fn of(fault: &str) -> Option<&'static Self> {
        STRIKES.iter().find(|s| s.fault == fault)
    }

    /// The config of one seed: only this fault's surface is on.
    #[must_use]
    pub fn config(&self, seed: u64, bug: bool) -> RunConfig {
        let one = |name: &str| Some(vec![name.to_string()]);
        let (network, storage, reboots) = match self.surface {
            Surface::Network(_) => (true, false, false),
            Surface::Storage(_) => (false, true, false),
            Surface::StorageAtCrash(_) => (false, true, true),
            Surface::Reboots => (false, false, true),
        };
        RunConfig {
            seed,
            bug,
            chaos: ChaosSet {
                network,
                storage,
                reboots,
            },
            network_faults: match self.surface {
                Surface::Network(name) => one(name),
                _ => None,
            },
            storage_faults: match self.surface {
                Surface::Storage(name) | Surface::StorageAtCrash(name) => one(name),
                _ => None,
            },
            ..RunConfig::default()
        }
    }

    /// The fault of a run that proves the strike, if the run has one.
    #[must_use]
    pub fn struck<'a>(&self, run: &'a Run) -> Option<&'a Fault> {
        run.faults.iter().find(|f| {
            self.kinds.contains(&f.kind.as_str())
                && self.cause.is_none_or(|cause| {
                    f.fields.get("cause").and_then(|c| c.as_str()) == Some(cause)
                })
        })
    }
}

/// What to search: a fault, the first seed, the most seeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FindConfig {
    /// The fault, by the name of its variant ([`Strike::fault`]).
    pub fault: String,
    /// The first seed; the next ones are `from + 1`, `from + 2`, …
    pub from: u64,
    /// The most seeds to run.
    pub max_seeds: u64,
    /// The planted bug of the transfer.
    pub bug: bool,
}

impl Default for FindConfig {
    fn default() -> Self {
        Self {
            fault: String::new(),
            from: 1,
            max_seeds: 1000,
            bug: false,
        }
    }
}

/// The result of a search.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Found {
    /// The fault.
    pub fault: String,
    /// The count of the seeds that ran.
    pub seeds: u64,
    /// The `seq` of the event that proves the strike.
    pub struck: Option<u64>,
    /// The first run where the fault struck; `None` when no seed showed it.
    pub run: Option<Run>,
}

/// Run seeds until the fault strikes, or until `max_seeds`.
///
/// # Errors
///
/// A fault that [`STRIKES`] does not list, or a config that [`run`] refuses.
pub fn find(config: &FindConfig) -> Result<Found, ConfigError> {
    let strike = Strike::of(&config.fault).ok_or_else(|| {
        ConfigError(format!(
            "the transfer cannot show the fault {:?}",
            config.fault
        ))
    })?;
    for k in 0..config.max_seeds {
        let one = run(&strike.config(config.from.wrapping_add(k), config.bug))?;
        if let Some(seq) = strike.struck(&one).map(|f| f.seq) {
            return Ok(Found {
                fault: config.fault.clone(),
                seeds: k + 1,
                struck: Some(seq),
                run: Some(one),
            });
        }
    }
    Ok(Found {
        fault: config.fault.clone(),
        seeds: config.max_seeds,
        struck: None,
        run: None,
    })
}

/// [`find`] with JSON in and JSON out, for the browser. An error comes back
/// as `{"error": "…"}`.
#[must_use]
pub fn find_json(config: &str) -> String {
    let result = serde_json::from_str::<FindConfig>(config)
        .map_err(|e| ConfigError(format!("bad config: {e}")))
        .and_then(|c| find(&c));
    match result {
        Ok(found) => serde_json::to_string(&found)
            .unwrap_or_else(|e| serde_json::json!({ "error": e.to_string() }).to_string()),
        Err(e) => serde_json::json!({ "error": e.0 }).to_string(),
    }
}

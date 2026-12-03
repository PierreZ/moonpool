//! A fault that strikes: run the seeds of the transfer, with one fault
//! family on, until the simulator records that the fault hit.
//!
//! A fault of the simulator is rare by design, and the transfer is short, so
//! most seeds of one family show nothing. The fault catalogue of the site
//! asks for the first seed where its fault strikes, and plays that run.
//! [`STRIKES`] lists the faults that the transfer can show: the family that
//! stays on, and the `SimFaultEvent` that proves the strike (its kind, and a
//! field when other causes record the same kind).

use serde::{Deserialize, Serialize};

use crate::engine::{ChaosSet, ConfigError, Fault, Run, RunConfig, run};

/// The chaos surface of a fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// One family of `NETWORK_FAULTS`, alone.
    Network(&'static str),
    /// One family of `STORAGE_FAULTS`, alone, on a bank that never reboots.
    Storage(&'static str),
    /// One family of `STORAGE_FAULTS`, alone, with reboots: the transfer
    /// shows the family only on a bank that also crashes.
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
    /// What the event must hold, when its kind is shared with other causes.
    pub proof: Proof,
}

/// What an event of the right kind must hold to prove the strike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proof {
    /// The kind is enough: only this fault records it.
    Kind,
    /// A field has this value: `cause` tells a crash from the end of a
    /// grace period, `write_kind` tells the families of a write fault.
    Field(&'static str, &'static str),
    /// One of these fields names a sector. A crash records its event also
    /// when each sector kept its old or its new bytes, which is no damage.
    AnySector(&'static [&'static str]),
}

const fn strike(
    fault: &'static str,
    surface: Surface,
    kinds: &'static [&'static str],
    proof: Proof,
) -> Strike {
    Strike {
        fault,
        surface,
        kinds,
        proof,
    }
}

/// The faults that the transfer can show.
pub const STRIKES: &[Strike] = &[
    strike(
        "Clog",
        Surface::Network("clog"),
        &["interface_clogged"],
        Proof::Kind,
    ),
    strike(
        "Partition",
        Surface::Network("partition"),
        &[
            "partition_created",
            "send_partition_created",
            "recv_partition_created",
        ],
        Proof::Kind,
    ),
    strike(
        "BitFlip",
        Surface::Network("bit_flip"),
        &["bit_flip"],
        Proof::Kind,
    ),
    strike(
        "BlackHole",
        Surface::Network("black_hole"),
        &["black_hole"],
        Proof::Kind,
    ),
    strike(
        "Eio",
        Surface::Storage("eio"),
        &["storage_write_fault"],
        Proof::Field("write_kind", "eio"),
    ),
    strike(
        "Corruption",
        Surface::Storage("corruption"),
        &["storage_write_fault"],
        Proof::Field("write_kind", "corruption"),
    ),
    strike(
        "PhantomWrite",
        Surface::Storage("phantom_write"),
        &["storage_write_fault"],
        Proof::Field("write_kind", "phantom"),
    ),
    strike(
        "SyncFailure",
        Surface::StorageAtCrash("sync_failure"),
        &["storage_sync_fault"],
        Proof::Kind,
    ),
    strike(
        "CrashDamage",
        Surface::StorageAtCrash("crash_damage"),
        &["storage_crash_sectors"],
        Proof::AnySector(&["lost", "latent", "shorn"]),
    ),
    strike(
        "Graceful",
        Surface::Reboots,
        &["process_graceful_shutdown"],
        Proof::Kind,
    ),
    strike(
        "Crash",
        Surface::Reboots,
        &["process_force_kill"],
        Proof::Field("cause", "crash"),
    ),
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
        let text = |f: &'a Fault, key: &str| f.fields.get(key).and_then(|v| v.as_str());
        run.faults.iter().find(|f| {
            self.kinds.contains(&f.kind.as_str())
                && match self.proof {
                    Proof::Kind => true,
                    Proof::Field(key, value) => text(f, key) == Some(value),
                    Proof::AnySector(keys) => keys
                        .iter()
                        .any(|key| text(f, key).is_some_and(|sectors| !sectors.is_empty())),
                }
        })
    }

    /// What is on while the seeds run, in words for the page: the family
    /// of this fault, and the reboots when the surface has them.
    #[must_use]
    pub fn on(&self) -> Vec<String> {
        match self.surface {
            Surface::Network(name) => vec![format!("network faults: {name}")],
            Surface::Storage(name) => vec![format!("storage faults: {name}")],
            Surface::StorageAtCrash(name) => {
                vec![format!("storage faults: {name}"), "reboots".into()]
            }
            Surface::Reboots => vec!["reboots".into()],
        }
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
    /// What was on while the seeds ran ([`Strike::on`]); the rest was off.
    pub on: Vec<String>,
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
                on: strike.on(),
                seeds: k + 1,
                struck: Some(seq),
                run: Some(one),
            });
        }
    }
    Ok(Found {
        fault: config.fault.clone(),
        on: strike.on(),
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

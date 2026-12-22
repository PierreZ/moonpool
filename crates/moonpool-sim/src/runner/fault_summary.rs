//! What a failing seed's report says about the faults of its run.
//!
//! A red seed is debugged from its first violation backwards. The report
//! names that violation with its simulated time, the regimes the seed had
//! on, a count per fault kind, and the last faults before the violation, all
//! read from the fault timeline the runner keeps whatever the capture
//! setting ([`SIM_FAULT_EVENT_NAME`] events).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::chaos::fault_events::SIM_FAULT_EVENT_NAME;
use crate::observability::{FieldValue, TraceEvent, TraceQuery};
use crate::runner::fault_census::{SeedCensus, census_key, is_repair};

/// How many faults before the first violation a failing seed's report lists.
pub const LAST_FAULTS: usize = 8;

/// The first always-assertion a seed violated, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstViolation {
    /// The assertion's message.
    pub message: String,
    /// The simulated time of the violation, in milliseconds.
    pub time_ms: u64,
}

/// The fault story of one failing seed (see
/// [`SimulationReport::failed_seeds`](crate::SimulationReport::failed_seeds)).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailedSeedReport {
    /// The first always-assertion the seed's run violated, when one did. A
    /// seed that failed for another cause (a workload error, a stall) has
    /// none.
    pub first_violation: Option<FirstViolation>,
    /// The regimes the seed had on: the seed-level regimes
    /// ([`ChaosRegimes`](crate::SimFaultEvent::ChaosRegimes)), then the
    /// network and storage fault families
    /// ([`ChaosFamilies`](crate::SimFaultEvent::ChaosFamilies)) as
    /// `network: a, b` and `storage: c`.
    pub regimes: Vec<String>,
    /// How many faults of each kind struck in the run, by census key: the
    /// [`SimFaultEvent::kind`](crate::SimFaultEvent::kind), with the
    /// sub-kind of a storage read or write fault
    /// (`storage_write_fault(eio)`).
    pub fault_counts: BTreeMap<String, u64>,
    /// The last faults and repairs at or before the first violation (or before the end
    /// of the run, without one), oldest first, at most [`LAST_FAULTS`], each
    /// as `time kind field=value ...`.
    pub last_faults: Vec<String>,
}

/// The fault story of a failing seed, from its fault timeline and its first
/// violation.
pub(crate) fn failed_seed_report(
    timeline: &dyn TraceQuery,
    census: &SeedCensus,
    first_violation: Option<(String, u64)>,
    cut: Option<u64>,
) -> FailedSeedReport {
    let events = timeline.snapshot(SIM_FAULT_EVENT_NAME);
    let mut regimes = Vec::new();
    let mut families = Vec::new();
    let fault_counts = census.counts.clone();
    let mut struck: Vec<&TraceEvent> = Vec::new();
    for event in &events {
        match event.str("kind") {
            Some("chaos_regimes") => {
                if let Some(list) = event.str("regimes") {
                    regimes.extend(list.split(',').map(str::to_owned));
                }
            }
            Some("chaos_families") => {
                for side in ["network", "storage"] {
                    if let Some(list) = event.str(side)
                        && !list.is_empty()
                    {
                        let names: Vec<&str> = list.split(',').collect();
                        families.push(format!("{side}: {}", names.join(", ")));
                    }
                }
            }
            Some(_) if is_repair(event) || census_key(event).is_some() => struck.push(event),
            _ => {}
        }
    }
    regimes.extend(families);
    let first_violation =
        first_violation.map(|(message, time_ms)| FirstViolation { message, time_ms });
    let until = first_violation
        .as_ref()
        .map_or(u64::MAX, |first| first.time_ms);
    // A fault drained with the violation's own poll is before it, also when
    // a CPU charge stamped it a little later.
    let mut before: Vec<&TraceEvent> = struck
        .into_iter()
        .filter(|event| event.time_ms <= until || cut.is_some_and(|cut| event.seq < cut))
        .collect();
    // The runner writes process events before it drains the world's
    // faults of the same step: order by time, then by capture.
    before.sort_by_key(|event| (event.time_ms, event.seq));
    let last_faults = before[before.len().saturating_sub(LAST_FAULTS)..]
        .iter()
        .map(|event| describe(event))
        .collect();
    FailedSeedReport {
        first_violation,
        regimes,
        fault_counts,
        last_faults,
    }
}

/// One fault as `time kind field=value ...`, the fields in name order.
fn describe(event: &TraceEvent) -> String {
    let mut line = format!(
        "{} {}",
        format_ms(event.time_ms),
        event.str("kind").unwrap_or("?")
    );
    for (name, value) in &event.fields {
        if name == "kind" {
            continue;
        }
        let value = match value {
            FieldValue::Str(text) => text.clone(),
            FieldValue::U64(number) => number.to_string(),
            FieldValue::I64(number) => number.to_string(),
            FieldValue::F64(number) => number.to_string(),
            FieldValue::Bool(flag) => flag.to_string(),
        };
        let _ = write!(line, " {name}={value}");
    }
    line
}

/// A simulated time in milliseconds as seconds, `12.345s`.
pub(crate) fn format_ms(ms: u64) -> String {
    format!("{}.{:03}s", ms / 1000, ms % 1000)
}

#[cfg(test)]
mod tests {
    use super::failed_seed_report;
    use crate::chaos::SimFaultEvent;
    use crate::observability::SimulationLayer;
    use crate::runner::fault_census::seed_census;

    fn pause(ip: &str) -> SimFaultEvent {
        SimFaultEvent::ProcessPause {
            ip: ip.to_owned(),
            duration_ms: 10,
        }
    }

    /// A fault drained with the violation's own poll is listed before it,
    /// though a CPU charge stamped it after the violation's time.
    #[test]
    fn a_fault_of_the_violating_poll_is_before_the_violation() {
        let (handle, _guard) = SimulationLayer::new().install();
        handle.record_sim_fault(100, &pause("10.0.1.1"));
        handle.record_sim_fault(101, &pause("10.0.1.2"));
        handle.record_sim_fault(102, &pause("10.0.1.3"));
        let violation = Some(("broken".to_owned(), 100));

        let by_time = failed_seed_report(&handle, &seed_census(&handle), violation.clone(), None);
        assert_eq!(by_time.last_faults.len(), 1);

        // The drain after the violation ended after the second fault.
        let by_cut = failed_seed_report(&handle, &seed_census(&handle), violation, Some(2));
        assert_eq!(by_cut.last_faults.len(), 2, "{:?}", by_cut.last_faults);
        assert!(by_cut.last_faults[1].contains("10.0.1.2"));
    }

    /// The last faults are in time order, whatever order the runner wrote
    /// them in.
    #[test]
    fn the_last_faults_are_in_time_order() {
        let (handle, _guard) = SimulationLayer::new().install();
        handle.record_sim_fault(50, &pause("10.0.1.1"));
        handle.record_sim_fault(20, &pause("10.0.1.2"));
        let story = failed_seed_report(&handle, &seed_census(&handle), None, None);
        assert!(story.last_faults[0].starts_with("0.020s"), "{story:?}");
        assert!(story.last_faults[1].starts_with("0.050s"), "{story:?}");
    }
}

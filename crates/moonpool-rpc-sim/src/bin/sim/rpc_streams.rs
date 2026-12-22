//! Binary target for the `sim-rpc-streams` campaign (#216).
//!
//! Reply streams with consumption-based credit under swarm network chaos,
//! squeezed admission and stream budgets, abandonment, saturation and
//! producer reboots, judged by the producer and consumer ledgers. Every
//! seed runs twice under the RNG canary.

use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use moonpool_rpc_sim::streams::{StreamsConfig, streams_campaign};
use moonpool_sim::campaign::{self, Run};

fn main() -> ExitCode {
    campaign::main([Run::new("streams", || {
        let records = Arc::new(Mutex::new(Vec::new()));
        streams_campaign(StreamsConfig::campaign(), &records)
            .check_determinism()
            .until_coverage_stable(10, 1000)
    })])
}

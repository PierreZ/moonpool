//! Binary target for the `sim-rpc-delivery` campaign (#214).
//!
//! Every delivery mode, lost replies, crashes, simultaneous connects,
//! bootstrap names and failure-monitor transitions under swarm network
//! chaos with every peer-policy knob buggified, judged by the execution
//! ledger. Every seed runs twice under the RNG canary.

use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use moonpool_rpc_sim::delivery::{DeliveryConfig, delivery_campaign};
use moonpool_sim::campaign::{self, Run};

fn main() -> ExitCode {
    campaign::main([Run::new("delivery", || {
        let records = Arc::new(Mutex::new(Vec::new()));
        delivery_campaign(DeliveryConfig::campaign(), &records)
            .check_determinism()
            .until_coverage_stable(10, 1000)
    })])
}

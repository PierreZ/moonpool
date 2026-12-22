//! Binary target for the `sim-rpc-foundations` campaign.
//!
//! Typed dynamic-endpoint RPC between a server and a relay process group and
//! a surviving workload, under swarm network chaos (bit flips included) and
//! scripted crash-after-receipt restarts, judged by the handler receipt
//! ledger. Every seed runs twice under the RNG canary.

use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use moonpool_rpc_sim::foundations::{self, WorkloadConfig};
use moonpool_sim::campaign::{self, Run};

fn main() -> ExitCode {
    campaign::main([Run::new("foundations", || {
        let observations = Arc::new(Mutex::new(Vec::new()));
        foundations::campaign(WorkloadConfig::campaign(), &observations)
            .check_determinism()
            .until_coverage_stable(10, 1000)
    })])
}

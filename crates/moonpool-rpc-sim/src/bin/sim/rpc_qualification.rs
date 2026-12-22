//! Binary target for the `sim-rpc-qualification` campaign (#219).
//!
//! Every RPC contract at once under combined faults, with a declared
//! recovery phase and resource baselines, judged by independent ledgers.
//! Every seed runs twice under the RNG canary.

use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use moonpool_rpc_sim::qualification::{QualificationConfig, qualification_campaign};
use moonpool_sim::campaign::{self, Run};

fn main() -> ExitCode {
    campaign::main([Run::new("qualification", || {
        let records = Arc::new(Mutex::new(Vec::new()));
        qualification_campaign(QualificationConfig::campaign(), &records)
            .check_determinism()
            .until_coverage_stable(10, 1000)
    })])
}

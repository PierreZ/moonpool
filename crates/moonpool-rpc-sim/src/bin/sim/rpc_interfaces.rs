//! Binary target for the `sim-rpc-interfaces` campaign (#215).
//!
//! Interfaces published, stored, recruited and forwarded across repeated
//! same-address restarts, judged by the boot, publication and execution
//! ledgers. Every seed runs twice under the RNG canary.

use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use moonpool_rpc_sim::interfaces::{InterfacesConfig, interfaces_campaign};
use moonpool_sim::campaign::{self, Run};

fn main() -> ExitCode {
    campaign::main([Run::new("interfaces", || {
        let records = Arc::new(Mutex::new(Vec::new()));
        interfaces_campaign(InterfacesConfig::campaign(), &records)
            .check_determinism()
            .until_coverage_stable(10, 1000)
    })])
}

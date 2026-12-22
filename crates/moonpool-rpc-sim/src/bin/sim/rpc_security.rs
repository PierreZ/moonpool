//! Binary target for the `sim-rpc-security` campaign (#218).
//!
//! Credential verification and endpoint access under key rotation, UTC
//! transitions, crashes, graceful shutdowns and mixed protocol versions,
//! judged by the issue/receipt ledger. Every seed runs twice under the RNG
//! canary.

use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use moonpool_rpc_sim::security::{SecurityConfig, security_campaign};
use moonpool_sim::campaign::{self, Run};

fn main() -> ExitCode {
    campaign::main([Run::new("security", || {
        let records = Arc::new(Mutex::new(Vec::new()));
        security_campaign(SecurityConfig::campaign(), &records)
            .check_determinism()
            .until_coverage_stable(10, 1000)
    })])
}

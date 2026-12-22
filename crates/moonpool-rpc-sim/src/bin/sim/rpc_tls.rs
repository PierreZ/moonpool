//! Binary target for the `sim-rpc-tls` campaign.
//!
//! TLS 1.3 sessions, mutual or not, with seeded certificates, under
//! certificate rotation, UTC jumps, client-root changes, server crashes and
//! swarm network chaos with bit flips. Every seed runs twice under the RNG
//! canary.

use std::process::ExitCode;

use moonpool_rpc_sim::tls::tls_campaign;
use moonpool_sim::campaign::{self, Run};

fn main() -> ExitCode {
    campaign::main([Run::new("tls", || {
        tls_campaign()
            .check_determinism()
            .until_coverage_stable(10, 1000)
    })])
}

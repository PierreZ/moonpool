//! The small system of the website as an example simulation:
//! `cargo xtask sim run transfer`.
//!
//! The transfer of money (one bank, one customer) with the site's default
//! chaos, the planted bug off, until the coverage is stable, and each seed
//! run twice to prove that it replays (`check_determinism`).

use std::process::ExitCode;

use moonpool_sim::campaign::{self, Run};
use moonpool_wasm_demo::engine::{RunConfig, simulation};

fn main() -> ExitCode {
    campaign::main([Run::new("transfer", || {
        simulation(&RunConfig::default()).check_determinism()
    })])
}

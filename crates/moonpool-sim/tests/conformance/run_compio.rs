//! Compio runner: the Unix socket contract against `CompioProviders`, on Linux,
//! as in `run_tokio.rs`.

use crate::contract_unix::unix_contract;
use crate::fixtures::OsFixtures;
use compio::{driver::DriverType, runtime::Runtime};
use moonpool_core::CompioProviders;

/// On the driver that compio picks, and on the polling one, which it falls back
/// to where the kernel refuses `io_uring`.
#[test]
fn compio_unix_contract() {
    for driver in [None, Some(DriverType::Poll)] {
        let mut proactor = compio::driver::ProactorBuilder::new();
        if let Some(driver) = driver {
            proactor.driver_type(driver);
        }
        let runtime = Runtime::builder()
            .with_proactor(proactor)
            .build()
            .expect("compio runtime");
        runtime.block_on(unix_contract(&CompioProviders::new(), &OsFixtures::new()));
    }
}

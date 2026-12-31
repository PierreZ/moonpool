//! Compio runner: the datagram and Unix socket contracts against
//! `CompioProviders`, as in `run_tokio.rs`.

use crate::contract_datagram::datagram_contract;
#[cfg(target_os = "linux")]
use crate::contract_unix::unix_contract;
use crate::fixtures::OsFixtures;
use compio::{driver::DriverType, runtime::Runtime};
use moonpool_core::CompioNetworkProvider;
#[cfg(target_os = "linux")]
use moonpool_core::CompioProviders;
use std::future::Future;

/// Run a contract on the driver that compio picks, and on the polling one, which
/// it falls back to where the kernel refuses `io_uring`. On macOS both are the
/// polling one.
fn on_each_driver<F: Future<Output = ()>>(contract: impl Fn() -> F) {
    for driver in [None, Some(DriverType::Poll)] {
        let mut proactor = compio::driver::ProactorBuilder::new();
        if let Some(driver) = driver {
            proactor.driver_type(driver);
        }
        let runtime = Runtime::builder()
            .with_proactor(proactor)
            .build()
            .expect("compio runtime");
        runtime.block_on(contract());
    }
}

#[test]
fn compio_datagram_contract() {
    on_each_driver(|| async {
        datagram_contract(&CompioNetworkProvider::new(), &OsFixtures::new()).await;
    });
}

/// On Linux only, for the reason that `tokio_unix_contract` gives.
#[cfg(target_os = "linux")]
#[test]
fn compio_unix_contract() {
    on_each_driver(|| async {
        unix_contract(&CompioProviders::new(), &OsFixtures::new()).await;
    });
}

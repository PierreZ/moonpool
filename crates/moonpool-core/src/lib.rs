//! # moonpool-core
//!
//! Provider traits and core types for the moonpool simulation framework.
//!
//! A distributed system touches the outside world through a few operations:
//! time, task spawning, networking, randomness, storage and system counters.
//! This crate puts each one behind a trait. Application code depends on the
//! traits, never on tokio. In production the code runs on [`TokioProviders`].
//! In tests `moonpool-sim` supplies deterministic providers, and the code
//! does not change. This is `FoundationDB`'s rule: no mocks and no `Sim*`
//! variants of shipped types, the same code in both places.
//!
//! ```text
//!                 application code
//!        (generic over P: Providers, never tokio)
//!                         │
//!          ┌──────────────┴──────────────┐
//!          ▼                             ▼
//!   TokioProviders                 SimProviders
//!   (this crate,                   (moonpool-sim,
//!    real I/O)                      deterministic)
//! ```
//!
//! ## Provider traits
//!
//! | Trait | Production (`Tokio*`) | Simulation (`moonpool-sim`) | Purpose |
//! |-------|-----------------------|-----------------------------|---------|
//! | [`TimeProvider`] | Wall clock | Logical time, clock drift | `sleep`, `timeout`, `now`, `timer` |
//! | [`TaskProvider`] | `tokio::spawn` | Seeded deterministic executor | `spawn_task`, `yield_now` |
//! | [`NetworkProvider`] | Real TCP (`TCP_NODELAY`) | Simulated TCP with faults | `bind`, `connect`, `accept` |
//! | [`RandomProvider`] | Thread-local RNG | The run's one seeded stream | `random`, `random_range`, `random_bool` |
//! | [`StorageProvider`] | Real filesystem, direct I/O | Simulated disk with faults | `open`, `rename`, `sync_dir`, positioned I/O |
//! | [`SystemProvider`] | `getrusage`, `/proc` | Simulated CPU and disk counters | Cumulative CPU and disk busyness, memory in use |
//! | [`DatagramProvider`] (outside the bundle) | Real UDP | Simulated UDP with faults | `bind_udp`, `send_to`, `recv_from` |
//! | [`UnixSocketProvider`] (outside the bundle) | Real Unix sockets | Simulated ones, with their files on the simulated disk | `bind_unix`, `connect_unix`, `pair_unix` |
//! | [`StreamReadiness`] (on the TCP and Unix streams) | The readiness that Tokio has from the kernel | The buffers and the faults of the simulated stream | `poll_read_ready`, `poll_write_ready` |
//! | [`Resolver`] (outside the bundle) | OS lookup | Scripted table | `host:port` to addresses |
//!
//! [`Providers`] bundles the six provider types into one type parameter.
//!
//! Each trait also has a **local** form (`LocalStorageProvider`,
//! `LocalNetworkProvider`, `LocalTimeProvider`, `LocalTaskProvider`,
//! `LocalProviders`) with no `Send` bounds, for thread-per-core runtimes.
//! Every `Send` backend implements the local form for free; the compio
//! backend (`compio-*` features) implements only the local form.
//!
//! ## Writing code against the providers
//!
//! The function below never names a runtime. Production calls it with
//! [`TokioProviders`]. A simulation test calls it with the simulator's
//! bundle, where the sleep advances logical time and the draws come from
//! the seed.
//!
//! ```rust
//! use std::time::Duration;
//!
//! use moonpool_core::TimeError;
//! use moonpool_core::prelude::*;
//!
//! async fn backoff<P: Providers>(providers: &P, attempt: u32) -> Result<(), TimeError> {
//!     let base_ms = 10_u64 << attempt;
//!     let jitter_ms = providers.random().random_range(0..base_ms);
//!     providers.time().sleep(Duration::from_millis(base_ms + jitter_ms)).await
//! }
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), TimeError> {
//! let providers = TokioProviders::new();
//! backoff(&providers, 0).await?;
//! # Ok(())
//! # }
//! ```
//!
//! **Never call tokio directly in application code.** Use
//! `providers.time().sleep()`, not `tokio::time::sleep()`, and use
//! [`select!`] (re-exported by `moonpool-sim` and `moonpool`), not
//! `tokio::select!`.
//!
//! ## Other core types
//!
//! - Storage: [`OpenOptions`] with [`DirectIo`], [`StorageFile`] positioned
//!   I/O and sync barriers, [`IoConstraints`] and [`AlignedBuf`] for direct
//!   I/O (an owned [`AlignedBuf`] is also the unit of zero-copy positioned
//!   I/O: [`StorageFile::write_at_aligned`] and its siblings), [`BlockFile`]
//!   for block addressing.
//! - System: [`SystemSample`], [`MachineMemory`] and [`DiskCounters`], with the
//!   [`parse_proc_stat`] and [`parse_diskstats`] parsers.
//! - Metrics: [`MetricsSource`], the registry-agnostic seam the simulation
//!   report scrapes, and [`metrics::SeriesKey`], the series identity.
//! - Health: [`Health`], where each part of a system says if it is settled, and the
//!   [`Report`] that an operator or a test reads.
//! - Errors: [`SimulationError`], [`TimeError`] and [`JoinError`].
//!
//! ## Cargo features
//!
//! | Feature | Default | Adds |
//! |---------|---------|------|
//! | `tokio-providers` | yes | The Tokio backend: [`TokioProviders`] and its providers ([`TokioTaskProvider`], [`TokioTimeProvider`], [`TokioNetworkProvider`], [`TokioStorageProvider`] with `O_DIRECT` support, [`TokioRandomProvider`], [`TokioSystemProvider`]), plus [`TokioResolver`] |
//! | `compio-providers` | no | The compio backend, for the local traits: `CompioProviders` and its providers (`CompioTaskProvider`, `CompioTimeProvider`, `CompioNetworkProvider`, `CompioStorageProvider` with direct I/O on Linux, `CompioSystemProvider`), plus `CompioResolver`. The random slot is [`TokioRandomProvider`], which needs no Tokio |
//! | `select` | yes | [`select!`] as tokio's macro, unchanged |
//! | `deterministic-select` | no | [`select!`] with a seeded branch offset (`moonpool-sim` turns it on) |
//!
//! With `default-features = false` the crate holds only the traits and plain
//! types, and it compiles for `wasm32-unknown-unknown`.
//!
#![deny(missing_docs)]
#![deny(clippy::unwrap_used)]

mod block;
mod datagram;
mod error;
pub mod health;
pub mod metrics;
mod network;
mod providers;
mod random;
mod resolver;
#[cfg(feature = "deterministic-select")]
mod select;
#[cfg(feature = "deterministic-select")]
pub mod select_support;
mod storage;
mod system;
mod task;
mod time;
mod unix;

/// `select!` as tokio's macro, verbatim (production passthrough).
///
/// With the `deterministic-select` feature enabled (moonpool-sim does this),
/// this re-export is replaced by the seeded-offset macro defined in
/// [`select`](crate::select!); both are tokio's expansion, so the grammar
/// and limits are identical either way.
#[cfg(all(feature = "select", not(feature = "deterministic-select")))]
pub use tokio::select;

/// tokio re-export used by `select!` expansions so downstream crates never
/// need a direct tokio dependency for the macro to resolve. Not public API.
#[cfg(feature = "select")]
#[doc(hidden)]
pub use tokio as __tokio;

// The block-addressed view of one open file.
pub use block::BlockFile;

// Datagram sockets, next to the TCP traits of `NetworkProvider`.
#[cfg(feature = "compio-providers")]
pub use datagram::CompioUdpSocket;
#[cfg(feature = "tokio-providers")]
pub use datagram::TokioUdpSocket;
pub use datagram::{DatagramProvider, DatagramSocket, LocalDatagramProvider, LocalDatagramSocket};

// Error exports
pub use error::{SimulationError, SimulationResult};

// What each part of a system says about its open work.
pub use health::{Health, Open, Report, State};

// Application metrics seam (registry-agnostic; adapters live in their own crates).
pub use metrics::{HistogramValue, MetricSample, MetricValue, MetricsSource};

// Provider trait exports
#[cfg(feature = "compio-providers")]
pub use network::{CompioNetworkProvider, CompioTcpListener, CompioTcpStream};
pub use network::{
    LocalNetworkProvider, LocalTcpListener, NetworkProvider, StreamReadiness, TcpListenerTrait,
};
#[cfg(feature = "tokio-providers")]
pub use network::{TokioNetworkProvider, TokioTcpListener};
#[cfg(feature = "compio-providers")]
pub use providers::CompioProviders;
#[cfg(feature = "tokio-providers")]
pub use providers::TokioProviders;
pub use providers::{LocalProviders, Providers, ThreadProviders};
pub use random::RandomProvider;
#[cfg(any(feature = "tokio-providers", feature = "compio-providers"))]
pub use random::TokioRandomProvider;
#[cfg(feature = "compio-providers")]
pub use resolver::CompioResolver;
#[cfg(feature = "tokio-providers")]
pub use resolver::TokioResolver;
pub use resolver::{Resolver, split_host_port};
pub use storage::{
    AlignedBuf, DirectIo, FileCursor, InvalidOpenOptions, IoConstraints, LocalStorageFile,
    LocalStorageProvider, OpenOptions, StorageFile, StorageProvider,
};
#[cfg(feature = "compio-providers")]
pub use storage::{CompioStorageFile, CompioStorageProvider};
#[cfg(feature = "tokio-providers")]
pub use storage::{TokioStorageFile, TokioStorageProvider};
#[cfg(feature = "compio-providers")]
pub use system::CompioSystemProvider;
#[cfg(feature = "tokio-providers")]
pub use system::TokioSystemProvider;
pub use system::{
    DiskCounters, DiskSpace, MachineMemory, SystemProvider, SystemSample, parse_diskstats,
    parse_meminfo, parse_proc_stat, parse_statm,
};
#[cfg(feature = "compio-providers")]
pub use task::{CompioJoinHandle, CompioTaskProvider};
pub use task::{Detach, JoinError, LocalTaskProvider, TaskProvider};
#[cfg(feature = "tokio-providers")]
pub use task::{TokioJoinHandle, TokioTaskProvider};
#[cfg(feature = "compio-providers")]
pub use time::CompioTimeProvider;
#[cfg(feature = "tokio-providers")]
pub use time::TokioTimeProvider;
pub use time::{LocalTimeProvider, TimeError, TimeProvider};

// Unix stream sockets, next to the TCP traits of `NetworkProvider`.
#[cfg(all(feature = "tokio-providers", unix))]
pub use unix::TokioUnixListener;
#[cfg(all(feature = "compio-providers", unix))]
pub use unix::{CompioUnixListener, CompioUnixStream};
pub use unix::{
    LocalUnixListener, LocalUnixSocketProvider, UnixListenerTrait, UnixSocketProvider,
    check_unix_path,
};

/// Common imports for writing code against the provider traits.
///
/// Bringing the provider traits into scope is the usual ergonomic need — their
/// `async fn`s (RPIT) are only callable with the trait in scope. Glob-import this
/// in production code:
///
/// ```
/// use moonpool_core::prelude::*;
/// ```
pub mod prelude {
    pub use crate::{
        NetworkProvider, Providers, RandomProvider, StorageProvider, SystemProvider, TaskProvider,
        TcpListenerTrait, TimeProvider,
    };

    #[cfg(feature = "tokio-providers")]
    pub use crate::TokioProviders;
}

/// Common imports for writing code against the local (non-`Send`) provider
/// traits, for thread-per-core runtimes.
///
/// The local traits have the same method names as the `Send` traits of
/// [`prelude`], so a module imports one of the two preludes, never both.
/// [`RandomProvider`] and [`SystemProvider`] are in both: [`LocalProviders`]
/// uses them as they are.
///
/// ```
/// use moonpool_core::local_prelude::*;
///
/// async fn pause<P: LocalProviders>(providers: &P) -> Result<(), moonpool_core::TimeError> {
///     providers.time().sleep(std::time::Duration::from_millis(1)).await
/// }
/// ```
pub mod local_prelude {
    pub use crate::{
        Detach, LocalNetworkProvider, LocalProviders, LocalStorageFile, LocalStorageProvider,
        LocalTaskProvider, LocalTcpListener, LocalTimeProvider, RandomProvider, SystemProvider,
        ThreadProviders,
    };

    #[cfg(feature = "compio-providers")]
    pub use crate::CompioProviders;
}

//! Network tests module.
//!
//! Contains tests for network simulation and configuration.

#[path = "common/poll_io.rs"]
mod poll_io;
#[path = "common/runtime.rs"]
mod runtime;
#[path = "common/drive.rs"]
mod sync_drive;
#[path = "common/wakes.rs"]
mod wakes;
#[path = "common/woken_drive.rs"]
mod woken_drive;

#[path = "network/backlog.rs"]
mod backlog;
#[path = "network/datagram.rs"]
mod datagram;
#[path = "network/endpoints.rs"]
mod endpoints;
#[path = "network/failure_model.rs"]
mod failure_model;
#[path = "network/half_close.rs"]
mod half_close;
#[path = "network/in_flight.rs"]
mod in_flight;
#[path = "network/latency.rs"]
mod latency;
#[path = "network/partition.rs"]
mod partition;
#[path = "network/partition_strategy.rs"]
mod partition_strategy;
#[path = "network/readiness.rs"]
mod readiness;
// Exercises TokioNetworkProvider — only available with the tokio-providers feature.
#[cfg(feature = "tokio-providers")]
#[path = "network/traits.rs"]
mod traits;
#[path = "network/unix.rs"]
mod unix;
#[path = "network/vectored.rs"]
mod vectored;

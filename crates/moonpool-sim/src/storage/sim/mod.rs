//! Deterministic storage simulation engine.

mod complete;
mod engine;
mod event;
mod half_written;
mod kept;
mod namespace;
mod namespace_ops;
#[cfg(test)]
mod price_oracle_tests;
mod records;
mod shards;
mod sockets;
mod state;
mod units;

pub use engine::StorageEngine;
pub(crate) use engine::{Reprice, StorageActions, StorageCompletion, StorageFaults};
pub use event::{OperationId, StorageEvent};
pub(crate) use state::NamespaceOp;
pub use state::{DiskDegradationState, DiskEpisodeKind, FileId, HandleId};

//! A write-ahead journal that implements CLSTORE, the local storage layer of
//! *Protocol-Aware Recovery for Consensus-Based Storage* (Alagappan et al.,
//! FAST '18), laid out as a bitcask.
//!
//! PLACEHOLDER: crate docs are written below in full.

mod batch;
mod error;
mod format;
mod io;
mod journal;
mod meta;
mod pair;
mod recover;

pub use batch::Batch;
pub use error::{CommitError, Durable, OpenError, ReadError};
pub use format::{BLOCK, ID_SIZE, Id, MAX_BATCH_RECORDS, META_MAX, RECORD_SIZE};
pub use journal::{Entry, Journal, JournalConfig, JournalId, Layout, Recovery, State};

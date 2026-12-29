//! A durable, ordered key-value store that answers reads **at any version of
//! a recent window**: a multiversion B-tree on a copy-on-write pager.
//!
//! **A prototype**: not published, and its format may change.
//!
//! Every write names its version, and every read names the version it
//! wants. A read at any version between the horizon and the last one
//! applied sees exactly the state of that version, not only at commit
//! boundaries. A version that cannot be answered is refused with a typed
//! error that says why ([`ReadError::BelowHorizon`],
//! [`ReadError::NotApplied`]).
//!
//! Versions live in the records: an entry is `(key, start, end, value)`, live
//! for `start <= v < end`. A scan at a version reads mostly the entries live at
//! that version, whichever it is, so reads spread over the whole window cost
//! the same. See `docs/analysis/versioned/design.md` for the rules, their
//! sources and where they differ from cMVBT.

#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "phase 1 of the prototype: the durable store that uses the tree comes in phase 4"
    )
)]
mod batch;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "phase 1 of the prototype: the durable store that uses the tree comes in phase 4"
    )
)]
mod check;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "phase 1 of the prototype: the durable store that uses the tree comes in phase 4"
    )
)]
mod config;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "phase 1 of the prototype: the durable store that uses the tree comes in phase 4"
    )
)]
mod engine;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "phase 1 of the prototype: the durable store that uses the tree comes in phase 4"
    )
)]
mod error;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "phase 1 of the prototype: the durable store that uses the tree comes in phase 4"
    )
)]
mod node;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "phase 1 of the prototype: the durable store that uses the tree comes in phase 4"
    )
)]
mod pages;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "phase 1 of the prototype: the durable store that uses the tree comes in phase 4"
    )
)]
mod tree;

#[cfg(test)]
mod gate;
#[cfg(test)]
mod tests;

pub use batch::Batch;
pub use check::CheckError;
pub use config::Config;
pub use error::{ApplyError, ConfigError, Damage, HorizonError, ReadError};
pub use tree::Page;

/// A version: the caller's, strictly increasing from batch to batch.
/// `u64::MAX` is reserved.
pub type Version = u64;

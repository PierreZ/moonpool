//! The configuration, and the fill thresholds it gives in bytes.
//!
//! See `docs/analysis/versioned/design.md`, "Sizes and thresholds, in
//! bytes", for why these numbers hold together. cMVBT counts entries of a
//! fixed size (`src/mv_tree/smo.rs`: `filling_20_percent`,
//! `filling_40_percent`, `filling_80_percent`); we count encoded bytes
//! (decision 9), from the largest entry the store accepts.

use crate::error::ConfigError;
use crate::node::{HEADER_OVERHEAD, INDEX_OVERHEAD, LEAF_OVERHEAD};

/// How a store is laid out. Every store opened on the same files must give
/// the same [`page_size`](Self::page_size), [`max_key`](Self::max_key) and
/// [`max_value`](Self::max_value).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Bytes of a page: a node, a page of the map, a header. A multiple of
    /// 512, at least 512. Default 4096.
    pub page_size: usize,
    /// The longest key accepted, in bytes. Default 128.
    pub max_key: usize,
    /// The longest value accepted, in bytes. Default 320.
    pub max_value: usize,
    /// Bytes of clean pages kept in memory. Pages not yet durable are kept
    /// whatever this says. Default 8 MiB.
    pub cache_bytes: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            page_size: 4096,
            max_key: 128,
            max_value: 320,
            cache_bytes: 8 << 20,
        }
    }
}

/// The share of a node's room that the largest entry may take, as a
/// divisor: an entry takes at most `capacity / ROOM_FOR_ENTRIES`.
pub(crate) const ROOM_FOR_ENTRIES: usize = 8;

/// Thresholds for one kind of node, in bytes of encoded entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fill {
    /// The largest entry of this kind.
    pub(crate) largest: usize,
    /// Weak version condition: a node that is not a root holds at least this
    /// many bytes of live entries.
    pub(crate) min_live: usize,
    /// Strong version condition, low end: a node that a reorganization makes
    /// holds at least this many bytes of live entries...
    pub(crate) strong_min: usize,
    /// ...and at most this many.
    pub(crate) strong_max: usize,
}

impl Fill {
    /// The thresholds for nodes with `capacity` bytes of room and entries of
    /// at most `largest` bytes.
    fn new(capacity: usize, largest: usize) -> Self {
        let g = (capacity / largest - 3) / 5;
        Self {
            largest,
            min_live: (g + 1) * largest,
            strong_min: (2 * g + 1) * largest,
            strong_max: capacity - g * largest,
        }
    }
}

/// The checked configuration with its thresholds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) page_size: usize,
    pub(crate) max_key: usize,
    pub(crate) max_value: usize,
    /// Bytes of entries a node holds.
    pub(crate) capacity: usize,
    pub(crate) leaf: Fill,
    pub(crate) index: Fill,
}

impl Limits {
    /// Check `config` and compute its thresholds.
    pub(crate) fn new(config: &Config) -> Result<Self, ConfigError> {
        let page_size = config.page_size;
        if page_size < 512 || !page_size.is_multiple_of(512) || page_size > 1 << 16 {
            return Err(ConfigError(
                "the page size is a multiple of 512, from 512 to 64 KiB",
            ));
        }
        // A node header holds the node's two bounding keys.
        let header = HEADER_OVERHEAD + 2 * config.max_key;
        let Some(capacity) = page_size.checked_sub(header) else {
            return Err(ConfigError("the keys are too long for the page"));
        };
        let leaf = LEAF_OVERHEAD + config.max_key + config.max_value;
        let index = INDEX_OVERHEAD + 2 * config.max_key;
        if leaf * ROOM_FOR_ENTRIES > capacity || index * ROOM_FOR_ENTRIES > capacity {
            return Err(ConfigError(
                "the largest entry takes more than an eighth of a node",
            ));
        }
        Ok(Self {
            page_size,
            max_key: config.max_key,
            max_value: config.max_value,
            capacity,
            leaf: Fill::new(capacity, leaf),
            index: Fill::new(capacity, index),
        })
    }

    /// The thresholds of a leaf or of an index node.
    pub(crate) fn fill(&self, leaf: bool) -> &Fill {
        if leaf { &self.leaf } else { &self.index }
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, Limits};

    #[test]
    fn the_thresholds_leave_room_for_updates() {
        for page_size in [512, 1024, 4096, 16384] {
            for max_key in [8, 16, 30] {
                for max_value in [0, 8, 40, 300] {
                    let config = Config {
                        page_size,
                        max_key,
                        max_value,
                        cache_bytes: 0,
                    };
                    let Ok(limits) = Limits::new(&config) else {
                        continue;
                    };
                    for fill in [limits.leaf, limits.index] {
                        let e = fill.largest;
                        let c = limits.capacity;
                        // Room for at least one write of the largest entry
                        // before an overflow, one delete before an underflow.
                        assert!(c - fill.strong_max >= e, "{config:?}");
                        assert!(fill.strong_min - fill.min_live >= e, "{config:?}");
                        // A merge never makes a node below the strong minimum.
                        assert!(2 * fill.min_live - e >= fill.strong_min, "{config:?}");
                        // A key split leaves both halves within the strong condition.
                        assert!(fill.strong_max - e >= 2 * fill.strong_min, "{config:?}");
                        assert!(
                            2 * fill.strong_max >= fill.strong_min + c + 2 * e,
                            "{config:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_configuration_that_cannot_hold_eight_entries_is_refused() {
        let config = Config {
            page_size: 512,
            max_key: 64,
            max_value: 64,
            cache_bytes: 0,
        };
        assert!(Limits::new(&config).is_err());
        assert!(Limits::new(&Config::default()).is_ok());
    }
}

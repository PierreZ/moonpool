//! The store's rules over a tree: which versions are readable, which batches
//! and entries are accepted, and the poison after a failure. The durable
//! store and the tests in memory share it.

use std::ops::RangeBounds;

use crate::batch::{KeyRange, Op};
use crate::check::CheckError;
use crate::config::Limits;
use crate::error::{ApplyError, Fault, HorizonError, ReadError};
use crate::node::LIVE;
use crate::pages::Pages;
use crate::tree::{Page, Tree};
use crate::{Batch, Version};

/// A tree and the rules of the store.
pub(crate) struct Engine<P> {
    pub(crate) tree: Tree<P>,
    poisoned: bool,
}

impl<P: Pages> Engine<P> {
    pub(crate) fn new(tree: Tree<P>) -> Self {
        Self {
            tree,
            poisoned: false,
        }
    }

    /// Stop the store: memory no longer says what the disk holds.
    pub(crate) fn poison(&mut self) {
        self.poisoned = true;
    }

    pub(crate) fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    pub(crate) fn limits(&self) -> &Limits {
        &self.tree.limits
    }

    pub(crate) fn applied(&self) -> Version {
        self.tree.state.applied
    }

    pub(crate) fn horizon(&self) -> Version {
        self.tree.state.horizon
    }

    /// Check that `version` is readable.
    fn readable(&self, version: Version) -> Result<(), ReadError> {
        if self.poisoned {
            return Err(ReadError::Poisoned);
        }
        let (horizon, applied) = (self.horizon(), self.applied());
        if version < horizon {
            return Err(ReadError::BelowHorizon { version, horizon });
        }
        if version > applied {
            return Err(ReadError::NotApplied { version, applied });
        }
        Ok(())
    }

    /// Check a batch before anything of it is applied.
    pub(crate) fn admit(&self, version: Version, batch: &Batch) -> Result<(), ApplyError> {
        if self.poisoned {
            return Err(ApplyError::Poisoned);
        }
        if version == LIVE {
            return Err(ApplyError::ReservedVersion);
        }
        let applied = self.applied();
        if version <= applied {
            return Err(ApplyError::NotIncreasing { version, applied });
        }
        let limits = self.limits();
        for op in &batch.ops {
            if let Op::Put(key, value) = op {
                if key.len() > limits.max_key {
                    return Err(ApplyError::KeyTooLarge {
                        len: key.len(),
                        max: limits.max_key,
                    });
                }
                if value.len() > limits.max_value {
                    return Err(ApplyError::ValueTooLarge {
                        len: value.len(),
                        max: limits.max_value,
                    });
                }
            }
        }
        Ok(())
    }

    /// Apply `batch` at `version`. A failure inside the tree poisons.
    pub(crate) async fn apply(
        &mut self,
        version: Version,
        batch: &Batch,
    ) -> Result<(), ApplyError> {
        self.admit(version, batch)?;
        match self.tree.apply(version, batch).await {
            Ok(()) => Ok(()),
            Err(fault) => {
                self.poisoned = true;
                Err(fault.into())
            }
        }
    }

    pub(crate) async fn get(
        &mut self,
        key: &[u8],
        version: Version,
    ) -> Result<Option<Vec<u8>>, ReadError> {
        self.readable(version)?;
        Ok(self.tree.get(key, version).await?)
    }

    pub(crate) async fn scan<R: RangeBounds<Vec<u8>>>(
        &mut self,
        range: R,
        version: Version,
        limit: usize,
    ) -> Result<Page, ReadError> {
        self.readable(version)?;
        Ok(self
            .tree
            .scan(&KeyRange::of(&range), version, limit)
            .await?)
    }

    pub(crate) fn set_horizon(&mut self, version: Version) -> Result<(), HorizonError> {
        if self.poisoned {
            return Err(HorizonError::Poisoned);
        }
        let (horizon, applied) = (self.horizon(), self.applied());
        if version < horizon {
            return Err(HorizonError::Backward { version, horizon });
        }
        if version > applied {
            return Err(HorizonError::PastApplied { version, applied });
        }
        self.tree.set_horizon(version);
        Ok(())
    }

    pub(crate) async fn check_invariants(&mut self) -> Result<(), CheckError> {
        self.tree.check_invariants().await
    }
}

impl From<Fault> for CheckError {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::Damaged(damage) => Self::Unreadable(damage.to_string()),
            Fault::Io(error) => Self::Unreadable(error.to_string()),
        }
    }
}

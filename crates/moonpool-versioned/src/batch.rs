//! A batch: the writes of one version.

use std::ops::{Bound, RangeBounds};

/// One write of a batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Put(Vec<u8>, Vec<u8>),
    Clear(Vec<u8>),
    ClearRange(KeyRange),
}

/// A half-open range of keys: `start <= key < end`, `end = None` unbounded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KeyRange {
    pub(crate) start: Vec<u8>,
    pub(crate) end: Option<Vec<u8>>,
}

impl KeyRange {
    /// The keys of any range of byte keys, as a half-open range.
    pub(crate) fn of<R: RangeBounds<Vec<u8>>>(range: &R) -> Self {
        let start = match range.start_bound() {
            Bound::Included(key) => key.clone(),
            Bound::Excluded(key) => successor(key),
            Bound::Unbounded => Vec::new(),
        };
        let end = match range.end_bound() {
            Bound::Included(key) => Some(successor(key)),
            Bound::Excluded(key) => Some(key.clone()),
            Bound::Unbounded => None,
        };
        Self { start, end }
    }

    /// Whether `key` is in the range.
    pub(crate) fn holds(&self, key: &[u8]) -> bool {
        crate::node::in_range(key, &self.start, self.end.as_deref())
    }
}

/// The smallest key after `key`.
pub(crate) fn successor(key: &[u8]) -> Vec<u8> {
    let mut next = Vec::with_capacity(key.len() + 1);
    next.extend_from_slice(key);
    next.push(0);
    next
}

/// The writes of one version, applied in order: the last write to a key
/// wins.
///
/// ```
/// use moonpool_versioned::Batch;
///
/// let mut batch = Batch::new();
/// batch.put("a", "1").put("b", "2").clear("a").clear_range(b"c".to_vec()..);
/// assert_eq!(batch.len(), 4);
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Batch {
    pub(crate) ops: Vec<Op>,
}

impl Batch {
    /// An empty batch. An empty batch still moves the version.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set `key` to `value`.
    pub fn put(&mut self, key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> &mut Self {
        self.ops.push(Op::Put(key.into(), value.into()));
        self
    }

    /// Remove `key`. Nothing happens when it is absent.
    pub fn clear(&mut self, key: impl Into<Vec<u8>>) -> &mut Self {
        self.ops.push(Op::Clear(key.into()));
        self
    }

    /// Remove every key in `range`.
    pub fn clear_range(&mut self, range: impl RangeBounds<Vec<u8>>) -> &mut Self {
        self.ops.push(Op::ClearRange(KeyRange::of(&range)));
        self
    }

    /// The number of writes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    /// Whether the batch holds no write.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }
}

//! The disk of a node: a durable state, and the batches that no fsync covers.

use moonpool_machine::Durable;

/// The disk of one node of a [`World`](crate::World).
///
/// A batch of writes is atomic. A batch with one write that is not
/// [`relaxed`](Durable::relaxed) is synced, with everything before it. A batch
/// of relaxed writes waits, and a crash may lose the last batches.
#[derive(Debug, Clone)]
pub struct SimDisk<D: Durable> {
    synced: D,
    waiting: Vec<Vec<D::Write>>,
}

impl<D: Durable<Write: Clone>> SimDisk<D> {
    /// A disk that holds `state`, synced.
    pub fn new(state: D) -> Self {
        Self {
            synced: state,
            waiting: Vec::new(),
        }
    }

    /// What the disk holds now, with the writes that wait for an fsync.
    #[must_use]
    pub fn state(&self) -> D {
        let mut state = self.synced.clone();
        for write in self.waiting.iter().flatten() {
            state.apply(write);
        }
        state
    }

    /// How many batches wait for an fsync.
    #[must_use]
    pub fn unsynced(&self) -> usize {
        self.waiting.len()
    }

    /// Persist one batch.
    pub fn persist(&mut self, writes: &[D::Write]) {
        if !writes.is_empty() {
            self.waiting.push(writes.to_vec());
        }
        if writes.iter().any(|write| !D::relaxed(write)) {
            self.crash(self.waiting.len());
        }
    }

    /// A crash: the first `keep` of the batches that wait reach the disk,
    /// and the others are lost. Returns how many batches are lost.
    pub fn crash(&mut self, keep: usize) -> usize {
        let keep = keep.min(self.waiting.len());
        let lost = self.waiting.len() - keep;
        for write in self.waiting.drain(..).take(keep).flatten() {
            self.synced.apply(&write);
        }
        lost
    }
}

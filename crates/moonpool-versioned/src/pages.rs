//! The small interface between the tree and where its nodes live, and the
//! page store in memory that the tests and the gate use.
//!
//! The tree changes nodes in place in its logical view: it names a node by a
//! logical page, writes it, and frees it. Under the tree, the pager of a
//! durable store copies on write; the store in memory keeps the node.

#[cfg(test)]
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use crate::node::{Node, PageId};

/// Why a page could not be read.
#[derive(Debug)]
pub(crate) enum PageFault {
    /// The page failed its checksum or did not decode.
    Damaged,
    /// The storage failed: nothing is known of the page's bytes.
    Io(std::io::Error),
}

/// Where the tree keeps its nodes.
pub(crate) trait Pages {
    /// Read the node at `id`.
    fn read(&mut self, id: PageId) -> impl Future<Output = Result<Node, PageFault>>;

    /// Write `node` at `id`, which `alloc` gave and `free` did not take back.
    fn write(&mut self, id: PageId, node: Node);

    /// A page for a new node.
    fn alloc(&mut self) -> PageId;

    /// Give `id` back: no readable version reaches it any more.
    fn free(&mut self, id: PageId);

    /// The pages given by `alloc` and not freed, in order: for the checker.
    fn allocated(&self) -> Vec<PageId>;
}

/// Pages in memory, with counters for the gate.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct MemPages {
    nodes: BTreeMap<PageId, Node>,
    free: BTreeSet<PageId>,
    next: PageId,
    /// Reads since the counters were reset.
    pub(crate) reads: u64,
    /// The pages written since the counters were reset, each once.
    pub(crate) written: BTreeSet<PageId>,
}

#[cfg(test)]
impl MemPages {
    /// The pages in use.
    pub(crate) fn in_use(&self) -> usize {
        self.nodes.len()
    }
}

#[cfg(test)]
impl Pages for MemPages {
    fn read(&mut self, id: PageId) -> impl Future<Output = Result<Node, PageFault>> {
        self.reads += 1;
        let node = self.nodes.get(&id).cloned().ok_or(PageFault::Damaged);
        std::future::ready(node)
    }

    fn write(&mut self, id: PageId, node: Node) {
        assert!(!self.free.contains(&id), "write to freed page {id}");
        self.written.insert(id);
        self.nodes.insert(id, node);
    }

    fn alloc(&mut self) -> PageId {
        if let Some(id) = self.free.pop_first() {
            return id;
        }
        let id = self.next;
        self.next += 1;
        id
    }

    fn free(&mut self, id: PageId) {
        self.nodes.remove(&id);
        assert!(self.free.insert(id), "page {id} freed twice");
    }

    fn allocated(&self) -> Vec<PageId> {
        (0..self.next)
            .filter(|id| !self.free.contains(id))
            .collect()
    }
}

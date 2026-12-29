//! The multiversion B-tree over a [`Pages`] store.
//!
//! One writer applies batches in increasing version order. Readers name the
//! version they want. The structure rules come from the MVBT as cMVBT
//! implements it; each function below names the cMVBT code it follows and
//! where it differs. `docs/analysis/versioned/design.md` gives the rules and
//! the reasons.

use std::collections::VecDeque;

use crate::batch::{KeyRange, Op, successor};
use crate::config::Limits;
use crate::error::{Damage, Fault};
use crate::node::{Body, IndexEntry, LIVE, LeafEntry, Node, PageId};
use crate::pages::{PageFault, Pages};
use crate::{Batch, Version};

/// Pages freed by each `apply` beyond the ones it allocated, while dead
/// nodes wait: the debt of dead nodes shrinks by at least this much per
/// batch until it is paid.
pub(crate) const GC_EXTRA: usize = 8;

/// One entry of the root list: the root of the versions from `start` to the
/// next entry's start. cMVBT's `Root` (`src/mv_root/root.rs`): a block, a
/// version, a height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RootRef {
    pub(crate) start: Version,
    pub(crate) page: PageId,
    pub(crate) level: u8,
}

/// What a damage report knows of a page: what its parent says.
#[derive(Clone, Debug)]
pub(crate) struct Seen {
    pub(crate) lo: Vec<u8>,
    pub(crate) hi: Option<Vec<u8>>,
    pub(crate) start: Version,
    pub(crate) end: Version,
}

impl Seen {
    fn of(entry: &IndexEntry) -> Self {
        Self {
            lo: entry.lo.clone(),
            hi: entry.hi.clone(),
            start: entry.start,
            end: entry.end,
        }
    }

    fn damage(&self, page: PageId) -> Damage {
        Damage {
            page,
            lo: self.lo.clone(),
            hi: self.hi.clone(),
            from_version: self.start,
            to_version: (self.end != LIVE).then_some(self.end),
        }
    }
}

/// A step of a path from the root: a node, and the slot in it of the entry
/// that leads down.
struct Step {
    id: PageId,
    node: Node,
    slot: usize,
}

/// One bounded page of a scan.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    /// The pairs found, in key order.
    pub entries: Vec<(Vec<u8>, Vec<u8>)>,
    /// Where the next page starts, or `None` when the range is done.
    pub next: Option<Vec<u8>>,
}

/// The tree's state beyond its pages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TreeState {
    pub(crate) roots: Vec<RootRef>,
    /// Dead nodes, `(death, page)`, in death order: cMVBT's graveyard list
    /// (`src/mv_gc/block_tracer.rs`).
    pub(crate) dead: VecDeque<(Version, PageId)>,
    pub(crate) applied: Version,
    pub(crate) horizon: Version,
}

/// Counts of what the tree did: the tests and the simulation check that
/// every kind of reorganization happens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stats {
    pub(crate) version_splits: u64,
    pub(crate) key_splits: u64,
    pub(crate) merges: u64,
    pub(crate) root_grows: u64,
    pub(crate) root_shrinks: u64,
    pub(crate) purged: u64,
    /// Nodes born and freed inside one batch.
    pub(crate) freed_at_once: u64,
    /// Dead nodes freed once the horizon passed their death.
    pub(crate) collected: u64,
}

/// The multiversion B-tree.
pub(crate) struct Tree<P> {
    pub(crate) stats: Stats,
    pub(crate) pages: P,
    pub(crate) limits: Limits,
    pub(crate) state: TreeState,
    /// Nodes allocated by the batch being applied.
    allocated: usize,
    /// The version of the batch being applied.
    now: Version,
}

impl<P: Pages> Tree<P> {
    /// An empty tree, readable at `version`.
    pub(crate) fn create(mut pages: P, limits: Limits, version: Version) -> Self {
        let root = pages.alloc();
        pages.write(root, Node::leaf(version, Vec::new(), None));
        Self {
            pages,
            limits,
            state: TreeState {
                roots: vec![RootRef {
                    start: version,
                    page: root,
                    level: 0,
                }],
                dead: VecDeque::new(),
                applied: version,
                horizon: version,
            },
            allocated: 0,
            now: version,
            stats: Stats::default(),
        }
    }

    /// A tree at `state`, over pages that already hold it: an open.
    pub(crate) fn from_state(pages: P, limits: Limits, state: TreeState) -> Self {
        Self {
            pages,
            limits,
            now: state.applied,
            state,
            allocated: 0,
            stats: Stats::default(),
        }
    }

    // ----- reading -----

    /// The root of version `v`: the last entry of the root list with
    /// `start <= v`. cMVBT: `retrieve_root_for` (`src/mv_query/query.rs`).
    fn root_for(&self, v: Version) -> RootRef {
        let at = self.state.roots.partition_point(|root| root.start <= v);
        self.state.roots[at.saturating_sub(1)]
    }

    fn root_seen(&self, root: RootRef) -> Seen {
        let at = self.state.roots.partition_point(|r| r.start <= root.start);
        let end = self.state.roots.get(at).map_or(LIVE, |next| next.start);
        Seen {
            lo: Vec::new(),
            hi: None,
            start: root.start,
            end,
        }
    }

    async fn read(&mut self, id: PageId, seen: &Seen) -> Result<Node, Fault> {
        match self.pages.read(id).await {
            Ok(node) => Ok(node),
            Err(PageFault::Damaged) => Err(Fault::Damaged(seen.damage(id))),
            Err(PageFault::Io(error)) => Err(Fault::Io(error)),
        }
    }

    /// The leaf that holds `key` at version `v`. cMVBT:
    /// `traverse_read_key` (`src/mv_query/query.rs`), which takes the last
    /// entry whose insert version is at most `v`; with both ends stored, the
    /// one entry visible at `v` is the one.
    async fn leaf_at(&mut self, key: &[u8], v: Version) -> Result<Node, Fault> {
        let root = self.root_for(v);
        let mut seen = self.root_seen(root);
        let mut id = root.page;
        loop {
            let node = self.read(id, &seen).await?;
            let Body::Index(entries) = &node.body else {
                return Ok(node);
            };
            let entry = entries
                .iter()
                .find(|entry| entry.visible(v) && entry.holds(key))
                .ok_or_else(|| Fault::Damaged(seen.damage(id)))?;
            seen = Seen::of(entry);
            id = entry.child;
        }
    }

    /// The value of `key` at version `v`, which the caller checked is
    /// readable.
    pub(crate) async fn get(&mut self, key: &[u8], v: Version) -> Result<Option<Vec<u8>>, Fault> {
        let leaf = self.leaf_at(key, v).await?;
        let Body::Leaf(entries) = leaf.body else {
            unreachable!("leaf_at ends at a leaf")
        };
        Ok(entries
            .into_iter()
            .find(|entry| entry.key == key && entry.visible(v))
            .map(|entry| entry.value))
    }

    /// Up to `limit` pairs of `range` at version `v`, which the caller
    /// checked is readable. It keeps nothing between two calls.
    pub(crate) async fn scan(
        &mut self,
        range: &KeyRange,
        v: Version,
        limit: usize,
    ) -> Result<Page, Fault> {
        let mut page = Page::default();
        let mut from = range.start.clone();
        if limit == 0 {
            page.next = Some(from);
            return Ok(page);
        }
        loop {
            let leaf = self.leaf_at(&from, v).await?;
            let Body::Leaf(entries) = leaf.body else {
                unreachable!("leaf_at ends at a leaf")
            };
            for entry in entries {
                if entry.visible(v) && entry.key >= from && range.holds(&entry.key) {
                    page.entries.push((entry.key, entry.value));
                    if page.entries.len() == limit {
                        let last = &page.entries[limit - 1].0;
                        page.next = Some(successor(last));
                        return Ok(page);
                    }
                }
            }
            match leaf.hi {
                Some(hi) if range.end.as_ref().is_none_or(|end| hi < *end) => from = hi,
                _ => return Ok(page),
            }
        }
    }

    // ----- writing -----

    fn alloc(&mut self) -> PageId {
        self.allocated += 1;
        self.pages.alloc()
    }

    /// Apply `batch` at version `v`, above the last one applied. The caller
    /// checked the batch's sizes.
    pub(crate) async fn apply(&mut self, v: Version, batch: &Batch) -> Result<(), Fault> {
        debug_assert!(v > self.state.applied);
        self.now = v;
        self.allocated = 0;
        for op in &batch.ops {
            match op {
                Op::Put(key, value) => self.put(key, value).await?,
                Op::Clear(key) => self.delete(key).await?,
                Op::ClearRange(range) => {
                    for key in self.live_keys(range).await? {
                        self.delete(&key).await?;
                    }
                }
            }
        }
        self.state.applied = v;
        self.collect();
        Ok(())
    }

    /// Move the horizon. The caller checked `horizon <= h <= applied`.
    pub(crate) fn set_horizon(&mut self, h: Version) {
        self.state.horizon = h;
        self.trim_roots();
    }

    /// Free dead nodes that no readable version reaches: up to the pages
    /// this batch allocated, and [`GC_EXTRA`] more. cMVBT reuses the oldest
    /// node of its graveyard list at each allocation (`alloc_block`,
    /// `src/mv_block/block_handle.rs`); we free by the horizon, a bounded
    /// number per batch, with no background task.
    fn collect(&mut self) {
        let mut budget = self.allocated + GC_EXTRA;
        while budget > 0 {
            match self.state.dead.front() {
                Some(&(death, page)) if death <= self.state.horizon => {
                    self.state.dead.pop_front();
                    self.pages.free(page);
                    self.stats.collected += 1;
                    moonpool_assertions::reachable!("versioned: a dead node was freed");
                    budget -= 1;
                }
                _ => break,
            }
        }
        self.trim_roots();
    }

    /// Drop the roots of versions that are all below the horizon.
    fn trim_roots(&mut self) {
        let horizon = self.state.horizon;
        let keep_from = self
            .state
            .roots
            .windows(2)
            .take_while(|pair| pair[1].start <= horizon)
            .count();
        self.state.roots.drain(..keep_from);
    }

    /// The keys live at the last version in `range`, the batch's own writes
    /// so far included.
    async fn live_keys(&mut self, range: &KeyRange) -> Result<Vec<Vec<u8>>, Fault> {
        let mut keys = Vec::new();
        let mut from = range.start.clone();
        loop {
            let path = self.descend(&from).await?;
            let leaf = &path.last().expect("a path ends at a leaf").node;
            let Body::Leaf(entries) = &leaf.body else {
                unreachable!("a path ends at a leaf")
            };
            keys.extend(
                entries
                    .iter()
                    .filter(|entry| {
                        entry.end == LIVE && entry.key >= from && range.holds(&entry.key)
                    })
                    .map(|entry| entry.key.clone()),
            );
            match &leaf.hi {
                Some(hi) if range.end.as_ref().is_none_or(|end| hi < end) => from.clone_from(hi),
                _ => return Ok(keys),
            }
        }
    }

    /// The path of live nodes from the current root to the leaf that holds
    /// `key`. The leaf is the last step; its `slot` means nothing.
    async fn descend(&mut self, key: &[u8]) -> Result<Vec<Step>, Fault> {
        let root = *self
            .state
            .roots
            .last()
            .expect("the root list is never empty");
        let mut seen = self.root_seen(root);
        let mut id = root.page;
        let mut path = Vec::new();
        loop {
            let node = self.read(id, &seen).await?;
            let Body::Index(entries) = &node.body else {
                path.push(Step { id, node, slot: 0 });
                return Ok(path);
            };
            let slot = entries
                .iter()
                .position(|entry| entry.end == LIVE && entry.holds(key))
                .ok_or_else(|| Fault::Damaged(seen.damage(id)))?;
            seen = Seen::of(&entries[slot]);
            let child = entries[slot].child;
            path.push(Step { id, node, slot });
            id = child;
        }
    }

    async fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), Fault> {
        let mut path = self.descend(key).await?;
        let mut leaf = path.pop().expect("a path ends at a leaf");
        let now = self.now;
        let Body::Leaf(entries) = &mut leaf.node.body else {
            unreachable!("a path ends at a leaf")
        };
        if let Some(at) = entries.iter().position(|e| e.end == LIVE && e.key == key) {
            end_leaf(entries, at, leaf.node.birth, now);
        }
        let at = entries.partition_point(|e| (e.key.as_slice(), e.start) < (key, now));
        entries.insert(
            at,
            LeafEntry {
                key: key.to_vec(),
                start: now,
                end: LIVE,
                value: value.to_vec(),
            },
        );
        self.fix(path, leaf.id, leaf.node).await
    }

    async fn delete(&mut self, key: &[u8]) -> Result<(), Fault> {
        let mut path = self.descend(key).await?;
        let mut leaf = path.pop().expect("a path ends at a leaf");
        let now = self.now;
        let Body::Leaf(entries) = &mut leaf.node.body else {
            unreachable!("a path ends at a leaf")
        };
        let Some(at) = entries.iter().position(|e| e.end == LIVE && e.key == key) else {
            return Ok(());
        };
        end_leaf(entries, at, leaf.node.birth, now);
        self.fix(path, leaf.id, leaf.node).await
    }

    /// Bring the changed node `node` at `id` and its ancestors back within
    /// the rules, bottom up. cMVBT reorganizes on the way down instead
    /// (`WriteTraversal` and `Repair`, §4.2 of the paper), to spare latches;
    /// with one writer, the MVBT's bottom-up order is simpler.
    async fn fix(
        &mut self,
        mut path: Vec<Step>,
        mut id: PageId,
        mut node: Node,
    ) -> Result<(), Fault> {
        loop {
            let Some(parent) = path.pop() else {
                self.fix_root(id, node);
                return Ok(());
            };
            let fill = *self.limits.fill(node.is_leaf());
            let ok = |node: &Node, limits: &Limits| {
                node.entries_size() <= limits.capacity && node.live_size() >= fill.min_live
            };
            if ok(&node, &self.limits) {
                self.pages.write(id, node);
                return Ok(());
            }
            self.purge(&mut node);
            if ok(&node, &self.limits) {
                self.pages.write(id, node);
                return Ok(());
            }
            let (parent_id, mut parent_node) = (parent.id, parent.node);
            self.reorganize(&mut parent_node, parent.slot, id, node)
                .await?;
            id = parent_id;
            node = parent_node;
        }
    }

    /// The root changed: split it, shrink it, or write it. cMVBT:
    /// `split_root` and `merge_root` (`src/mv_tree/smo.rs`) and
    /// `unsafe_degree_root`: a root is exempt from the weak condition; an
    /// index root with one live child gives way to that child.
    fn fix_root(&mut self, id: PageId, mut node: Node) {
        let now = self.now;
        if let Body::Index(entries) = &node.body {
            let mut live = entries.iter().filter(|entry| entry.end == LIVE);
            if let (Some(only), None) = (live.next(), live.next()) {
                let child = only.child;
                self.retire(id, &node);
                self.set_root(child, node.level - 1);
                self.stats.root_shrinks += 1;
                moonpool_assertions::reachable!("versioned: the root shrank");
                return;
            }
        }
        if node.entries_size() <= self.limits.capacity {
            self.pages.write(id, node);
            return;
        }
        self.purge(&mut node);
        if node.entries_size() <= self.limits.capacity {
            self.pages.write(id, node);
            return;
        }
        let level = node.level;
        let fill = *self.limits.fill(node.is_leaf());
        let base = self.version_split(id, &node);
        let pieces = if base.1.live_size() > fill.strong_max {
            self.key_split(base.0, base.1)
        } else {
            vec![base]
        };
        if let [(only, piece)] = pieces.as_slice() {
            let only = *only;
            self.pages.write(only, piece.clone());
            self.set_root(only, level);
            return;
        }
        let entries = pieces
            .iter()
            .map(|(at, piece)| entry_of(*at, piece, now))
            .collect();
        for (at, piece) in pieces {
            self.pages.write(at, piece);
        }
        let root = self.alloc();
        self.pages.write(
            root,
            Node {
                level: level + 1,
                birth: now,
                lo: Vec::new(),
                hi: None,
                body: Body::Index(entries),
            },
        );
        self.set_root(root, level + 1);
        self.stats.root_grows += 1;
        moonpool_assertions::reachable!("versioned: the root grew");
    }

    /// Make `page` the root from the version being applied on. A root list
    /// entry of this version is replaced: the states inside a batch are not
    /// versions.
    fn set_root(&mut self, page: PageId, level: u8) {
        let now = self.now;
        let root = RootRef {
            start: now,
            page,
            level,
        };
        match self.state.roots.last_mut() {
            Some(last) if last.start == now => *last = root,
            _ => self.state.roots.push(root),
        }
    }

    /// `node` at `id` leaves the tree at the version being applied. A node
    /// born in this batch is freed at once: no version and no durable state
    /// reaches it. Any other one dies, and waits in the dead queue.
    fn retire(&mut self, id: PageId, node: &Node) {
        if node.birth == self.now {
            self.pages.free(id);
            self.stats.freed_at_once += 1;
            moonpool_assertions::reachable!(
                "versioned: a node born in its batch was freed at once"
            );
        } else {
            self.state.dead.push_back((self.now, id));
        }
    }

    /// Drop the entries that ended at or before the horizon: no readable
    /// version sees them. The prompt's rule: when a node fills up, first
    /// drop what ended at or before the horizon.
    fn purge(&mut self, node: &mut Node) {
        let horizon = self.state.horizon;
        let before = node.entries_size();
        match &mut node.body {
            Body::Leaf(entries) => entries.retain(|entry| entry.end > horizon),
            Body::Index(entries) => entries.retain(|entry| entry.end > horizon),
        }
        if node.entries_size() < before {
            self.stats.purged += 1;
            moonpool_assertions::reachable!(
                "versioned: a full node dropped what the horizon passed"
            );
        }
    }

    /// The live part of `node` as a node born at the version being applied:
    /// the node itself when it was born in this batch (the TMVBT rule: no
    /// version split inside a batch), else a copy of its live entries in a
    /// new page, and `node` dies. cMVBT: `split`, the version split branch
    /// (`src/mv_tree/smo.rs`).
    fn version_split(&mut self, id: PageId, node: &Node) -> (PageId, Node) {
        let now = self.now;
        if node.birth == now {
            return (id, node.clone());
        }
        self.state.dead.push_back((now, id));
        self.stats.version_splits += 1;
        moonpool_assertions::reachable!("versioned: a version split");
        let body = match &node.body {
            Body::Leaf(entries) => {
                Body::Leaf(entries.iter().filter(|e| e.end == LIVE).cloned().collect())
            }
            Body::Index(entries) => {
                Body::Index(entries.iter().filter(|e| e.end == LIVE).cloned().collect())
            }
        };
        let fresh = self.alloc();
        (
            fresh,
            Node {
                level: node.level,
                birth: now,
                lo: node.lo.clone(),
                hi: node.hi.clone(),
                body,
            },
        )
    }

    /// Split a node born in this batch (all its entries live) in two by
    /// bytes. The left half keeps the page. cMVBT: `split`, the key split
    /// branch (`src/mv_tree/smo.rs`), which halves by count; we halve by
    /// bytes (decision 9).
    fn key_split(&mut self, id: PageId, node: Node) -> Vec<(PageId, Node)> {
        let sizes: Vec<usize> = match &node.body {
            Body::Leaf(entries) => entries.iter().map(LeafEntry::size).collect(),
            Body::Index(entries) => entries.iter().map(IndexEntry::size).collect(),
        };
        if sizes.len() < 2 {
            return vec![(id, node)];
        }
        let total: usize = sizes.iter().sum();
        // The cut whose left bytes are closest to half, both sides non-empty.
        let mut best = 1;
        let mut left = sizes[0];
        let mut best_gap = left.abs_diff(total - left);
        for (cut, size) in sizes.iter().enumerate().take(sizes.len() - 1).skip(1) {
            left += size;
            let gap = left.abs_diff(total - left);
            if gap < best_gap {
                best_gap = gap;
                best = cut + 1;
            }
        }
        let Node {
            level,
            birth,
            lo,
            hi,
            body,
        } = node;
        let (left_body, right_body, split_key) = match body {
            Body::Leaf(mut entries) => {
                let right = entries.split_off(best);
                let key = right[0].key.clone();
                (Body::Leaf(entries), Body::Leaf(right), key)
            }
            Body::Index(mut entries) => {
                let right = entries.split_off(best);
                let key = right[0].lo.clone();
                (Body::Index(entries), Body::Index(right), key)
            }
        };
        let right_id = self.alloc();
        self.stats.key_splits += 1;
        moonpool_assertions::reachable!("versioned: a key split");
        vec![
            (
                id,
                Node {
                    level,
                    birth,
                    lo,
                    hi: Some(split_key.clone()),
                    body: left_body,
                },
            ),
            (
                right_id,
                Node {
                    level,
                    birth,
                    lo: split_key,
                    hi,
                    body: right_body,
                },
            ),
        ]
    }

    /// Reorganize the child `node` at `id`, which the entry at `slot` of
    /// `parent` names, after it overflowed or went under the weak condition
    /// and a purge did not help. Writes the new nodes, ends the old entries
    /// in `parent` and adds the new ones there. cMVBT: `on_overflow_node`,
    /// `on_underflow_node` and `merge` (`src/mv_tree/smo.rs`).
    async fn reorganize(
        &mut self,
        parent: &mut Node,
        slot: usize,
        id: PageId,
        node: Node,
    ) -> Result<(), Fault> {
        let now = self.now;
        let fill = *self.limits.fill(node.is_leaf());
        let fresh = node.birth == now;
        let (base_id, mut base) = self.version_split(id, &node);
        let live = base.live_size();
        // A node born in this batch is a plain B-tree node: split when it
        // overflows, merge when it is under the weak condition. A version
        // split node must meet the strong condition.
        let merge = if fresh {
            live < fill.min_live
        } else {
            live < fill.strong_min
        };
        let mut ended = vec![slot];
        if merge && let Some(sibling_slot) = sibling(parent, slot) {
            let Body::Index(entries) = &parent.body else {
                unreachable!("a parent is an index node")
            };
            let entry = &entries[sibling_slot];
            let (sibling_id, seen) = (entry.child, Seen::of(entry));
            let sibling = self.read(sibling_id, &seen).await?;
            let mut sibling_live = self.take_sibling(sibling_id, &sibling);
            merge_into(&mut base, &mut sibling_live);
            ended.push(sibling_slot);
            self.stats.merges += 1;
            moonpool_assertions::reachable!("versioned: a merge");
        }
        let pieces =
            if base.live_size() > fill.strong_max || base.entries_size() > self.limits.capacity {
                if ended.len() > 1 {
                    moonpool_assertions::reachable!("versioned: a merge then a key split");
                } else if fresh {
                    moonpool_assertions::reachable!(
                        "versioned: a node born in its batch split as in a plain B-tree"
                    );
                } else {
                    moonpool_assertions::reachable!("versioned: a version split then a key split");
                }
                self.key_split(base_id, base)
            } else {
                vec![(base_id, base)]
            };
        let Body::Index(entries) = &mut parent.body else {
            unreachable!("a parent is an index node")
        };
        ended.sort_unstable();
        for at in ended.into_iter().rev() {
            end_index(entries, at, parent.birth, now);
        }
        for (at, piece) in pieces {
            let entry = entry_of(at, &piece, now);
            let pos = entries
                .partition_point(|e| (e.lo.as_slice(), e.start) < (entry.lo.as_slice(), now));
            entries.insert(pos, entry);
            self.pages.write(at, piece);
        }
        Ok(())
    }

    /// The live entries of a merge sibling: the sibling itself, freed at
    /// once, when it was born in this batch; else a copy, and it dies.
    fn take_sibling(&mut self, id: PageId, node: &Node) -> Node {
        let now = self.now;
        if node.birth == now {
            self.pages.free(id);
            self.stats.freed_at_once += 1;
            moonpool_assertions::reachable!(
                "versioned: a node born in its batch was freed at once"
            );
            return node.clone();
        }
        self.state.dead.push_back((now, id));
        let mut live = node.clone();
        match &mut live.body {
            Body::Leaf(entries) => entries.retain(|e| e.end == LIVE),
            Body::Index(entries) => entries.retain(|e| e.end == LIVE),
        }
        live.birth = now;
        live
    }
}

/// The index entry for `node`, newly at `page`, from version `now` on.
fn entry_of(page: PageId, node: &Node, now: Version) -> IndexEntry {
    IndexEntry {
        lo: node.lo.clone(),
        hi: node.hi.clone(),
        start: now,
        end: LIVE,
        child: page,
    }
}

/// End the leaf entry at `at` at version `now`, in a node born at `birth`.
/// An entry that no version this node serves would see is removed: the
/// TMVBT rule for many updates at one version.
fn end_leaf(entries: &mut Vec<LeafEntry>, at: usize, birth: Version, now: Version) {
    if entries[at].start.max(birth) == now {
        entries.remove(at);
    } else {
        entries[at].end = now;
    }
}

/// [`end_leaf`] for an index entry.
fn end_index(entries: &mut Vec<IndexEntry>, at: usize, birth: Version, now: Version) {
    if entries[at].start.max(birth) == now {
        entries.remove(at);
    } else {
        entries[at].end = now;
    }
}

/// The slot of the live entry next to the live entry at `slot`: the right
/// one, else the left one. cMVBT: `compute_candidate` in `merge`
/// (`src/mv_tree/smo.rs`), which takes the live entry whose lower fence is
/// next above, else the last one.
fn sibling(parent: &Node, slot: usize) -> Option<usize> {
    let Body::Index(entries) = &parent.body else {
        unreachable!("a parent is an index node")
    };
    let me = &entries[slot];
    let live = |e: &&IndexEntry| e.end == LIVE;
    if let Some(hi) = &me.hi
        && let Some(at) = entries.iter().position(|e| live(&e) && &e.lo == hi)
    {
        return Some(at);
    }
    entries
        .iter()
        .position(|e| live(&e) && e.hi.as_deref() == Some(me.lo.as_slice()))
}

/// Join the live entries of the adjacent `other` into `base`.
fn merge_into(base: &mut Node, other: &mut Node) {
    if other.lo < base.lo {
        base.lo = std::mem::take(&mut other.lo);
    } else {
        debug_assert_eq!(base.hi.as_deref(), Some(other.lo.as_slice()));
        base.hi = other.hi.take();
    }
    match (&mut base.body, &mut other.body) {
        (Body::Leaf(mine), Body::Leaf(theirs)) => {
            mine.append(theirs);
            mine.sort_by(|a, b| (&a.key, a.start).cmp(&(&b.key, b.start)));
        }
        (Body::Index(mine), Body::Index(theirs)) => {
            mine.append(theirs);
            mine.sort_by(|a, b| (&a.lo, a.start).cmp(&(&b.lo, b.start)));
        }
        _ => unreachable!("siblings are on one level"),
    }
}

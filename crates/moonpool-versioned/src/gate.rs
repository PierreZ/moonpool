//! Phase 3, the gate: is the multiversion tree worth it?
//!
//! The baseline is a plain B+-tree whose keys are `(key, version)`, on the
//! same pages in memory, with the same node encoding: a leaf entry is a key,
//! a value and two versions (the baseline uses one, and marks a removal in
//! the other). A read at version `v` walks every entry of the range and
//! keeps, for each key, the last one at or below `v`. When a leaf overflows,
//! the baseline first drops the entries that a later entry of the same key,
//! at or below the horizon, replaced: the same chance to stay small that the
//! multiversion tree gets from its purge.
//!
//! Run it with
//! `cargo test -p moonpool-versioned --release --lib gate -- --ignored --nocapture`.

use std::collections::BTreeSet;

use futures::executor::block_on;

use crate::config::{Config, Limits};
use crate::engine::Engine;
use crate::node::{Body, IndexEntry, LIVE, LeafEntry, Node, PageId};
use crate::pages::{MemPages, Pages};
use crate::tests::Rng;
use crate::tree::Tree;
use crate::{Batch, Version};

/// The pairs that a full scan returns.
type Pairs = Vec<(Vec<u8>, Vec<u8>)>;

/// The `end` of a baseline entry that is a removal.
const REMOVED: Version = 0;

/// A composite key: the key, then the version, both big-endian. The gate's
/// keys all have one length, so the bytes sort as `(key, version)`.
fn composite(key: &[u8], version: Version) -> Vec<u8> {
    let mut out = key.to_vec();
    out.extend_from_slice(&version.to_be_bytes());
    out
}

/// The baseline: a B+-tree of `(key, version)` on [`MemPages`].
struct Baseline {
    pages: MemPages,
    limits: Limits,
    root: PageId,
    horizon: Version,
    key_len: usize,
}

impl Baseline {
    fn new(limits: Limits, key_len: usize) -> Self {
        let mut pages = MemPages::default();
        let root = pages.alloc();
        pages.write(root, Node::leaf(0, Vec::new(), None));
        Self {
            pages,
            limits,
            root,
            horizon: 0,
            key_len,
        }
    }

    fn read(&mut self, id: PageId) -> Node {
        block_on(self.pages.read(id)).expect("pages in memory")
    }

    fn write(&mut self, key: &[u8], version: Version, value: Option<&[u8]>) {
        let entry = LeafEntry {
            key: composite(key, version),
            start: version,
            end: if value.is_some() { LIVE } else { REMOVED },
            value: value.unwrap_or_default().to_vec(),
        };
        // Descend, keeping the path.
        let mut path: Vec<(PageId, Node, usize)> = Vec::new();
        let mut id = self.root;
        let mut node = self.read(id);
        while let Body::Index(entries) = &node.body {
            let slot = entries
                .iter()
                .rposition(|e| e.lo <= entry.key)
                .expect("the first child starts at the empty key");
            let child = entries[slot].child;
            path.push((id, node, slot));
            id = child;
            node = self.read(id);
        }
        let Body::Leaf(entries) = &mut node.body else {
            unreachable!("a descent ends at a leaf")
        };
        // A later write of one key at one version replaces the earlier one.
        let at = entries.partition_point(|e| e.key < entry.key);
        if entries.get(at).is_some_and(|e| e.key == entry.key) {
            entries[at] = entry;
        } else {
            entries.insert(at, entry);
        }
        // Split up the path while a node overflows.
        loop {
            if node.entries_size() > self.limits.capacity && node.is_leaf() {
                self.purge(&mut node);
            }
            if node.entries_size() <= self.limits.capacity {
                self.pages.write(id, node);
                return;
            }
            let (left, right) = split(node);
            let right_id = self.pages.alloc();
            let right_entry = IndexEntry {
                lo: right.lo.clone(),
                hi: right.hi.clone(),
                start: 0,
                end: LIVE,
                child: right_id,
            };
            let left_entry = IndexEntry {
                lo: left.lo.clone(),
                hi: left.hi.clone(),
                start: 0,
                end: LIVE,
                child: id,
            };
            let level = left.level;
            self.pages.write(id, left);
            self.pages.write(right_id, right);
            if let Some((parent_id, mut parent, slot)) = path.pop() {
                let Body::Index(entries) = &mut parent.body else {
                    unreachable!("a parent is an index node")
                };
                entries[slot] = left_entry;
                entries.insert(slot + 1, right_entry);
                id = parent_id;
                node = parent;
            } else {
                let root = self.pages.alloc();
                self.pages.write(
                    root,
                    Node {
                        level: level + 1,
                        birth: 0,
                        lo: Vec::new(),
                        hi: None,
                        body: Body::Index(vec![left_entry, right_entry]),
                    },
                );
                self.root = root;
                return;
            }
        }
    }

    /// Drop the entries that a later entry of the same key, in the same leaf
    /// and at or below the horizon, replaced. A removal stays: an older entry
    /// of its key can be in the leaf before.
    fn purge(&self, node: &mut Node) {
        let Body::Leaf(entries) = &mut node.body else {
            return;
        };
        let horizon = self.horizon;
        let key_len = self.key_len;
        let mut keep = vec![true; entries.len()];
        for at in 0..entries.len() {
            let next = entries.get(at + 1);
            let same_key = next.is_some_and(|n| n.key[..key_len] == entries[at].key[..key_len]);
            if same_key && next.is_some_and(|n| n.start <= horizon) {
                keep[at] = false;
            }
        }
        let mut flags = keep.into_iter();
        entries.retain(|_| flags.next().unwrap_or(true));
    }

    /// Read every pair at version `v`, in key order. [`MemPages`] counts
    /// the pages it reads.
    fn scan_all(&mut self, v: Version) -> Pairs {
        let mut found = Vec::new();
        let mut todo = vec![self.root];
        // The newest entry at or below `v` of the key being read.
        let mut last: Option<LeafEntry> = None;
        let key_len = self.key_len;
        let flush = |last: Option<LeafEntry>, found: &mut Vec<_>| {
            if let Some(entry) = last.filter(|e| e.end != REMOVED) {
                found.push((entry.key[..key_len].to_vec(), entry.value));
            }
        };
        // A depth-first walk in key order: children pushed right to left.
        while let Some(id) = todo.pop() {
            match self.read(id).body {
                Body::Index(entries) => todo.extend(entries.iter().rev().map(|e| e.child)),
                Body::Leaf(entries) => {
                    for entry in entries {
                        if last
                            .as_ref()
                            .is_some_and(|l| l.key[..key_len] != entry.key[..key_len])
                        {
                            flush(last.take(), &mut found);
                        }
                        if entry.start <= v {
                            last = Some(entry);
                        }
                    }
                }
            }
        }
        flush(last, &mut found);
        found
    }
}

/// Split a node in two by bytes; the left half keeps the page.
fn split(node: Node) -> (Node, Node) {
    let Node {
        level,
        birth,
        lo,
        hi,
        body,
    } = node;
    match body {
        Body::Leaf(mut entries) => {
            let cut = half(&entries.iter().map(LeafEntry::size).collect::<Vec<_>>());
            let right = entries.split_off(cut);
            let key = right[0].key.clone();
            (
                Node {
                    level,
                    birth,
                    lo,
                    hi: Some(key.clone()),
                    body: Body::Leaf(entries),
                },
                Node {
                    level,
                    birth,
                    lo: key,
                    hi,
                    body: Body::Leaf(right),
                },
            )
        }
        Body::Index(mut entries) => {
            let cut = half(&entries.iter().map(IndexEntry::size).collect::<Vec<_>>());
            let right = entries.split_off(cut);
            let key = right[0].lo.clone();
            (
                Node {
                    level,
                    birth,
                    lo,
                    hi: Some(key.clone()),
                    body: Body::Index(entries),
                },
                Node {
                    level,
                    birth,
                    lo: key,
                    hi,
                    body: Body::Index(right),
                },
            )
        }
    }
}

/// The cut whose left bytes are closest to half, both sides non-empty.
fn half(sizes: &[usize]) -> usize {
    let total: usize = sizes.iter().sum();
    let mut best = 1;
    let mut left = 0;
    let mut gap = usize::MAX;
    for (at, size) in sizes.iter().enumerate().take(sizes.len() - 1) {
        left += size;
        let g = left.abs_diff(total - left);
        if g < gap {
            gap = g;
            best = at + 1;
        }
    }
    best
}

/// Pages that a multiversion scan reads, each once.
fn mvbt_scan_pages(engine: &mut Engine<CountingPages>, v: Version) -> (u64, Pairs) {
    engine.tree.pages.read_set.clear();
    let mut found = Vec::new();
    let mut next = Some(Vec::new());
    while let Some(start) = next {
        let page = block_on(engine.scan(start.., v, 1_000)).expect("scan");
        found.extend(page.entries);
        next = page.next;
    }
    (engine.tree.pages.read_set.len() as u64, found)
}

/// [`MemPages`] that also remembers which pages were read.
#[derive(Default)]
struct CountingPages {
    inner: MemPages,
    read_set: BTreeSet<PageId>,
    written: BTreeSet<PageId>,
}

impl Pages for CountingPages {
    fn read(&mut self, id: PageId) -> impl Future<Output = Result<Node, crate::pages::PageFault>> {
        self.read_set.insert(id);
        self.inner.read(id)
    }
    fn write(&mut self, id: PageId, node: Node) {
        self.written.insert(id);
        self.inner.write(id, node);
    }
    fn alloc(&mut self) -> PageId {
        self.inner.alloc()
    }
    fn free(&mut self, id: PageId) {
        self.inner.free(id);
    }
    fn allocated(&self) -> Vec<PageId> {
        self.inner.allocated()
    }
}

/// The result of one workload.
#[derive(Debug)]
struct Row {
    skewed: bool,
    per_key: u64,
    mvbt_scan: [u64; 3],
    base_scan: [u64; 3],
    mvbt_space: usize,
    base_space: usize,
    mvbt_writes: f64,
    base_writes: f64,
}

/// One workload: `keys` keys loaded at version 1, then batches of `batch`
/// overwrites (one in twenty a removal, put back later), with the horizon
/// `window` batches behind, where `window` gives `per_key` versions of each
/// key on average.
#[expect(clippy::cast_precision_loss, reason = "page counts are small")]
fn workload(skewed: bool, per_key: u64) -> Row {
    let config = Config::default();
    let limits = Limits::new(&config).expect("the default configuration");
    let keys: u64 = 2_000;
    let batch_len: u64 = 50;
    let window = per_key * keys / batch_len;
    let mut rng = Rng::new(per_key * 2 + u64::from(skewed));
    let key_of = |k: u64| k.to_be_bytes().to_vec();
    let mut mvbt = Engine::new(Tree::create(CountingPages::default(), limits, 0));
    let mut base = Baseline::new(limits, 8);
    let mut load = Batch::new();
    for k in 0..keys {
        load.put(key_of(k), vec![0; 16]);
        base.write(&key_of(k), 1, Some(&[0; 16]));
    }
    block_on(mvbt.apply(1, &load)).expect("load");
    let total = 2 * window + 200;
    let measured_from = total - window;
    let (mut mvbt_written, mut base_written) = (0_u64, 0_u64);
    for version in 2..=total {
        mvbt.tree.pages.written.clear();
        base.pages.written.clear();
        let mut batch = Batch::new();
        for _ in 0..batch_len {
            // Skewed: four writes in five go to the first fifth of the keys.
            let k = if skewed && rng.chance(80) {
                rng.below(keys / 5)
            } else {
                rng.below(keys)
            };
            let value = vec![u8::try_from(version % 251).expect("a byte"); 8 + rng.below_usize(17)];
            if rng.chance(5) {
                batch.clear(key_of(k));
                base.write(&key_of(k), version, None);
            } else {
                batch.put(key_of(k), value.clone());
                base.write(&key_of(k), version, Some(&value));
            }
        }
        block_on(mvbt.apply(version, &batch)).expect("apply");
        let horizon = version.saturating_sub(window).max(1);
        mvbt.set_horizon(horizon).expect("horizon");
        base.horizon = horizon;
        // Both trees agree at the horizon, now and then during the run,
        // where a purge one version too early shows.
        if version % 97 == 0 {
            let (_, found) = mvbt_scan_pages(&mut mvbt, horizon);
            assert!(
                found == base.scan_all(horizon),
                "the trees disagree at the horizon {horizon}"
            );
        }
        if version >= measured_from {
            mvbt_written += mvbt.tree.pages.written.len() as u64;
            base_written += base.pages.written.len() as u64;
        }
    }
    let applied = mvbt.applied();
    let horizon = mvbt.horizon();
    let versions = [horizon, horizon + (applied - horizon) / 2, applied];
    let mut mvbt_scan = [0; 3];
    let mut base_scan = [0; 3];
    for (at, &v) in versions.iter().enumerate() {
        let (pages, found) = mvbt_scan_pages(&mut mvbt, v);
        base.pages.reads = 0;
        // A full scan of the baseline reads each page of the tree once.
        let base_found = base.scan_all(v);
        assert!(found == base_found, "the trees disagree at version {v}");
        mvbt_scan[at] = pages;
        base_scan[at] = base.pages.reads;
    }
    block_on(mvbt.check_invariants()).expect("invariants");
    let batches = (total - measured_from + 1) as f64;
    Row {
        skewed,
        per_key,
        mvbt_scan,
        base_scan,
        mvbt_space: mvbt.tree.pages.inner.in_use(),
        base_space: base.pages.in_use(),
        mvbt_writes: mvbt_written as f64 / batches,
        base_writes: base_written as f64 / batches,
    }
}

#[test]
#[ignore = "the gate of phase 3: run it in release mode, it takes a minute"]
fn gate() {
    println!(
        "| workload | versions per key | full scan pages, oldest / middle / latest (tree; baseline) | pages in use (tree; baseline) | pages written per batch (tree; baseline) |"
    );
    println!("|---|---|---|---|---|");
    let mut rows = Vec::new();
    for skewed in [false, true] {
        for per_key in [1, 10, 100] {
            let row = workload(skewed, per_key);
            println!(
                "| {} | {} | {:?}; {:?} | {}; {} | {:.1}; {:.1} |",
                if row.skewed { "skewed" } else { "uniform" },
                row.per_key,
                row.mvbt_scan,
                row.base_scan,
                row.mvbt_space,
                row.base_space,
                row.mvbt_writes,
                row.base_writes
            );
            rows.push(row);
        }
    }
    // Pierre's bar, with 100 versions per key: an old scan reads at most a
    // fifth of the baseline's pages, and the tree takes at most three times
    // its space.
    for row in rows.iter().filter(|row| row.per_key == 100) {
        assert!(5 * row.mvbt_scan[0] <= row.base_scan[0], "{row:?}");
        assert!(row.mvbt_space <= 3 * row.base_space, "{row:?}");
    }
}

//! `check_invariants`: the structure rules, checked over every readable
//! version. For tests and simulations: it reads every page that a readable
//! version reaches.

use std::collections::BTreeSet;

use crate::Version;
use crate::node::{Body, Node, PageId, cmp_hi};
use crate::pages::Pages;
use crate::tree::Tree;

/// A broken rule, or a page the check could not read.
#[derive(Debug, thiserror::Error)]
pub enum CheckError {
    /// A rule of the structure does not hold.
    #[error("invariant broken: {0}")]
    Broken(String),
    /// A page could not be read.
    #[error("the check could not read a page: {0}")]
    Unreadable(String),
}

/// A page to visit, with what its parent says of it.
struct Visit {
    page: PageId,
    lo: Vec<u8>,
    hi: Option<Vec<u8>>,
    level: u8,
    /// The versions that reach the page this way, clipped to the readable
    /// ones: `from <= v < to`.
    from: Version,
    to: Version,
    /// `Some(start)`: a child, born at `start`. `None`: a root.
    birth: Option<Version>,
}

macro_rules! broken {
    ($($arg:tt)*) => {
        return Err(CheckError::Broken(format!($($arg)*)))
    };
}

impl<P: Pages> Tree<P> {
    /// Check every rule of the design note, "The checker".
    pub(crate) async fn check_invariants(&mut self) -> Result<(), CheckError> {
        let horizon = self.state.horizon;
        let end = self.state.applied + 1;
        let roots = self.state.roots.clone();
        if roots.is_empty() {
            broken!("the root list is empty");
        }
        if roots[0].start > horizon {
            broken!("no root serves the horizon {horizon}");
        }
        for pair in roots.windows(2) {
            if pair[0].start >= pair[1].start {
                broken!("the root list is not in version order");
            }
        }
        let mut todo = Vec::new();
        for (i, root) in roots.iter().enumerate() {
            let to = roots.get(i + 1).map_or(end, |next| next.start).min(end);
            let from = root.start.max(horizon);
            if from < to {
                todo.push(Visit {
                    page: root.page,
                    lo: Vec::new(),
                    hi: None,
                    level: root.level,
                    from,
                    to,
                    birth: None,
                });
            }
        }
        let mut seen = BTreeSet::new();
        let mut reached = BTreeSet::new();
        while let Some(visit) = todo.pop() {
            if !seen.insert((visit.page, visit.from, visit.to)) {
                continue;
            }
            reached.insert(visit.page);
            let node = self.read_for_check(visit.page).await?;
            self.check_node(&visit, &node, &mut todo)?;
        }
        // No freed page is reached, and nothing leaks.
        let allocated: BTreeSet<PageId> = self.pages.allocated().into_iter().collect();
        let mut queued = BTreeSet::new();
        let mut last_death = 0;
        for &(death, page) in &self.state.dead {
            if death < last_death {
                broken!("the dead queue is not in death order");
            }
            last_death = death;
            if !queued.insert(page) {
                broken!("page {page} is queued twice");
            }
            if !allocated.contains(&page) {
                broken!("dead page {page} is free");
            }
        }
        for page in &reached {
            if !allocated.contains(page) {
                broken!("page {page} is free and a readable version reaches it");
            }
        }
        for page in &allocated {
            if !reached.contains(page) && !queued.contains(page) {
                broken!("page {page} leaks: no readable version reaches it, and it is not queued");
            }
        }
        Ok(())
    }

    async fn read_for_check(&mut self, page: PageId) -> Result<Node, CheckError> {
        self.pages
            .read(page)
            .await
            .map_err(|fault| CheckError::Unreadable(format!("page {page}: {fault:?}")))
    }

    fn check_node(
        &self,
        visit: &Visit,
        node: &Node,
        todo: &mut Vec<Visit>,
    ) -> Result<(), CheckError> {
        let page = visit.page;
        Self::check_header(visit, node)?;
        if node.size() > self.limits.page_size {
            broken!("page {page} takes {} bytes", node.size());
        }
        // The versions where something changes in this node.
        let mut versions = BTreeSet::from([visit.from]);
        let mut add = |start: Version, end: Version| {
            for v in [start, end] {
                if visit.from < v && v < visit.to {
                    versions.insert(v);
                }
            }
        };
        let in_node =
            |key: &[u8]| key >= node.lo.as_slice() && node.hi.as_deref().is_none_or(|hi| key < hi);
        match &node.body {
            Body::Leaf(entries) => {
                if node.level != 0 {
                    broken!("leaf page {page} on level {}", node.level);
                }
                for pair in entries.windows(2) {
                    if (&pair[0].key, pair[0].start) >= (&pair[1].key, pair[1].start) {
                        broken!("page {page}: leaf entries out of order");
                    }
                }
                for entry in entries {
                    if !in_node(&entry.key) {
                        broken!("page {page}: key {:?} out of the node's range", entry.key);
                    }
                    if entry.start >= entry.end {
                        broken!("page {page}: an empty version range");
                    }
                    add(entry.start, entry.end);
                }
            }
            Body::Index(entries) => {
                if node.level == 0 {
                    broken!("index page {page} on level 0");
                }
                for pair in entries.windows(2) {
                    if (&pair[0].lo, pair[0].start) >= (&pair[1].lo, pair[1].start) {
                        broken!("page {page}: index entries out of order");
                    }
                }
                for entry in entries {
                    if !in_node(&entry.lo)
                        || cmp_hi(entry.hi.as_deref(), node.hi.as_deref()).is_gt()
                    {
                        broken!("page {page}: a child's range is out of the node's range");
                    }
                    if entry.start >= entry.end {
                        broken!("page {page}: an empty version range");
                    }
                    add(entry.start, entry.end);
                    // Follow the entry for the readable versions it serves here.
                    let from = entry.start.max(visit.from);
                    let to = entry.end.min(visit.to);
                    if from < to {
                        todo.push(Visit {
                            page: entry.child,
                            lo: entry.lo.clone(),
                            hi: entry.hi.clone(),
                            level: node.level - 1,
                            from,
                            to,
                            birth: Some(entry.start),
                        });
                    }
                }
            }
        }
        self.check_versions(page, node, &versions)
    }

    /// At each version where something changes in `node`: a key at most
    /// once in a leaf, the children of an index node cover its keys once,
    /// and a node that is not the root meets the weak version condition.
    fn check_versions(
        &self,
        page: PageId,
        node: &Node,
        versions: &BTreeSet<Version>,
    ) -> Result<(), CheckError> {
        let fill = self.limits.fill(node.is_leaf());
        for &v in versions {
            match &node.body {
                Body::Leaf(entries) => {
                    let mut keys = entries.iter().filter(|e| e.visible(v)).map(|e| &e.key);
                    if let Some(mut last) = keys.next() {
                        for key in keys {
                            if key <= last {
                                broken!("page {page}: two entries of key {key:?} at version {v}");
                            }
                            last = key;
                        }
                    }
                }
                Body::Index(entries) => {
                    // The children cover the node's keys once: no gap, no overlap.
                    let mut at = Some(node.lo.clone());
                    for entry in entries.iter().filter(|e| e.visible(v)) {
                        if at.as_ref() != Some(&entry.lo) {
                            broken!(
                                "page {page}: a gap or an overlap at {:?}, version {v}",
                                entry.lo
                            );
                        }
                        at.clone_from(&entry.hi);
                    }
                    if at != node.hi {
                        broken!(
                            "page {page}: the children end at {at:?}, not {:?}, version {v}",
                            node.hi
                        );
                    }
                }
            }
            let root = self.root_at(v);
            if root != page && node.visible_size(v) < fill.min_live {
                broken!(
                    "page {page}: {} live bytes at version {v}, under {}",
                    node.visible_size(v),
                    fill.min_live
                );
            }
        }
        Ok(())
    }

    /// The node is what its parent says: its keys, its level, its birth.
    fn check_header(visit: &Visit, node: &Node) -> Result<(), CheckError> {
        let page = visit.page;
        if node.lo != visit.lo || node.hi != visit.hi {
            broken!(
                "page {page} holds {:?}..{:?}, its parent says {:?}..{:?}",
                node.lo,
                node.hi,
                visit.lo,
                visit.hi
            );
        }
        if node.level != visit.level {
            broken!(
                "page {page} is on level {}, its parent says {}",
                node.level,
                visit.level
            );
        }
        match visit.birth {
            Some(start) if node.birth != start => {
                broken!(
                    "page {page} was born at {}, its entry starts at {start}",
                    node.birth
                )
            }
            None if node.birth > visit.from => {
                broken!(
                    "root page {page} was born at {}, after {}",
                    node.birth,
                    visit.from
                )
            }
            _ => {}
        }
        Ok(())
    }

    fn root_at(&self, v: Version) -> PageId {
        let at = self.state.roots.partition_point(|root| root.start <= v);
        self.state.roots[at.saturating_sub(1)].page
    }
}

//! # moonpool-health
//!
//! A shared health object: each part of a system says if it is settled.
//!
//! A system that heals itself knows if it still has something to do. [`Health`]
//! is the place where it says so. Each part holds one handle and sets its own
//! [`State`]. A reader takes one [`Report`] for the whole tree: the worst state,
//! and each open item with its path. The same value serves an operator in
//! production and a test that waits for a healthy system.
//!
//! The object is plain memory. It does no I/O, reads no clock, draws no random
//! number and needs no runtime. The crate has no dependency, so the pure core of a
//! production system can hold a [`Health`].
//!
//! ```
//! use moonpool_health::{Health, State};
//!
//! let machine = Health::new("machine-3");
//! machine.settled();
//!
//! let replica = machine.child("replica");
//! replica.working("replica behind", "1200 of 1500");
//!
//! let report = machine.report();
//! assert_eq!(report.state, State::Working);
//! assert_eq!(
//!     report.to_string(),
//!     "working\n  machine-3/replica: working: replica behind (1200 of 1500)"
//! );
//!
//! replica.settled();
//! assert_eq!(machine.report().state, State::Settled);
//! ```
//!
//! # Rules of use
//!
//! 1. Each part sets its own state from its own facts. No part guesses the state
//!    of another part.
//! 2. Work that the system plans for later is [`State::Working`].
//! 3. Periodic work is not open work. A scrub that runs is [`State::Settled`].
//!    Damage that the scrub found, and that is not repaired, is
//!    [`State::Working`].
//! 4. [`State::Stuck`] means that the system needs help.
//! 5. A drop closes the part and all its children. The one who owns a list answers
//!    for what is missing in it, with its own state.
//! 6. The object is no reason for a new timer: a reader waits with
//!    [`Health::changed`].
//!
//! # Who owns what
//!
//! A part lives as long as one clone of its handle. The tree does not keep a part
//! alive, and a handle does not keep its parent alive. A reader that holds a clone
//! therefore keeps that part open: give a reader the top, not a part that must
//! close.
//!
//! A part also leaves the tree when its parent closes, or when another part takes
//! its name. A handle that is still held then works on alone: it is the top of its
//! own small tree, with the parts below it and with the path that it had. Nothing
//! that it does reaches the tree that it left.

#![deny(missing_docs)]
#![deny(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

/// The `what` of a part that did not report yet.
const DID_NOT_REPORT: &str = "did not report yet";

/// The state of one part of a system.
///
/// The order is `Settled < Working < Stuck`: the largest state is the worst one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    /// Nothing to repair, nothing in flight, nothing planned.
    Settled,
    /// Open work that this part does alone, now or later.
    Working,
    /// Open work that this part cannot close alone.
    Stuck,
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Settled => "settled",
            Self::Working => "working",
            Self::Stuck => "stuck",
        })
    }
}

/// One part that is not [`State::Settled`], in a [`Report`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Open {
    /// The names from the top of the tree to the part, joined with `/`.
    pub path: String,
    /// [`State::Working`] or [`State::Stuck`].
    pub state: State,
    /// The kind of the open work: a name that does not change, such as
    /// `"replica behind"`.
    pub what: &'static str,
    /// The details for a person, such as `"1200 of 1500"`.
    pub detail: String,
}

/// What a part and all the parts below it say at one moment.
///
/// `Display` writes the state on the first line, then one line for each open item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// The worst state of the part and of all the parts below it.
    pub state: State,
    /// One item for each part that is not [`State::Settled`], sorted by path.
    pub open: Vec<Open>,
    /// Goes up at each change of the part or of a part below it: a new state, a
    /// part that opens, a part that closes. Two reports of one part with the same
    /// version are equal, with no change between them. A version is never 0.
    pub version: u64,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.state)?;
        for open in &self.open {
            write!(f, "\n  {}: {}: {}", open.path, open.state, open.what)?;
            if !open.detail.is_empty() {
                write!(f, " ({})", open.detail)?;
            }
        }
        Ok(())
    }
}

/// The handle of one part of a system, in a tree of parts.
///
/// All clones are the same part. When the last clone drops, the part closes: it
/// leaves the tree with all its children. See the [crate] documentation for
/// the rules of use.
#[derive(Clone)]
pub struct Health {
    part: Arc<Handle>,
}

impl Health {
    /// The top of a new tree, for example one for each machine.
    ///
    /// It is a part like the others: it is [`State::Working`] with the item "did
    /// not report yet" until it says its own state.
    #[must_use = "a part closes when its last handle drops"]
    pub fn new(name: impl Into<String>) -> Self {
        let mut tree = Tree::default();
        let id = tree.open(name.into(), None);
        Self {
            part: Arc::new(Handle {
                tree: Arc::new(Mutex::new(tree)),
                id,
            }),
        }
    }

    /// Opens a part below this one.
    ///
    /// The new part is [`State::Working`] with the item "did not report yet":
    /// silence is never [`State::Settled`].
    ///
    /// When a part with this name is already open here, the new part takes its
    /// place, as for a task that starts again. The old part leaves the tree with
    /// all its children, and its handles reach the tree no more.
    #[must_use = "a part closes when its last handle drops"]
    pub fn child(&self, name: impl Into<String>) -> Self {
        let name = name.into();
        let id = self.part.change(|tree| {
            let parent = self.part.id;
            let path = format!("{}/{name}", tree.part(parent).path);
            let id = tree.open(path.clone(), Some(parent));
            if let Some(old) = tree.part(parent).children.insert(path, id) {
                tree.part(old).parent = None;
            }
            (id, tree.changed(parent))
        });
        Self {
            part: Arc::new(Handle {
                tree: Arc::clone(&self.part.tree),
                id,
            }),
        }
    }

    /// This part has nothing to repair, nothing in flight and nothing planned.
    pub fn settled(&self) {
        self.set(State::Settled, "", String::new());
    }

    /// This part has open work that it does alone, now or later.
    ///
    /// `what` names the kind of work and does not change while the work advances.
    /// `detail` is for a person.
    pub fn working(&self, what: &'static str, detail: impl Into<String>) {
        self.set(State::Working, what, detail.into());
    }

    /// This part has open work that it cannot close alone: the system needs help.
    ///
    /// `what` and `detail` are as for [`working`](Self::working).
    pub fn stuck(&self, what: &'static str, detail: impl Into<String>) {
        self.set(State::Stuck, what, detail.into());
    }

    /// What this part and all the parts below it say now.
    #[must_use]
    pub fn report(&self) -> Report {
        self.part.lock().report(self.part.id)
    }

    /// Waits until the version of this part's report is not `seen`.
    ///
    /// It returns at once when the version is already another one, so no change is
    /// lost between a [`report`](Self::report) and this call:
    ///
    /// ```
    /// # use moonpool_health::{Health, State};
    /// async fn wait_until_settled(health: &Health) {
    ///     let mut report = health.report();
    ///     while report.state != State::Settled {
    ///         health.changed(report.version).await;
    ///         report = health.report();
    ///     }
    /// }
    /// ```
    pub async fn changed(&self, seen: u64) {
        Changed {
            part: &self.part,
            seen,
            waiter: None,
        }
        .await;
    }

    fn set(&self, state: State, what: &'static str, detail: String) {
        self.part.change(|tree| {
            let part = tree.part(self.part.id);
            if (part.state, part.what, &part.detail) == (state, what, &detail) {
                return ((), Vec::new());
            }
            part.state = state;
            part.what = what;
            part.detail = detail;
            ((), tree.changed(self.part.id))
        });
    }
}

/// Shows the path of the part, so that a type that holds a handle can derive `Debug`.
impl fmt::Debug for Health {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.part.lock().part(self.part.id).path.clone();
        f.debug_tuple("Health").field(&path).finish()
    }
}

/// What the clones of one [`Health`] share. Its drop closes the part.
///
/// The tree holds ids and no handle, so there is no reference cycle.
struct Handle {
    tree: Arc<Mutex<Tree>>,
    id: u64,
}

impl Handle {
    fn lock(&self) -> MutexGuard<'_, Tree> {
        self.tree
            .lock()
            .expect("health tree poisoned: prior task panicked")
    }

    /// Runs `change` on the tree, then wakes the wakers that it returns.
    ///
    /// A waker can run or drop any code, also code that uses this tree. So no waker
    /// is woken or dropped while the lock is held.
    fn change<T>(&self, change: impl FnOnce(&mut Tree) -> (T, Vec<Waker>)) -> T {
        let (value, wakers) = change(&mut self.lock());
        for waker in wakers {
            waker.wake();
        }
        value
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.change(|tree| ((), tree.close(self.id)));
    }
}

/// The parts of a tree, and those that left it and still have a handle.
///
/// Each part here has exactly one live [`Handle`].
#[derive(Default)]
struct Tree {
    parts: BTreeMap<u64, Part>,
    /// The last id given to a part or to a waiter.
    last_id: u64,
}

struct Part {
    path: String,
    /// `None` for a top, and for a part that left the tree.
    parent: Option<u64>,
    /// The open parts below this one, by path.
    children: BTreeMap<String, u64>,
    state: State,
    what: &'static str,
    detail: String,
    version: u64,
    /// The wakers of the [`Changed`] futures that wait on this part.
    waiters: BTreeMap<u64, Waker>,
}

impl Tree {
    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    fn part(&mut self, id: u64) -> &mut Part {
        self.parts
            .get_mut(&id)
            .expect("a part is in the tree as long as its handle")
    }

    fn open(&mut self, path: String, parent: Option<u64>) -> u64 {
        let id = self.next_id();
        self.parts.insert(
            id,
            Part {
                path,
                parent,
                children: BTreeMap::new(),
                state: State::Working,
                what: DID_NOT_REPORT,
                detail: String::new(),
                version: 1,
                waiters: BTreeMap::new(),
            },
        );
        id
    }

    /// Takes a part out of the tree, and its children with it.
    fn close(&mut self, id: u64) -> Vec<Waker> {
        let wakers = self.changed(id);
        if let Some(part) = self.parts.remove(&id) {
            for child in part.children.into_values() {
                self.part(child).parent = None;
            }
            if let Some(parent) = part.parent {
                self.part(parent).children.remove(&part.path);
            }
        }
        wakers
    }

    /// Gives a new version to a part and to each part above it. Returns the wakers
    /// of those that wait for it.
    fn changed(&mut self, id: u64) -> Vec<Waker> {
        let mut wakers = Vec::new();
        let mut next = Some(id);
        while let Some(id) = next {
            let part = self.part(id);
            part.version += 1;
            wakers.extend(std::mem::take(&mut part.waiters).into_values());
            next = part.parent;
        }
        wakers
    }

    fn report(&mut self, id: u64) -> Report {
        let mut report = Report {
            state: State::Settled,
            open: Vec::new(),
            version: self.part(id).version,
        };
        let mut left = vec![id];
        while let Some(id) = left.pop() {
            let part = self.part(id);
            left.extend(part.children.values());
            report.state = report.state.max(part.state);
            if part.state != State::Settled {
                report.open.push(Open {
                    path: part.path.clone(),
                    state: part.state,
                    what: part.what,
                    detail: part.detail.clone(),
                });
            }
        }
        report.open.sort_by(|a, b| a.path.cmp(&b.path));
        report
    }
}

/// The future of [`Health::changed`].
struct Changed<'a> {
    part: &'a Handle,
    seen: u64,
    /// The key of this future in [`Part::waiters`], once it waited.
    waiter: Option<u64>,
}

impl Future for Changed<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let waker = cx.waker().clone();
        let part = self.part;
        let mut tree = part.lock();
        if tree.part(part.id).version != self.seen {
            return Poll::Ready(());
        }
        let waiter = *self.waiter.get_or_insert_with(|| tree.next_id());
        let old = tree.part(part.id).waiters.insert(waiter, waker);
        // The old waker drops after the lock: see `Handle::change`.
        drop(tree);
        drop(old);
        Poll::Pending
    }
}

impl Drop for Changed<'_> {
    fn drop(&mut self) {
        if let Some(waiter) = self.waiter {
            let old = self.part.lock().part(self.part.id).waiters.remove(&waiter);
            // The lock is free here: see `Handle::change`.
            drop(old);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;

    use super::*;

    /// A waker that counts, and that reads the tree when it is woken and when it is
    /// dropped: it hangs when one of the two happens under the lock.
    struct Reader {
        health: Health,
        wakes: AtomicUsize,
    }

    impl Reader {
        fn new(health: &Health) -> Arc<Self> {
            Arc::new(Self {
                health: health.clone(),
                wakes: AtomicUsize::new(0),
            })
        }

        fn wakes(&self) -> usize {
            self.wakes.load(Ordering::SeqCst)
        }
    }

    impl Wake for Reader {
        fn wake(self: Arc<Self>) {
            let _ = self.health.report();
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Drop for Reader {
        fn drop(&mut self) {
            let _ = self.health.report();
        }
    }

    fn poll(future: Pin<&mut impl Future<Output = ()>>, reader: &Arc<Reader>) -> Poll<()> {
        future.poll(&mut Context::from_waker(&Waker::from(Arc::clone(reader))))
    }

    fn settled(name: &str) -> Health {
        let health = Health::new(name);
        health.settled();
        health
    }

    fn paths(health: &Health) -> Vec<String> {
        let report = health.report();
        report.open.into_iter().map(|open| open.path).collect()
    }

    fn silent(path: &str) -> Open {
        Open {
            path: path.to_owned(),
            state: State::Working,
            what: "did not report yet",
            detail: String::new(),
        }
    }

    #[test]
    fn a_new_part_is_working_until_it_reports() {
        let top = Health::new("m");
        assert_eq!(top.report().state, State::Working);
        assert_eq!(top.report().open, [silent("m")]);

        top.settled();
        assert_eq!(top.report().state, State::Settled);
        assert_eq!(top.report().open, []);

        let _child = top.child("a");
        assert_eq!(top.report().state, State::Working);
        assert_eq!(top.report().open, [silent("m/a")]);
    }

    #[test]
    fn the_worst_state_wins() {
        assert!(State::Settled < State::Working && State::Working < State::Stuck);

        let top = settled("m");
        let (a, b) = (top.child("a"), top.child("b"));
        let deep = a.child("deep");
        a.settled();
        b.working("copy", "");
        deep.settled();
        assert_eq!(top.report().state, State::Working);

        deep.stuck("no quorum", "1 of 3");
        assert_eq!(top.report().state, State::Stuck);
        assert_eq!(a.report().state, State::Stuck);
        assert_eq!(b.report().state, State::Working);

        deep.settled();
        b.settled();
        assert_eq!(top.report().state, State::Settled);
    }

    #[test]
    fn open_items_have_a_full_path_and_are_sorted_by_it() {
        let top = settled("m");
        // `-` sorts before `/`, so the order by path is not the order of the tree.
        let parts = ["b", "a", "a-b"].map(|name| top.child(name));
        let deep = parts[1].child("deep");
        assert_eq!(paths(&top), ["m/a", "m/a-b", "m/a/deep", "m/b"]);
        assert_eq!(paths(&parts[1]), ["m/a", "m/a/deep"]);
        assert_eq!(paths(&deep), ["m/a/deep"]);
    }

    #[test]
    fn a_report_reads_as_text() {
        let top = settled("m");
        assert_eq!(top.report().to_string(), "settled");
        let (a, b) = (top.child("a"), top.child("b"));
        a.stuck("no quorum", "1 of 3");
        b.working("copy", "");
        assert_eq!(
            top.report().to_string(),
            "stuck\n  m/a: stuck: no quorum (1 of 3)\n  m/b: working: copy"
        );
    }

    #[test]
    fn a_handle_shows_its_path() {
        let part = Health::new("m").child("a");
        assert_eq!(format!("{part:?}"), r#"Health("m/a")"#);
    }

    #[test]
    fn a_part_closes_with_its_last_clone() {
        let top = settled("m");
        let part = top.child("a");
        let clone = part.clone();
        clone.stuck("disk", "");
        assert_eq!(part.report(), clone.report());

        drop(part);
        assert_eq!(top.report().state, State::Stuck, "a clone is still held");
        drop(clone);
        assert_eq!(top.report().state, State::Settled);
    }

    #[test]
    fn a_drop_closes_all_children() {
        let top = settled("m");
        let part = top.child("a");
        let child = part.child("b");
        let deep = child.child("c");
        part.settled();
        assert_eq!(paths(&top), ["m/a/b", "m/a/b/c"]);

        drop(part);
        assert_eq!(top.report().open, []);

        // The handles that are still held are their own tree now.
        let version = top.report().version;
        deep.stuck("disk", "");
        let late = child.child("late");
        assert_eq!(top.report().version, version);
        assert_eq!(paths(&child), ["m/a/b", "m/a/b/c", "m/a/b/late"]);
        assert_eq!(child.report().state, State::Stuck);

        // No part stays in memory after its handle.
        drop((child, deep, late));
        assert_eq!(top.part.lock().parts.len(), 1);
    }

    #[test]
    fn a_part_that_starts_again_takes_the_place_of_the_old_one() {
        let top = settled("m");
        let old = top.child("a");
        let old_child = old.child("b");
        old.stuck("disk", "");

        let new = top.child("a");
        assert_eq!(top.report().open, [silent("m/a")]);

        new.settled();
        let version = top.report().version;
        old.stuck("disk", "again");
        drop((old, old_child));
        assert_eq!(top.report().version, version);

        new.working("copy", "");
        assert_eq!(
            paths(&top),
            ["m/a"],
            "the old drop did not close the new part"
        );
    }

    #[test]
    fn the_version_goes_up_at_each_change_and_only_then() {
        let top = Health::new("m");
        let mut last = top.report().version;
        assert_ne!(last, 0);
        let mut moved = |what: &str, expected: bool| {
            let version = top.report().version;
            assert!(version >= last, "{what}");
            assert_eq!(version != last, expected, "{what}");
            last = version;
        };

        moved("a report", false);
        top.settled();
        moved("settled", true);
        top.settled();
        moved("settled again", false);

        let part = top.child("a");
        moved("a part opens", true);
        let deep = part.child("b");
        moved("a part opens below", true);
        deep.working("copy", "1 of 2");
        moved("working", true);
        deep.working("copy", "1 of 2");
        moved("the same work", false);
        deep.working("copy", "2 of 2");
        moved("another detail", true);
        deep.working("check", "2 of 2");
        moved("another what", true);
        deep.stuck("check", "2 of 2");
        moved("stuck", true);
        drop(deep);
        moved("a part closes below", true);

        let before = part.report().version;
        let other = top.child("other");
        moved("a part opens beside", true);
        assert_eq!(
            part.report().version,
            before,
            "a part sees only what is below"
        );

        other.settled();
        moved("settled beside", true);
        let _again = top.child("other");
        moved("a part takes the place of another", true);
    }

    #[test]
    fn changed_returns_at_once_for_another_version() {
        let top = Health::new("m");
        let reader = Reader::new(&top);
        let version = top.report().version;
        for seen in [0, version + 1] {
            let future = std::pin::pin!(top.changed(seen));
            assert_eq!(poll(future, &reader), Poll::Ready(()));
        }
    }

    #[test]
    fn changed_wakes_on_a_change_below_and_not_before() {
        let top = settled("m");
        let part = top.child("a");
        let deep = part.child("b");
        deep.settled();
        let reader = Reader::new(&top);

        let mut future = std::pin::pin!(top.changed(top.report().version));
        assert_eq!(poll(future.as_mut(), &reader), Poll::Pending);
        let _ = top.report();
        deep.settled();
        assert_eq!(reader.wakes(), 0, "nothing changed");
        assert_eq!(poll(future.as_mut(), &reader), Poll::Pending);

        deep.working("copy", "");
        assert_eq!(reader.wakes(), 1, "one wake for a future polled two times");
        assert_eq!(poll(future.as_mut(), &reader), Poll::Ready(()));
    }

    #[test]
    fn changed_wakes_when_a_part_opens_and_when_it_closes() {
        let top = settled("m");
        let reader = Reader::new(&top);

        let mut opens = std::pin::pin!(top.changed(top.report().version));
        assert_eq!(poll(opens.as_mut(), &reader), Poll::Pending);
        let part = top.child("a");
        assert_eq!(reader.wakes(), 1);
        assert_eq!(poll(opens.as_mut(), &reader), Poll::Ready(()));

        let mut closes = std::pin::pin!(top.changed(top.report().version));
        assert_eq!(poll(closes.as_mut(), &reader), Poll::Pending);
        drop(part);
        assert_eq!(reader.wakes(), 2);
        assert_eq!(poll(closes.as_mut(), &reader), Poll::Ready(()));
    }

    #[test]
    fn a_change_wakes_all_that_wait() {
        let top = settled("m");
        let readers = [Reader::new(&top), Reader::new(&top)];
        let version = top.report().version;
        let mut first = std::pin::pin!(top.changed(version));
        let mut second = std::pin::pin!(top.changed(version));
        assert_eq!(poll(first.as_mut(), &readers[0]), Poll::Pending);
        assert_eq!(poll(second.as_mut(), &readers[1]), Poll::Pending);

        top.working("copy", "");
        assert_eq!(readers.map(|reader| reader.wakes()), [1, 1]);
    }

    #[test]
    fn a_wait_that_moves_wakes_only_its_last_task() {
        let top = settled("m");
        let (old, new) = (Reader::new(&top), Reader::new(&top));
        let mut future = std::pin::pin!(top.changed(top.report().version));
        assert_eq!(poll(future.as_mut(), &old), Poll::Pending);
        // The tree holds the last reference to the old waker: the next poll drops it.
        let gone = Arc::downgrade(&old);
        drop(old);
        assert_eq!(poll(future.as_mut(), &new), Poll::Pending);
        assert!(gone.upgrade().is_none());

        top.working("copy", "");
        assert_eq!(new.wakes(), 1);
    }

    #[test]
    fn a_dropped_wait_leaves_no_waker() {
        let top = settled("m");
        let reader = Reader::new(&top);
        let gone = Arc::downgrade(&reader);
        {
            let mut future = std::pin::pin!(top.changed(top.report().version));
            assert_eq!(poll(future.as_mut(), &reader), Poll::Pending);
            // The tree holds the last reference: the drop of the future drops it.
            drop(reader);
            assert!(gone.upgrade().is_some());
        }
        assert!(gone.upgrade().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_task_waits_for_a_settled_tree_under_tokio() {
        let top = settled("m");
        let part = top.child("a");
        let reader = top.clone();
        let wait = tokio::spawn(async move {
            let mut report = reader.report();
            while report.state != State::Settled {
                reader.changed(report.version).await;
                report = reader.report();
            }
            report
        });
        for done in 0..100 {
            part.working("copy", format!("{done} of 100"));
            tokio::task::yield_now().await;
        }
        assert!(!wait.is_finished());
        part.settled();
        let report = wait.await.expect("the reader does not panic");
        assert_eq!(report, top.report());
    }
}

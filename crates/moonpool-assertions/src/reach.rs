//! What one run reached: the sites, by their full messages.
//!
//! The table of [`crate::slots`] adds up every run that shares it, so it
//! cannot say how many runs reached a site. A runner asks this module: it
//! calls [`start_run`] before a run and [`finish_run`] after it, on the
//! thread of the run, and gets each site that the run reached.
//!
//! A site is reached when its contract counts it:
//!
//! - a sometimes or numeric sometimes site, when its condition held;
//! - a reachable or unreachable site, when a run came to it;
//! - a sometimes-all site, when every proposition held at once;
//! - a sometimes-each site, when it hit a bucket;
//! - an always site, when it was evaluated.
//!
//! The record is in the thread, not in the shared region. So runs on several
//! threads do not mix, and a forked child records into its own copy, which
//! its parent never reads. Outside a run each call costs one thread-local
//! read.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

thread_local! {
    /// The message of each site that the current run reached, by its hash.
    /// `None` outside a run.
    static REACHED: RefCell<Option<BTreeMap<u64, Box<str>>>> = const { RefCell::new(None) };
}

/// Start to record what this thread reaches. A record that nothing finished
/// is dropped.
pub fn start_run() {
    REACHED.set(Some(BTreeMap::new()));
}

/// Stop the record, and return the full message of each site that the thread
/// reached since [`start_run`]. Empty when no record was on.
#[must_use]
pub fn finish_run() -> BTreeSet<Box<str>> {
    REACHED
        .take()
        .map_or_default(|sites| sites.into_values().collect())
}

/// The run reached the site of `msg`, whose [`msg_hash`](crate::msg_hash) is
/// `hash`.
pub(crate) fn reached(hash: u64, msg: &str) {
    REACHED.with_borrow_mut(|sites| {
        if let Some(sites) = sites {
            // A hot site comes here many times in a run: only the first time
            // copies the message.
            sites.entry(hash).or_insert_with(|| msg.into());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AssertCmp, AssertKind};

    /// Every kind of site, each one time below its contract and one time at it.
    fn a_run() {
        crate::sometimes!(false, "sometimes: never held");
        crate::sometimes!(true, "sometimes: held");
        crate::sometimes!(true, "sometimes: held");
        crate::reachable!("reachable");
        let numeric = |left, msg| {
            crate::assertion_numeric(
                AssertKind::NumericSometimes,
                AssertCmp::Gt,
                true,
                left,
                5,
                msg,
            );
        };
        numeric(5, "numeric: at the limit");
        numeric(6, "numeric: above the limit");
        crate::assertion_sometimes_all("all: one of two", &[("a", true), ("b", false)]);
        crate::assertion_sometimes_all("all: two of two", &[("a", true), ("b", true)]);
        crate::assertion_sometimes_each("each", &[("key", 1)], &[]);
        crate::assertion_sometimes_each("each", &[("key", 2)], &[]);
        crate::assertion_bool(AssertKind::Always, true, true, "always");
    }

    #[test]
    fn a_run_reaches_the_sites_whose_contract_it_met() {
        crate::init();
        start_run();
        a_run();
        let reached = finish_run();
        let reached: Vec<&str> = reached.iter().map(AsRef::as_ref).collect();
        assert_eq!(
            reached,
            [
                "all: two of two",
                "always",
                "each",
                "numeric: above the limit",
                "reachable",
                "sometimes: held",
            ]
        );
        crate::clear();
    }

    #[test]
    fn a_run_does_not_see_the_one_before_it() {
        crate::init();
        crate::reachable!("before the first run");
        start_run();
        crate::reachable!("in the first run");
        // Nothing finished it.
        start_run();
        crate::reachable!("in the second run");
        assert_eq!(finish_run(), BTreeSet::from(["in the second run".into()]));
        crate::reachable!("after the second run");
        assert_eq!(finish_run(), BTreeSet::new());
        crate::clear();
    }

    #[test]
    fn a_message_longer_than_a_slot_keeps_its_whole_text() {
        crate::init();
        let long = "a long message of a site ".repeat(8);
        start_run();
        crate::reachable!(&long);
        crate::assertion_sometimes_each(&format!("{long}too"), &[("key", 1)], &[]);
        let expected = [long.clone().into(), format!("{long}too").into()];
        assert_eq!(finish_run(), BTreeSet::from(expected));
        crate::clear();
    }
}

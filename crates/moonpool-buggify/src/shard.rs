//! Shards: the code under test says which machines hold each piece of its
//! data, and what it must keep. The simulator's fault engine keeps every
//! reboot, wipe and storage fault inside that rule.
//!
//! ```
//! use moonpool_buggify::shard;
//! use moonpool_buggify::shard::Keep::Majority;
//!
//! let a = ["10.0.1.1", "10.0.1.2", "10.0.1.3"];
//! let b = ["10.0.1.2", "10.0.1.3", "10.0.1.4"];
//! shard!("journal/orders", keep = Majority, members = a); // the rule once
//! shard!("journal/orders", members = a, next = b); // a move: both sets hold
//! shard!("journal/orders", members = b); // the move is done
//! shard!("journal/orders", gone); // the shard is gone
//! // A store that repairs no damage while it runs: a damaged record loses
//! // the copy.
//! shard!("registry", keep = Majority, members = a, repairs = false);
//! ```
//!
//! A shard is a named piece of data that a set of machines holds. Its rule
//! ([`Keep`]) is a shape that names no machine: the copies each set of
//! members must keep. The rules of the model:
//!
//! 1. **Each call is the whole truth for that name.** A new call overwrites
//!    the last one, from any caller. Call `shard!` from the place that
//!    decides the members, so that a late call does not bring back an old
//!    set.
//! 2. **The shard remembers its rule.** `keep` is given once; a later call
//!    without it keeps the rule, and a call with it changes the rule. The
//!    first call for a name must give `keep`: a call without it is an error
//!    the run reports.
//! 3. **A call that adds a machine says it holds a whole copy.** A machine
//!    wiped earlier counts as a copy again once a call adds it back (a call
//!    after one that did not list it). A call that lists it as the last call
//!    did refills nothing: restating a set is no repair.
//! 4. **`members` are addresses the simulator knows**: a process IP
//!    (`"10.0.1.1"`) or an IP and a port (`"10.0.1.1:4500"`).
//! 5. **Damage is repaired unless the call says otherwise.** A store that
//!    checks nothing while it runs says `repairs = false` (after `next`, if
//!    any), and the shard remembers it. Such a store reads around bytes
//!    no `record!` names, and serves; it refuses its copy at its next load
//!    once one of its records does not read. So it declares, for each
//!    record, only the bytes it cannot rebuild from the rest. The
//!    simulator counts a damaged record, or a ruined copy, as a lost copy,
//!    and it is a loss for good.
//!
//! With `next`, the shard is moving: until a later call without `next`,
//! the set `members` and the set `next` must both keep their copies.
//!
//! Like [`hint!`](crate::hint!), a declaration is **inert** outside a
//! simulation: no sink is installed, the arguments are not evaluated, and
//! nothing is recorded. The simulator's side is a [`Sink`], installed per
//! thread with [`set_sink`] for one run.

use std::cell::RefCell;
use std::fmt;

/// One copy of a shard: an address the simulator knows, such as a process
/// IP (`"10.0.1.1"`) or an IP and port (`"10.0.1.1:4500"`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Replica(pub String);

impl Replica {
    /// The replica at `address`.
    #[must_use]
    pub fn new(address: impl Into<String>) -> Self {
        Self(address.into())
    }

    /// The address, as given.
    #[must_use]
    pub fn address(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Replica {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for Replica {
    fn from(address: &str) -> Self {
        Self::new(address)
    }
}

impl From<&&str> for Replica {
    fn from(address: &&str) -> Self {
        Self::new(*address)
    }
}

impl From<String> for Replica {
    fn from(address: String) -> Self {
        Self(address)
    }
}

impl From<&String> for Replica {
    fn from(address: &String) -> Self {
        Self(address.clone())
    }
}

impl From<std::net::IpAddr> for Replica {
    fn from(ip: std::net::IpAddr) -> Self {
        Self(ip.to_string())
    }
}

impl From<std::net::SocketAddr> for Replica {
    fn from(address: std::net::SocketAddr) -> Self {
        Self(address.to_string())
    }
}

impl From<&Replica> for Replica {
    fn from(replica: &Replica) -> Self {
        replica.clone()
    }
}

/// What a shard must keep: the shape of its rule, with no machine named.
///
/// The simulator applies the shape to each set of members of the shard
/// (the current set, and the next set during a move), also when the size of
/// the set changes. A fault is allowed only if every set still keeps the
/// copies that the shape needs.
///
/// ```
/// use moonpool_buggify::shard::Keep;
///
/// assert_eq!(Keep::Majority.needs(5), 3);
/// assert_eq!(Keep::AllBut(1).needs(3), 2);
/// assert_eq!(Keep::All.needs(4), 4);
/// assert_eq!(Keep::AtLeast(2).needs(5), 2);
/// assert_eq!(Keep::AtLeast(4).needs(3), 3);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Keep {
    /// More than half of the members: `n / 2 + 1` of `n`.
    Majority,
    /// Every member but this many: `n - k` of `n` (never below zero).
    AllBut(usize),
    /// Every member.
    All,
    /// At least this many members, or every member of a smaller set.
    AtLeast(usize),
}

impl Keep {
    /// How many clean copies a set of `members` members must keep. An
    /// empty set holds no copy, so it must keep none.
    #[must_use]
    pub fn needs(self, members: usize) -> usize {
        match self {
            Self::Majority if members == 0 => 0,
            Self::Majority => members / 2 + 1,
            Self::AllBut(lost) => members.saturating_sub(lost),
            Self::All => members,
            Self::AtLeast(count) => count.min(members),
        }
    }
}

impl fmt::Display for Keep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Majority => f.write_str("a majority"),
            Self::AllBut(lost) => write!(f, "all but {lost}"),
            Self::All => f.write_str("all"),
            Self::AtLeast(count) => write!(f, "at least {count}"),
        }
    }
}

/// One `shard!` call, as the sink receives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declaration {
    /// The shard's name.
    pub name: String,
    /// The rule, when the call gives one.
    pub keep: Option<Keep>,
    /// The machines that hold a whole copy, or `None` for a shard that is
    /// gone.
    pub members: Option<Vec<Replica>>,
    /// The machines a move goes to, if the shard is moving.
    pub next: Option<Vec<Replica>>,
    /// The call site, `file:line`.
    pub site: &'static str,
    /// Whether the code repairs damage in a copy while it runs, when the
    /// call says (`repairs = false`: a copy is lost, for good, once one of
    /// its records does not read).
    /// The shard remembers it; a shard repairs damage until a call says
    /// otherwise.
    pub repairs: Option<bool>,
}

/// The simulator's side of the shards, installed per thread for a run.
pub trait Sink {
    /// A `shard!` call ran.
    fn declare(&self, declaration: Declaration);
}

thread_local! {
    static SINK: RefCell<Option<Box<dyn Sink>>> = RefCell::new(None);
}

/// Install the simulator's sink on this thread for one run.
pub fn set_sink(sink: Box<dyn Sink>) {
    SINK.with(|slot| *slot.borrow_mut() = Some(sink));
}

/// Remove the sink: every declaration is inert again.
pub fn clear_sink() {
    SINK.with(|slot| *slot.borrow_mut() = None);
}

/// Whether a sink is installed: [`shard!`](crate::shard!) evaluates its
/// arguments only then.
#[must_use]
pub fn is_active() -> bool {
    SINK.with(|slot| slot.borrow().is_some())
}

/// The replicas of a `members` or `next` argument.
pub fn replicas<R: Into<Replica>>(members: impl IntoIterator<Item = R>) -> Vec<Replica> {
    members.into_iter().map(Into::into).collect()
}

/// Send one declaration to the sink. Use [`shard!`](crate::shard!), which
/// names the site and skips the call outside a simulation.
pub fn declare_at(declaration: Declaration) {
    SINK.with(|slot| {
        if let Some(sink) = slot.borrow().as_ref() {
            sink.declare(declaration);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    struct Recording(Rc<RefCell<Vec<Declaration>>>);

    impl Sink for Recording {
        fn declare(&self, declaration: Declaration) {
            self.0.borrow_mut().push(declaration);
        }
    }

    #[test]
    fn without_a_sink_the_arguments_are_not_evaluated() {
        clear_sink();
        let evaluated = std::cell::Cell::new(false);
        let members = || {
            evaluated.set(true);
            vec!["10.0.1.1"]
        };
        crate::shard!("idle", keep = Keep::All, members = members());
        assert!(!evaluated.get());
    }

    #[test]
    fn a_sink_receives_every_form() {
        let seen = Rc::new(RefCell::new(Vec::new()));
        set_sink(Box::new(Recording(Rc::clone(&seen))));
        let a = ["a", "b", "c"];
        let b = vec![String::from("b"), String::from("c"), String::from("d")];
        crate::shard!("s", keep = Keep::Majority, members = a);
        crate::shard!("s", members = a, next = &b);
        crate::shard!(String::from("s"), members = &b,);
        crate::shard!("s", keep = Keep::AllBut(1), members = a, next = &b);
        crate::shard!("s", gone);
        clear_sink();
        let seen = seen.borrow();
        assert_eq!(seen.len(), 5);
        assert_eq!(seen[0].keep, Some(Keep::Majority));
        assert_eq!(seen[0].members, Some(replicas(a)));
        assert_eq!(seen[1].keep, None);
        assert_eq!(seen[1].next, Some(replicas(&b)));
        assert_eq!(seen[2].members, Some(replicas(&b)));
        assert_eq!(seen[2].next, None);
        assert_eq!(seen[3].keep, Some(Keep::AllBut(1)));
        assert_eq!(seen[4].members, None);
        assert!(seen[0].site.contains("shard.rs"));
        assert_ne!(seen[0].site, seen[1].site, "the call site is recorded");
    }
}

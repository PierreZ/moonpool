//! What a simulated disk shows for the records its program declared with
//! [`record!`](crate::record!): for a test that checks that the
//! declarations are true, and to aim damage at one record of one machine.

use std::collections::BTreeSet;
use std::ops::Range;

/// One record as a disk holds it: the last declaration of its identifier
/// in its store whose locations all landed (the record's copy on that
/// machine).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordCopy {
    /// The shard of the record.
    pub shard: String,
    /// The identifier of the record in its shard.
    pub id: u64,
    /// Each location, in the order of the declaration: the file's path and
    /// the bytes of the record there.
    pub locations: Vec<(String, Range<u64>)>,
}

/// The damage a disk shows, counted in records (the five rules of
/// [`record!`](crate::record!)).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordDamage {
    /// The records whose copy on this machine is damaged: one of its
    /// locations is damaged or did not land.
    pub damaged: BTreeSet<(String, u64)>,
    /// The shards whose whole copy on this machine is lost: a second bad
    /// location of one declaration, or damage on bytes with no key in a
    /// directory where the shard has keys.
    pub whole: BTreeSet<String>,
    /// Among [`whole`](Self::whole), the shards whose copy the program has
    /// nothing to rebuild from: a second bad location of one declaration,
    /// or a file that held their keys and lost its directory entry. The
    /// fault engine counts such a copy as one that cannot heal.
    pub ruined: BTreeSet<String>,
    /// Damage on bytes with no key in a directory with no key at all: it
    /// costs every shard on the machine.
    pub machine: bool,
}

impl RecordDamage {
    /// Whether the damage costs a whole copy of `shard`: the program may
    /// then refuse the copy. When it does not, only the records in
    /// [`damaged`](Self::damaged) may be lost.
    #[must_use]
    pub fn costs_copy_of(&self, shard: &str) -> bool {
        self.machine || self.whole.contains(shard)
    }
}

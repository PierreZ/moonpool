//! The record book: every `record!` declaration, the keys it puts on the
//! bytes, and what a machine's disk shows for the records of its shards.
//!
//! The code declares a record with [`moonpool_buggify::record!`] just
//! before the writes of its bytes. The book keeps the declaration as
//! *pending* for the process that made it. When that process schedules a
//! write, the book gives the write the keys of the pending locations that
//! it covers ([`RecordBook::keys_for_write`]), and when the write lands the
//! file image puts them on the bytes ([`FileImage::rekey`]). From then on
//! the keys live on the bytes, under the rules of the bytes
//! ([`keys`](crate::storage::keys)).
//!
//! [`RecordBook::view`] reads a machine's disk the way the five rules of
//! the `record` module say (moonpool-buggify): which records of which
//! shards are damaged there, and which shards lost their whole copy. The
//! price of a fault is the difference that the fault makes to that view.

mod index;

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::ops::Range;
use std::sync::Arc;

use moonpool_buggify::record::{Record, Stands};

pub(crate) use index::{DiskFile, DiskIndex};
use index::{Looked, Side, look_at_all};

use super::engine::StorageEngine;
use super::half_written::{sectors_of, split_by_sector};
use super::kept::Version;
use super::state::{FileId, Unsaid};
use crate::engine::Span;
use crate::storage::faults::{normalize_path, normalized};
use crate::storage::image::FileImage;
use crate::storage::keys::{Key, KeyMap, LOCATION_BITS, key_of, split_key};

/// One `record!` call, as the book keeps it.
#[derive(Debug, Clone)]
struct Declaration {
    /// The process whose task made the call (`None` outside any process).
    owner: Option<IpAddr>,
    /// The shard of the record.
    shard: Arc<str>,
    /// The identifier of the record in its shard.
    id: u64,
    /// The directory of the first location: the store that holds the copy.
    store: Arc<str>,
    /// Each location: its normalized path, its bytes, and the parts of it
    /// that no landed write has covered yet.
    locations: Box<[Location]>,
    /// The boot that made it ended before it held every location: a write
    /// it waited for never came, or a crash tore one that had landed. The
    /// code never finished writing the record, so it is no copy and its
    /// keys count as no key: damage on its bytes costs what damage on
    /// bytes with no key costs (rule 2).
    abandoned: bool,
    /// The code keeps a location of it that an earlier declaration wrote
    /// (`record::Location::kept`): it holds the record from the declaration
    /// on, and no end of the boot takes it back.
    held: bool,
    /// It writes a copy with holes again in place (`RecordBook::owed`). The
    /// code held that copy, so the record is damaged until all of the repair
    /// is there: a boot that ends before, or a crash that takes the repair
    /// back, does not abandon the declaration.
    repairs_hole: bool,
}

/// A declaration that [`RecordBook::copy_damage`] found on a disk.
struct Found<'a> {
    number: u64,
    declaration: &'a Declaration,
    /// One of its locations is damaged.
    damaged: bool,
    /// Each of its locations is damaged.
    spent: bool,
}

#[derive(Debug, Clone)]
struct Location {
    path: Arc<str>,
    bytes: Range<u64>,
    unwritten: Vec<Range<u64>>,
    /// A byte of it landed for this declaration, or it has none. Without
    /// this, one whose place another record took first looks written.
    landed: bool,
    /// The parts it adopted from an earlier declaration of its record
    /// (rule 5) that no write of its owner has landed on yet. They carry its
    /// key already, and the owner's next write there keeps it: a journal
    /// declares a hint record again and then writes it. A write that fails
    /// takes nothing: the owner makes it again.
    adopted: Vec<Range<u64>>,
    /// The code took the key off some byte of it: a later write over it, a
    /// truncation, the loss of the file's name, a new declaration of the
    /// same record that adopted it. The location is then gone by the
    /// code's own act, not bad: the code knows it no longer holds the
    /// record there (rule 3 counts only damaged and never landed
    /// locations). A crash that takes the key back is not the code's act.
    /// This says that it is so for good: before a sync a crash can give the
    /// key back, and the parts are in `Overtaken::given`
    /// ([`is_retired`](Self::is_retired)).
    retired: bool,
    /// The parts that the code gave to other bytes. Few locations have some,
    /// and the book keeps many.
    overtaken: Option<Box<Overtaken>>,
    /// The code keeps what the disk holds here, and writes no more of it
    /// (`record::Location::kept`).
    kept: bool,
    /// The parts of a kept location that never landed: an earlier
    /// declaration of the record was cut there. The code says that it holds
    /// the record, so the hole counts as damage until a write fills it.
    absent: Box<[Range<u64>]>,
}

/// The holes of a copy, by path.
type Holed = Vec<(Arc<str>, Range<u64>)>;

/// A copy that a new declaration writes again, by number, and its holes.
struct Repaired(u64, Holed);

impl Repaired {
    /// Nothing of the copy is at `bytes` of `path` to carry the key of the
    /// location that repairs it: its holes there get `key`.
    fn keep_holes(&self, image: &mut FileImage, (path, bytes): (&str, &Range<u64>), key: Key) {
        for (_, hole) in self.1.iter().filter(|(at, _)| **at == *path) {
            let part = hole.start.max(bytes.start)..hole.end.min(bytes.end);
            if !part.is_empty() {
                image.add_hole(&part, key);
            }
        }
    }
}

/// Bytes that landed, in their order, each run with the number of the
/// declaration that it landed for.
type LandedRuns = Vec<(Range<u64>, u64)>;

/// Parts of files that the code used for other bytes, which no sync made
/// durable yet: a crash or a failed writeback can still take these back.
type Unsettled = Vec<(FileId, Range<u64>)>;

/// The parts of a location that the code gave to other bytes.
#[derive(Debug, Clone, Default)]
struct Overtaken {
    /// A later declaration wrote here before this one landed, and the later
    /// bytes are in the cache of this file. A crash can still take them back,
    /// and then the declaration is one that never finished.
    volatile: Unsettled,
    /// A sync made the later bytes durable: the code used the place for
    /// another record, so it is gone by the code's own act, as one that the
    /// code retired. The code never held the record there, so the declaration
    /// does not stand in the way of an older copy.
    durable: Vec<Range<u64>>,
    /// Parts that carried the key of the location until the code took it off
    /// (see `Location::retired`).
    given: Unsettled,
    /// Parts of a kept location that another record had when the code kept
    /// it. They are holes (`Location::absent`) until a sync settles them: the
    /// code then keeps the record without them.
    padding: Unsettled,
}

/// The parts of a location that hold another record.
#[derive(Debug, Default)]
struct OfOthers {
    /// No crash takes the other record back.
    durable: Vec<Range<u64>>,
    volatile: Unsettled,
}

/// What became of the unsynced bytes of a file.
#[derive(Clone, Copy)]
enum Settling<'a> {
    /// A sync ended, and this says which bytes no crash takes back now.
    Synced(&'a dyn Fn(&Range<u64>) -> bool),
    /// These sectors hold their durable bytes again.
    TakenBack(&'a BTreeSet<u64>),
    /// A crash left the unsynced bytes in the sectors `kept` only, and it
    /// kept a truncation of the file to `cut_at` bytes (`u64::MAX`: none).
    Crashed {
        kept: &'a BTreeSet<u64>,
        cut_at: u64,
    },
    /// No name leads to the file any more, also after a crash.
    Deleted,
}

impl Settling<'_> {
    /// Take the parts of `file` off `parts` that wait for nothing more, and
    /// give back those of them that the code gave away for good. The other
    /// ones hold their old bytes again.
    fn settle(self, file: FileId, parts: &mut Unsettled) -> Vec<Range<u64>> {
        let mut settled = Vec::new();
        for (at, part) in std::mem::take(parts) {
            if at != file {
                parts.push((at, part));
                continue;
            }
            match self {
                Self::Synced(is_durable) if !is_durable(&part) => {
                    for part in split_by_sector(&part) {
                        if is_durable(&part) {
                            settled.push(part);
                        } else {
                            parts.push((at, part));
                        }
                    }
                }
                Self::Synced(_) | Self::Deleted => settled.push(part),
                Self::TakenBack(sectors) => {
                    let left = split_by_sector(&part);
                    let left = left.filter(|part| !sectors.contains(&sectors_of(part).start));
                    parts.extend(left.map(|part| (at, part)));
                }
                Self::Crashed { kept, cut_at } => {
                    let gone = |part: &Range<u64>| {
                        part.start >= cut_at || kept.contains(&sectors_of(part).start)
                    };
                    settled.extend(split_by_sector(&part).filter(gone));
                }
            }
        }
        settled
    }
}

/// Which keys of a disk a view reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// Those that the program sees now.
    Now,
    /// Those of the last sync: what the code gave away since then is not
    /// given away.
    LastSync,
}

impl Overtaken {
    /// Forget `bytes`: a write of the declaration itself landed there, or a
    /// later one took them again.
    fn forget(&mut self, bytes: &Range<u64>) {
        cut_from(&mut self.durable, bytes);
        for parts in [&mut self.volatile, &mut self.padding] {
            *parts = std::mem::take(parts)
                .into_iter()
                .flat_map(|(file, part)| subtract(&part, bytes).into_iter().map(move |p| (file, p)))
                .collect();
        }
    }

    /// The files that some part still waits for.
    fn waits_for(&self) -> impl Iterator<Item = FileId> + '_ {
        let parts = self.volatile.iter().chain(&self.given).chain(&self.padding);
        parts.map(|(file, _)| *file)
    }
}

impl Declaration {
    /// Its locations in the file `path`, each with its key, when its number is
    /// `number`.
    fn locations_in<'a>(
        &'a self,
        number: u64,
        path: &'a str,
    ) -> impl Iterator<Item = (Key, &'a Location)> + 'a {
        let locations = self.locations.iter().enumerate();
        locations
            .filter(move |(_, location)| *location.path == *path)
            .map(move |(index, location)| (key_of(number, index), location))
    }

    /// Whether a location does not hold its record, though the code did
    /// not take it away, when `carried(index)` of its bytes carry its key.
    fn tears(&self, reading: Reading, carried: impl Fn(u16) -> u64) -> bool {
        self.locations.iter().enumerate().any(|(index, at)| {
            let index = u16::try_from(index).unwrap_or(u16::MAX);
            !at.is_gone(reading) && !self.holds(at, reading, carried(index))
        })
    }

    /// Whether the location `at` of this declaration holds its record, when
    /// `carried` of its bytes carry its key. A record with a kept location
    /// (`held`) is there also when a crash takes the locations that the code
    /// writes beside it: the header of the entry still names the record.
    fn holds(&self, at: &Location, reading: Reading, carried: u64) -> bool {
        at.holds(reading, carried) || self.stands_without(at, reading)
    }

    /// Whether the record is there also when the location `at` is not.
    fn stands_without(&self, at: &Location, reading: Reading) -> bool {
        self.held && !at.kept && !at.is_retired(reading)
    }

    /// Whether each location of it landed one time, but for the padding that
    /// a later declaration took first, or it held its record from the start.
    /// When the code cuts away one that it never finished, it deletes no
    /// record: an older copy stays the copy.
    fn was_whole(&self) -> bool {
        let whole = |at: &Location| at.landed && at.unwritten.is_empty();
        self.held || self.locations.iter().all(whole)
    }

    /// Whether a part of a kept location never landed.
    fn has_hole(&self) -> bool {
        self.locations.iter().any(|at| !at.absent.is_empty())
    }

    /// The key of the location that has a part of `bytes` of `path`.
    fn key_on(&self, number: u64, path: &str, bytes: &Range<u64>) -> Option<Key> {
        let mut locations = self.locations_in(number, path);
        locations
            .find(|(_, at)| overlaps(&at.bytes, bytes))
            .map(|(key, _)| key)
    }

    /// The files that its locations join.
    fn joins(&self) -> Joins<'_> {
        let first = &self.locations[0].path;
        let mut others = self.locations.iter().filter(|at| at.path != *first);
        match (others.next(), others.next()) {
            (None, _) => Joins::One(first),
            (Some(other), None) => Joins::Two(first, &other.path),
            (Some(_), Some(_)) => Joins::More,
        }
    }
}

/// The files that the locations of one declaration join: the first one, and
/// each other one.
enum Joins<'a> {
    One(&'a Arc<str>),
    Two(&'a Arc<str>, &'a Arc<str>),
    /// More than one location stands outside the first file.
    More,
}

impl Location {
    /// How many of its bytes a later declaration took for good before they
    /// landed (see `Overtaken::durable`).
    fn overtaken(&self) -> u64 {
        let taken = self.overtaken.as_ref();
        taken.map_or(0, |taken| length(&taken.durable))
    }

    /// Whether the code took the key off some byte, as `reading` shows it.
    fn is_retired(&self, reading: Reading) -> bool {
        self.retired || (reading == Reading::Now && self.has_given())
    }

    /// Whether the code took the key off some byte, and a crash can still
    /// give it back.
    fn has_given(&self) -> bool {
        let taken = self.overtaken.as_ref();
        taken.is_some_and(|taken| !taken.given.is_empty())
    }

    /// The `how` of `file`, whose bytes carry `keys` now, settles what the
    /// code gave away there. `own` is the key of the location.
    fn settle(&mut self, own: Key, (file, keys): (FileId, &KeyMap), how: Settling<'_>) {
        let Some(taken) = &mut self.overtaken else {
            return;
        };
        // Where the key is back, the code gave nothing away, and there is no
        // hole.
        let back: Vec<Range<u64>> = (keys.overlapping(self.bytes.clone()))
            .filter(|(_, key)| *key == own)
            .map(|(run, _)| run)
            .collect();
        for (at, part) in std::mem::take(&mut taken.given) {
            let mut left = vec![part];
            if at == file {
                for run in &back {
                    cut_from(&mut left, run);
                }
            }
            taken.given.extend(left.into_iter().map(|part| (at, part)));
        }
        if !how.settle(file, &mut taken.given).is_empty() {
            self.retired = true;
            taken.given.clear();
        }
        taken.durable.extend(how.settle(file, &mut taken.volatile));
        let padding = how.settle(file, &mut taken.padding);
        if !self.absent.is_empty() {
            let mut absent = std::mem::take(&mut self.absent).into_vec();
            for part in back.iter().chain(&padding) {
                cut_from(&mut absent, part);
            }
            self.absent = absent.into();
        }
        taken.durable.extend(padding);
        if taken.durable.is_empty() && taken.waits_for().next().is_none() {
            self.overtaken = None;
        }
    }

    /// Whether the code itself gave the place to other bytes.
    fn is_gone(&self, reading: Reading) -> bool {
        self.is_retired(reading)
            || (self.overtaken() > 0 && self.overtaken() == length([&self.bytes]))
    }

    /// Whether the location still holds its record when `carried` of its
    /// bytes carry its key: all of them but those that never landed
    /// (`absent`), or some of them once the code cut the rest away (a later
    /// batch over the padding, a trim).
    fn holds(&self, reading: Reading, carried: u64) -> bool {
        self.holds_beside(reading, carried, |taken| taken.durable.iter().collect())
    }

    /// The same for as long as no crash comes: the later bytes in the cache
    /// count too.
    fn holds_until_a_crash(&self, reading: Reading, carried: u64) -> bool {
        self.holds_beside(reading, carried, |taken| {
            let volatile = taken.volatile.iter().map(|(_, part)| part);
            taken.durable.iter().chain(volatile).collect()
        })
    }

    /// Whether it holds its record when `parts` of what a later declaration
    /// took count as cut away by the code.
    fn holds_beside(
        &self,
        reading: Reading,
        carried: u64,
        parts: impl Fn(&Overtaken) -> Vec<&Range<u64>>,
    ) -> bool {
        // The last sync can show the key in a hole that another record made.
        let there = carried + length(&self.absent);
        let all = length([&self.bytes]);
        if carried == 0 {
            return all == 0;
        }
        // A cut leaves a copy only where all of the location landed: what is
        // left of one that never did was no copy at any time.
        if there >= all || (self.is_retired(reading) && self.unwritten.is_empty()) {
            return true;
        }
        self.overtaken.as_ref().is_some_and(|taken| {
            // A hole that a later declaration took counts one time.
            let holes: u64 = (parts(taken).iter())
                .flat_map(|part| self.absent.iter().map(|hole| overlap(part, hole)))
                .sum();
            there + length(parts(taken)) - holes >= all
        })
    }

    /// Whether the location shows a hole when `carried` of its bytes carry
    /// its key: what landed is there, and the rest never came.
    fn shows_hole(&self, carried: u64) -> bool {
        carried > 0 && !self.absent.is_empty()
    }
}

/// The declarations of a run by number, with the version of those of each
/// owner (see `kept.rs`).
#[derive(Debug, Default)]
struct Declarations {
    by_number: BTreeMap<u64, Declaration>,
    versions: BTreeMap<Option<IpAddr>, Version>,
    /// The version of all of them, once a task of one machine wrote a
    /// record on the disk of another: a disk then shows declarations of any
    /// owner.
    shared: Option<Version>,
    /// The declarations that changed, in order, and how many times this list
    /// started again: an index of a disk reads those again (`index.rs`).
    log: Vec<u64>,
    epoch: u64,
}

impl std::ops::Deref for Declarations {
    type Target = BTreeMap<u64, Declaration>;

    fn deref(&self) -> &Self::Target {
        &self.by_number
    }
}

impl Declarations {
    fn touch(
        versions: &mut BTreeMap<Option<IpAddr>, Version>,
        shared: &mut Option<Version>,
        owner: Option<IpAddr>,
    ) {
        versions.insert(owner, Version::new());
        if shared.is_some() {
            *shared = Some(Version::new());
        }
    }

    /// Declaration `number`, or whether it is pending, changed.
    fn changed(&mut self, number: u64) {
        if let Some(declaration) = self.by_number.get(&number) {
            Self::touch(&mut self.versions, &mut self.shared, declaration.owner);
            if self.log.last() != Some(&number) {
                self.log.push(number);
            }
        }
    }

    fn edit(&mut self, number: u64) -> Option<&mut Declaration> {
        self.changed(number);
        self.by_number.get_mut(&number)
    }

    fn insert(&mut self, number: u64, declaration: Declaration) {
        self.by_number.insert(number, declaration);
        self.changed(number);
    }

    /// Forget every declaration but `numbers`.
    fn keep_only(&mut self, numbers: &BTreeSet<u64>) {
        self.log.clear();
        self.epoch += 1;
        let (versions, shared) = (&mut self.versions, &mut self.shared);
        self.by_number.retain(|number, declaration| {
            let kept = numbers.contains(number);
            if !kept {
                Self::touch(versions, shared, declaration.owner);
            }
            kept
        });
    }
}

/// Every declaration of a run, and the ones still waiting for their
/// writes.
#[derive(Debug, Default)]
pub(crate) struct RecordBook {
    /// The number of the next declaration.
    next: u64,
    /// Every declaration that may still have a key on some disk, by number.
    declarations: Declarations,
    /// The declarations with a location that no write has covered yet, in
    /// the order of the calls, which is the order of the numbers.
    pending: Vec<u64>,
    /// The declarations from this number on were made after the last
    /// [`drop_landed`](Self::drop_landed).
    fresh_from: u64,
    /// The declarations with adopted bytes that their owner may still
    /// write (see `Location::adopted`).
    adopting: BTreeSet<u64>,
    /// The declarations that had a hole when they were made (see
    /// `Location::absent`), or that repair one (see `RecordBook::owed`).
    holed: BTreeSet<u64>,
    /// The holes of the copy that a declaration repairs in place, by path. Few
    /// declarations do, so this is not a field of each [`Declaration`].
    owed: BTreeMap<u64, Holed>,
    /// The declarations that lost bytes to others, until a sync, a crash or
    /// a delete settles it (see `Overtaken`).
    overtaken: BTreeSet<u64>,
    /// By identifier, what each declaration of a record holds beside the
    /// record itself (`record::Stands`), as it was declared: from the first
    /// one that holds others on. Few records do, so this is not a field of
    /// each [`Declaration`].
    standing: BTreeMap<u64, BTreeMap<u64, Option<Range<u64>>>>,
    /// The number of declarations after the last sweep of dead ones.
    swept_at: usize,
    /// Every shard, store and path named so far, kept once: a declaration
    /// holds a reference, not a copy.
    names: BTreeSet<Arc<str>>,
}

/// A shard and an identifier of it.
pub(crate) type RecordId = (Arc<str>, u64);

/// What one machine's disk shows for the records of its shards.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RecordView {
    /// The records whose copy on this machine is damaged.
    pub(crate) damaged: BTreeSet<RecordId>,
    /// The records that a damaged one holds too (`record::Stands`): this
    /// machine has no copy of them either.
    pub(crate) spans: BTreeSet<(Arc<str>, Span)>,
    /// The shards whose whole copy on this machine is lost: a second
    /// damaged location of one declaration (rule 3), or damage on bytes
    /// with no key in a directory where the shard has keys (rule 2).
    pub(crate) whole: BTreeSet<Arc<str>>,
    /// Among [`whole`](Self::whole), the shards whose copy the code has
    /// nothing to rebuild from: a declaration with two bad locations (rule
    /// 3; a journal refuses to open on a hint and its entry both damaged),
    /// or a file holding its keys that lost its directory entry. The code
    /// may refuse such a copy for good.
    pub(crate) ruined: BTreeSet<Arc<str>>,
    /// Damage on bytes with no key in a directory with no key at all: it
    /// costs every shard on the machine (rule 2).
    pub(crate) machine: bool,
    /// The shards with a record whose copy here is damaged in every
    /// location: nothing of it reads, also for a store that reads around
    /// a damaged twin (see `shard!(.., repairs = false)`).
    pub(crate) unreadable: BTreeSet<Arc<str>>,
    /// A record that says no shard, in a directory that no shard claims,
    /// does not read. The code writes the first record of a store before it
    /// claims the store, so the record may belong to any copy on the
    /// machine: it costs every shard there, also one whose code repairs no
    /// damage.
    pub(crate) unowned: bool,
    /// A fault damaged a file of no store (`FileState::struck`), such as the
    /// manifest of a machine. No store reads around it, and a program may
    /// delete every store of a machine whose manifest does not read: it costs
    /// each shard whose code repairs no damage its copy. The others pay for
    /// it as [`machine`](Self::machine).
    pub(crate) struck: bool,
}

impl RecordView {
    /// Whether the record `id` of `shard` is damaged here, or held by a
    /// damaged one.
    pub(crate) fn loses(&self, record: &RecordId) -> bool {
        let (shard, id) = record;
        let mut spans = self.spans.iter();
        self.damaged.contains(record) || spans.any(|(name, span)| name == shard && span.holds(*id))
    }

    /// The records of `shard` where the losses here begin or end.
    pub(crate) fn turns(&self, shard: &Arc<str>) -> BTreeSet<u64> {
        let alone = self.damaged.iter().filter(|(name, _)| name == shard);
        let alone = alone.flat_map(|(_, id)| [Some(*id), id.checked_add(1)]);
        let spans = self.spans.iter().filter(|(name, _)| name == shard);
        let ends = spans.flat_map(|(_, span)| span.turns());
        alone.flatten().chain(ends).collect()
    }

    /// Whether the disk shows no damage and no loss at all.
    pub(crate) fn is_clean(&self) -> bool {
        *self == Self::default()
    }
}

/// The shards a declaration counts for: its own, or, for a record with no
/// shard (an empty name), each shard claimed for the files of its store
/// (`record::claim`, `record::claim_family`): a store that is one copy of
/// several shards names its records once, for all of them.
fn owners(declaration: &Declaration, fault: &Hypothesis) -> Vec<Arc<str>> {
    if declaration.shard.is_empty() {
        fault
            .claimed
            .get(&*declaration.store)
            .map_or_else(Vec::new, |shards| shards.iter().cloned().collect())
    } else {
        vec![Arc::clone(&declaration.shard)]
    }
}

/// The shards claimed in the directory of a declaration's store
/// (`record::claim`, `record::claim_family`).
fn claimed_in(declaration: &Declaration, fault: &Hypothesis) -> Vec<Arc<str>> {
    fault
        .claimed
        .get(&*declaration.store)
        .map_or_else(Vec::new, |shards| shards.iter().cloned().collect())
}

/// Mark in `view` the shards of each directory with damage on bytes with no
/// key (`bare`, with whether some of them do not read): those keyed there,
/// lost there, or claimed there. When there are none, the shards of the
/// `abandoned` keys there: the store is no copy, and its keys still say
/// whose it is. The whole machine when there are none of those either, or
/// when only what is left of a store given up says so, except for damage in
/// those files.
fn cost_bare(
    bare: &BTreeMap<String, BareDamage>,
    (keyed_dirs, abandoned): (&Directories, &Directories),
    lost_keyed: &BTreeMap<&str, BTreeSet<Arc<str>>>,
    fault: &Hypothesis,
    view: &mut RecordView,
) {
    for (directory, damage) in bare {
        let shards: BTreeSet<&Arc<str>> = keyed_dirs
            .get(directory)
            .into_iter()
            .chain(lost_keyed.get(directory.as_str()))
            .chain(fault.claimed.get(directory))
            .flatten()
            .collect();
        let shards = if shards.is_empty() {
            abandoned.get(directory).into_iter().flatten().collect()
        } else {
            shards
        };
        if shards.is_empty() {
            view.machine |= damage.in_use;
        } else {
            // A store reads around wrong bytes with no record, never
            // around a sector it cannot read (`bare_unreadable_in`).
            // Nor beside a record a crash cut (`Hypothesis::cut`).
            if damage.unreadable {
                view.unreadable.extend(shards.iter().map(|s| Arc::clone(s)));
            }
            view.whole.extend(shards.into_iter().cloned());
            // The records there are what a given-up store left: they do not
            // say whose the damaged file is.
            view.machine |= damage.in_use && fault.left.contains(directory);
        }
    }
}

/// The damage of one directory on bytes with no key.
#[derive(Debug, Default)]
struct BareDamage {
    /// Some of the bytes do not read, or the store refuses them as if.
    unreadable: bool,
    /// Some of it is in a file that is not the rest of a store given up
    /// ([`Hypothesis::given_up`]).
    in_use: bool,
}

/// The shards of the keys in each directory.
type Directories = BTreeMap<String, BTreeSet<Arc<str>>>;

/// Key runs of one file: the bytes and the key they carry.
type KeyRuns = Vec<(Range<u64>, Key)>;

/// The declarations that a view looks at on one disk, in the order of their
/// numbers. They can be all of the disk, so they stand in one flat list.
#[derive(Debug, Default)]
pub(crate) struct SeenDeclarations(Vec<Place>);

/// For each declaration, how many bytes of each of its locations carry its
/// key.
type Carried = BTreeMap<u64, BTreeMap<u16, u64>>;

/// What one disk shows of one location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Place {
    /// The declaration, and the location inside it.
    number: u64,
    index: u16,
    /// The bytes that carry its key.
    carried: u64,
    /// Whether any of them is damaged.
    damaged: bool,
}

impl Place {
    /// What the disk shows of a location that the code keeps and of which it
    /// has no byte: one byte says that the hole is there.
    fn of_hole(key: Key) -> Self {
        let (number, index) = split_key(key);
        Self {
            number,
            index,
            carried: 1,
            damaged: false,
        }
    }

    /// The key of the location.
    fn key(&self) -> Key {
        key_of(self.number, usize::from(self.index))
    }
}

/// What one declaration shows on one disk: its locations with a key there.
#[derive(Debug, Clone, Copy)]
struct Seen<'a>(&'a [Place]);

impl Seen<'_> {
    /// The bytes of location `index` that carry its key, and whether any of
    /// them is damaged.
    fn at(self, index: u16) -> (u64, bool) {
        let place = self.0.iter().find(|place| place.index == index);
        place.map_or((0, false), |place| (place.carried, place.damaged))
    }

    fn is_damaged(self) -> bool {
        self.0.iter().any(|place| place.damaged)
    }
}

impl SeenDeclarations {
    /// Put the places in order, and join those of one location.
    fn new(mut places: Vec<Place>) -> Self {
        places.sort_by_key(|place| (place.number, place.index));
        places.dedup_by(|next, first| {
            let same = (next.number, next.index) == (first.number, first.index);
            if same {
                first.carried += next.carried;
                first.damaged |= next.damaged;
            }
            same
        });
        Self(places)
    }

    fn iter(&self) -> impl Iterator<Item = (u64, Seen<'_>)> {
        self.0
            .chunk_by(|a, b| a.number == b.number)
            .map(|places| (places[0].number, Seen(places)))
    }

    /// Forget the declarations `numbers`.
    fn remove(&mut self, numbers: &BTreeSet<u64>) {
        if !numbers.is_empty() {
            self.0.retain(|place| !numbers.contains(&place.number));
        }
    }
}

/// The byte ranges that a fault damages in one file, in order and joined, so
/// that a look at one record does not read them all.
struct Hits(Vec<Range<u64>>);

impl Hits {
    /// The ranges of `damage` in each file that it names.
    fn by_file(damage: &[(String, Range<u64>)]) -> BTreeMap<&str, Self> {
        let mut files: BTreeMap<&str, Vec<Range<u64>>> = BTreeMap::new();
        for (path, hit) in damage {
            files.entry(path).or_default().push(hit.clone());
        }
        let joined = files
            .into_iter()
            .map(|(path, hits)| (path, Self::new(hits)));
        joined.collect()
    }

    fn new(mut hits: Vec<Range<u64>>) -> Self {
        hits.sort_by_key(|hit| (hit.start, hit.end));
        hits.dedup_by(|next, first| {
            let touch = next.start <= first.end;
            if touch {
                first.end = first.end.max(next.end);
            }
            touch
        });
        Self(hits)
    }

    fn overlaps(&self, bytes: &Range<u64>) -> bool {
        let first = self.0.partition_point(|hit| hit.end <= bytes.start);
        self.0.get(first).is_some_and(|hit| overlaps(hit, bytes))
    }
}

/// The shards of `declarations`, each once. The book keeps each name once
/// ([`RecordBook::intern`]), and neighbours in a file are mostly of one
/// shard, so only a change of the name costs a search.
fn distinct_shards<'a>(declarations: impl Iterator<Item = &'a Declaration>) -> BTreeSet<Arc<str>> {
    let mut shards = BTreeSet::new();
    let mut last: Option<&Arc<str>> = None;
    for declaration in declarations {
        if last.is_none_or(|last| !Arc::ptr_eq(last, &declaration.shard)) {
            shards.insert(Arc::clone(&declaration.shard));
            last = Some(&declaration.shard);
        }
    }
    shards
}

impl RecordBook {
    /// The shards whose declarations key some byte of `image`.
    pub(crate) fn shards_keyed_in(&self, image: &FileImage) -> BTreeSet<Arc<str>> {
        distinct_shards(self.declared_in(image))
    }

    /// The declarations with a key in `image`, and those of the records that
    /// the code keeps there and that the disk lost whole (a hole).
    fn declared_in<'a>(&'a self, image: &'a FileImage) -> impl Iterator<Item = &'a Declaration> {
        let keys = image.keys();
        (keys.runs().chain(keys.open_holes()))
            .filter_map(|(_, key)| self.declarations.get(&split_key(key).0))
    }

    /// The shards of the declarations that `keys` name.
    fn shards_of(&self, keys: &[(Range<u64>, Key)]) -> BTreeSet<Arc<str>> {
        keys.iter()
            .filter_map(|(_, key)| self.declarations.get(&split_key(*key).0))
            .filter(|declaration| !declaration.abandoned)
            .map(|declaration| Arc::clone(&declaration.shard))
            .collect()
    }

    /// Whether the declaration of `key` names a shard.
    pub(crate) fn names_shard(&self, key: Key) -> bool {
        self.declarations
            .get(&split_key(key).0)
            .is_some_and(|declaration| !declaration.shard.is_empty())
    }

    /// [`shards_keyed_in`](Self::shards_keyed_in) without the abandoned
    /// declarations: their keys count as no key (rule 6).
    pub(crate) fn shards_alive_in(&self, image: &FileImage) -> BTreeSet<Arc<str>> {
        distinct_shards(
            self.declared_in(image)
                .filter(|declaration| !declaration.abandoned),
        )
    }

    /// The version of the declarations that the disk of `ip` can show: those
    /// of `ip` and those with no owner, or all of them (see
    /// `Declarations::shared`).
    pub(super) fn version_of(&self, ip: IpAddr) -> [Option<Version>; 2] {
        let declarations = &self.declarations;
        if declarations.shared.is_some() {
            return [declarations.shared, None];
        }
        [Some(ip), None].map(|owner| declarations.versions.get(&owner).copied())
    }

    /// Keep a `record!` call made by a task of `owner`, and give back its
    /// number.
    pub(crate) fn declare(&mut self, owner: Option<IpAddr>, record: Record) -> u64 {
        assert!(
            !record.locations.is_empty(),
            "record! of `{}` {} at {} names no location",
            record.shard,
            record.id,
            record.site
        );
        assert!(
            record.locations.len() < 1 << LOCATION_BITS,
            "record! at {} names too many locations",
            record.site
        );
        let locations: Box<[Location]> = record
            .locations
            .into_iter()
            .map(|location| {
                let path = self.intern(&normalize_path(&location.path));
                let landed = location.bytes.is_empty();
                let unwritten = if landed {
                    Vec::new()
                } else {
                    vec![location.bytes.clone()]
                };
                Location {
                    path,
                    bytes: location.bytes,
                    unwritten,
                    landed,
                    adopted: Vec::new(),
                    retired: false,
                    overtaken: None,
                    kept: location.kept,
                    absent: Box::default(),
                }
            })
            .collect();
        let store = self.intern(directory_of(&locations[0].path));
        let shard = self.intern(&record.shard);
        let stands = match record.stands {
            Stands::For(ids) => Some(ids),
            // A rewrite takes the range of the copy that it goes on with
            // (`goes_on`).
            Stands::Itself | Stands::AsBefore => None,
        }
        .filter(|ids| !ids.is_empty());
        let number = self.next;
        self.next += 1;
        if stands.is_some() || self.standing.contains_key(&record.id) {
            let copies = self.standing.entry(record.id).or_default();
            copies.insert(number, stands);
        }
        self.declarations.insert(
            number,
            Declaration {
                owner,
                shard,
                id: record.id,
                store,
                locations,
                abandoned: false,
                held: false,
                repairs_hole: false,
            },
        );
        self.pending.push(number);
        number
    }

    /// The earlier copies of the record of declaration `number` that its
    /// owner finished writing in the same store, the last one first.
    fn written_before(&self, number: u64) -> impl Iterator<Item = u64> + '_ {
        let new = self.declarations.get(&number);
        let copies = new.and_then(|new| self.standing.get(&new.id));
        copies
            .into_iter()
            .flat_map(move |copies| copies.range(..number).rev())
            .map(|(old, _)| *old)
            .filter(|old| !self.is_pending(*old))
            .filter(move |old| {
                let old = self.declarations.get(old);
                old.zip(new).is_some_and(|(old, new)| {
                    !old.abandoned
                        && old.owner == new.owner
                        && old.shard == new.shard
                        && old.store == new.store
                })
            })
    }

    /// The declaration `number` writes the copy `old` of the record `id`
    /// again as it was: it holds what that one holds.
    fn goes_on(&mut self, id: u64, (old, number): (u64, u64)) {
        let stands = self.stands_of(id, old);
        if let Some(copies) = self.standing.get_mut(&id) {
            copies.insert(number, stands);
            self.declarations.changed(number);
        }
    }

    /// What the declaration `number` of the record `id` holds beside it.
    fn stands_of(&self, id: u64, number: u64) -> Option<Range<u64>> {
        self.standing.get(&id)?.get(&number)?.clone()
    }

    /// The path, the bytes and the key of each location of declaration
    /// `number`.
    fn locations_of(&self, number: u64) -> Vec<(Arc<str>, Range<u64>, Key)> {
        self.declarations
            .get(&number)
            .map_or_else(Vec::new, |declaration| {
                declaration
                    .locations
                    .iter()
                    .enumerate()
                    .map(|(index, at)| {
                        (
                            Arc::clone(&at.path),
                            at.bytes.clone(),
                            key_of(number, index),
                        )
                    })
                    .collect()
            })
    }

    /// Whether `key` belongs to an earlier declaration of the same record,
    /// in the same store, as declaration `number`.
    fn same_record(&self, key: Key, number: u64) -> bool {
        let (earlier, _) = split_key(key);
        if earlier >= number {
            return false;
        }
        match (
            self.declarations.get(&earlier),
            self.declarations.get(&number),
        ) {
            (Some(old), Some(new)) => {
                old.shard == new.shard && old.id == new.id && old.store == new.store
            }
            _ => false,
        }
    }

    /// The location of `key`, to change it.
    fn edit_location(&mut self, key: Key) -> Option<&mut Location> {
        let (number, index) = split_key(key);
        let declaration = self.declarations.edit(number)?;
        declaration.locations.get_mut(usize::from(index))
    }

    /// The code took `keys` off some of their bytes for good (see
    /// [`Location::retired`]).
    pub(crate) fn retire(&mut self, keys: impl IntoIterator<Item = Key>) {
        for key in keys {
            if let Some(location) = self.edit_location(key) {
                location.retired = true;
                location.adopted.clear();
                if let Some(taken) = &mut location.overtaken {
                    taken.given.clear();
                }
            }
        }
    }

    /// The code took the keys of `runs` off these bytes of `file`, with a
    /// write or a truncation. Until a sync, a crash can give them back.
    pub(crate) fn give_away(&mut self, file: FileId, runs: Vec<(Range<u64>, Key)>) {
        for (bytes, key) in runs {
            let Some(location) = self.edit_location(key) else {
                continue;
            };
            location.adopted.clear();
            if !location.retired {
                let taken = location.overtaken.get_or_insert_default();
                taken.given.push((file, bytes));
                self.overtaken.insert(split_key(key).0);
            }
        }
    }

    /// The parts of `bytes` in `file` that the earlier declarations `old` of
    /// the record of declaration `number` gave to other records. A crash or a
    /// dead boot cut an abandoned declaration, so nothing says that the code
    /// ever had the rest of it.
    fn others_in(
        &self,
        (file, image): (FileId, &FileImage),
        bytes: &Range<u64>,
        (number, old): (u64, &[Key]),
    ) -> OfOthers {
        let mut others = OfOthers::default();
        let was_cut = |key: &Key| {
            let by = self.declarations.get(&split_key(*key).0);
            by.is_none_or(|by| by.abandoned)
        };
        if old.iter().any(was_cut) {
            return others;
        }
        for (run, key) in image.keys().overlapping(bytes.clone()) {
            if split_key(key).0 == number || self.same_record(key, number) {
                continue;
            }
            for part in split_by_sector(&run) {
                if image.is_durable(&part) {
                    others.durable.push(part);
                } else {
                    others.volatile.push((file, part));
                }
            }
        }
        others
    }

    /// The location `key` adopted `bytes`, which an earlier declaration of
    /// its record held: they are landed for it. `others` are the parts of the
    /// location that another record has now, for good or until a crash.
    /// `is_gone` says that the code keeps the location and that the disk has
    /// nothing of it: all of it is a hole.
    fn adopted(&mut self, key: Key, (bytes, is_gone): (&[Range<u64>], bool), others: &OfOthers) {
        let number = split_key(key).0;
        let mut has_hole = false;
        let mut has_padding = false;
        if let Some(location) = self.edit_location(key) {
            for run in bytes {
                cut_from(&mut location.unwritten, run);
                location.landed = true;
                location.adopted.push(run.clone());
            }
            if location.kept && (is_gone || !bytes.is_empty()) {
                // The code writes no more here. When it does all the same,
                // the write keeps the key, as one over adopted bytes.
                let mut absent = std::mem::take(&mut location.unwritten);
                location.adopted.extend(absent.iter().cloned());
                // What the code gave to another record is no hole. While a
                // crash can take the other record back, it still is one.
                for part in &others.durable {
                    cut_from(&mut absent, part);
                }
                has_hole = !absent.is_empty();
                has_padding = !others.volatile.is_empty();
                location.absent = absent.into();
                if has_padding || !others.durable.is_empty() {
                    let taken = location.overtaken.get_or_insert_default();
                    taken.durable.extend(others.durable.iter().cloned());
                    taken.padding.extend(others.volatile.iter().cloned());
                }
            }
        }
        if has_hole {
            crate::assert_reachable!("fault engine: a kept record has a hole");
            self.holed.insert(number);
        }
        if has_padding {
            self.overtaken.insert(number);
        }
        if is_gone || !bytes.is_empty() {
            self.adopting.insert(number);
        }
        if let Some(declaration) = self.declarations.edit(number)
            && declaration
                .locations
                .iter()
                .any(|at| at.kept && !at.adopted.is_empty())
        {
            // The code holds the record already, so the declaration waits
            // for nothing. The writes of the other locations keep the key.
            declaration.held = true;
            for at in declaration.locations.iter_mut().filter(|at| !at.kept) {
                at.adopted.append(&mut at.unwritten);
            }
        }
        self.drop_landed([number]);
    }

    /// The copy of the record of declaration `number` before it, when that one
    /// had a hole or repairs one. Not when the code wrote the record whole in
    /// another place since then.
    fn holed_before(&self, number: u64) -> Option<u64> {
        let is_copy = |old: &u64| {
            self.same_record(key_of(*old, 0), number)
                && (self.declarations.get(old)).is_some_and(|old| !old.abandoned)
        };
        let old = *self.holed.range(..number).rev().find(|old| is_copy(old))?;
        let mut since = self.declarations.range(old + 1..number);
        let is_replaced = since.any(|(new, _)| is_copy(new) && !self.is_pending(*new));
        (!is_replaced).then_some(old)
    }

    /// The holes of declaration `old`, when the disk shows it (`now` are the
    /// keys there), and the last sync (`durable`) does not hold all of it.
    fn holes_of<'a>(
        &self,
        old: u64,
        now: impl IntoIterator<Item = &'a KeyMap>,
        durable: impl IntoIterator<Item = &'a KeyMap>,
    ) -> Option<Repaired> {
        let declaration = self.declarations.get(&old)?;
        let mut locations = declaration.locations.iter();
        if !self.carried(now).contains_key(&old) || locations.any(|at| at.is_retired(Reading::Now))
        {
            return None;
        }
        let holes: Holed = if declaration.repairs_hole {
            let durable = self.carried(durable);
            let holds = |(index, at): (u16, &Location)| {
                let carried = durable.get(&old).and_then(|places| places.get(&index));
                at.holds(Reading::Now, carried.copied().unwrap_or_default())
            };
            if (0u16..).zip(&declaration.locations).all(holds) {
                return None;
            }
            self.owed.get(&old).cloned().unwrap_or_default()
        } else {
            let holes = declaration.locations.iter().flat_map(|at| {
                let holes = at.absent.iter();
                holes.map(|hole| (Arc::clone(&at.path), hole.clone()))
            });
            holes.collect()
        };
        (!holes.is_empty()).then_some(Repaired(old, holes))
    }

    /// Whether the code keeps a location of declaration `number`.
    fn keeps_any(&self, number: u64) -> bool {
        let declaration = self.declarations.get(&number);
        declaration.is_some_and(|by| by.locations.iter().any(|at| at.kept))
    }

    /// Declaration `number` repairs `holes` in place (see
    /// `RecordBook::owed`).
    fn repairs(&mut self, number: u64, holes: Holed) {
        crate::assert_reachable!("fault engine: the code repairs a hole in place");
        if let Some(declaration) = self.declarations.edit(number) {
            declaration.repairs_hole = true;
            self.holed.insert(number);
            self.owed.insert(number, holes);
        }
    }

    /// Whether declaration `number` still waits for a write.
    fn is_pending(&self, number: u64) -> bool {
        self.pending.binary_search(&number).is_ok()
    }

    /// Forget the pending declarations that wait for no write any more. It
    /// looks only at `touched`, so each change of `Location::unwritten` must
    /// pass its declaration here. It also looks at the ones declared since the
    /// last call: a declaration with no byte to write waits for nothing.
    fn drop_landed(&mut self, touched: impl IntoIterator<Item = u64>) {
        let fresh = self
            .pending
            .partition_point(|number| *number < self.fresh_from);
        let mut numbers = self.pending[fresh..].to_vec();
        numbers.extend(touched);
        self.fresh_from = self.next;
        for number in numbers {
            let waits = self.declarations.get(&number).is_some_and(|declaration| {
                let mut locations = declaration.locations.iter();
                locations.any(|location| !location.unwritten.is_empty())
            });
            if !waits && let Ok(at) = self.pending.binary_search(&number) {
                self.pending.remove(at);
                self.declarations.changed(number);
            }
        }
    }

    /// The one copy of `name` the book keeps.
    fn intern(&mut self, name: &str) -> Arc<str> {
        if let Some(kept) = self.names.get(name) {
            return Arc::clone(kept);
        }
        let kept: Arc<str> = name.into();
        self.names.insert(Arc::clone(&kept));
        kept
    }

    /// The keys a write of `bytes` to `path` by a task of `owner` gives its
    /// bytes: the locations of that owner on that file that it covers and
    /// that wait for a write. A later declaration wins over an earlier one on
    /// the same bytes. An earlier one may still wait for a write that failed,
    /// beside a later one that adopted the same bytes. The keys come back in
    /// the order of the bytes, and do not overlap. They change nothing until
    /// the write lands ([`landed`](Self::landed)): the code makes a write
    /// that fails again, and its bytes then take the same keys.
    pub(crate) fn keys_for_write(
        &self,
        owner: Option<IpAddr>,
        path: &str,
        bytes: Range<u64>,
    ) -> Vec<(Range<u64>, Key)> {
        let covered = |part: &Range<u64>| part.start.max(bytes.start)..part.end.min(bytes.end);
        // Each part of the bytes that a declaration claims, after the number
        // that ranks the claim (`None`: below each other claim).
        let mut claims: Vec<(Option<u64>, Key, Range<u64>)> = Vec::new();
        for (number, declaration) in self.of_owner(&self.pending, owner) {
            for (key, location) in declaration.locations_in(number, path) {
                let parts = location.unwritten.iter().map(covered);
                claims.extend(parts.map(|part| (Some(number), key, part)));
            }
        }
        claims.retain(|(_, _, part)| !part.is_empty());
        let waiting = claims.len();
        for (number, declaration) in self.of_owner(&self.adopting, owner) {
            for (key, location) in declaration.locations_in(number, path) {
                for part in location.adopted.iter().map(covered) {
                    // The code said that it writes no more of a kept
                    // location. So a declaration of another record that
                    // waits for these bytes is the more likely writer, and
                    // the kept one only stands above those of its own record.
                    let rank = if location.kept {
                        let own = claims[..waiting].iter().filter(|(_, other, at)| {
                            overlaps(at, &part) && self.same_record(*other, number)
                        });
                        own.filter_map(|(rank, ..)| *rank).max()
                    } else {
                        Some(number)
                    };
                    claims.push((rank, key, part));
                }
            }
        }
        // A sort that keeps the order of equal ranks: the kept location,
        // which comes after the declarations that wait, wins there.
        claims.sort_by_key(|(rank, ..)| *rank);
        let mut map = KeyMap::default();
        for (_, key, part) in claims.into_iter().filter(|(.., part)| !part.is_empty()) {
            map.assign(part, key);
        }
        map.runs().collect()
    }

    /// The declarations of `owner` among `numbers`.
    fn of_owner<'a>(
        &'a self,
        numbers: impl IntoIterator<Item = &'a u64> + 'a,
        owner: Option<IpAddr>,
    ) -> impl Iterator<Item = (u64, &'a Declaration)> + 'a {
        numbers.into_iter().filter_map(move |number| {
            let declaration = self.declarations.get(number)?;
            (declaration.owner == owner).then_some((*number, declaration))
        })
    }

    /// The keys that the bytes of a write take when it lands: `keys`, which it
    /// got when the program made it. The code may have declared the same
    /// record again since then. Where that declaration has the bytes, because
    /// it adopted them or because its own write landed first, they stay its
    /// bytes. `held` names the keys that they have there now, in the file at
    /// `path`. Where it repairs a hole, the write fills that hole.
    fn keys_at_landing(
        &self,
        keys: &[(Range<u64>, Key)],
        (path, held): (&str, &KeyMap),
    ) -> Vec<(Range<u64>, Key)> {
        let mut map = KeyMap::default();
        for (bytes, key) in keys {
            map.assign(bytes.clone(), *key);
            for (run, later) in held.overlapping(bytes.clone()) {
                if self.same_record(*key, split_key(later).0) {
                    map.assign(run, later);
                }
            }
            for (hole, later) in self.owed_on(path, bytes) {
                if self.same_record(*key, split_key(later).0) {
                    map.assign(hole, later);
                }
            }
        }
        map.runs().collect()
    }

    /// The parts of `bytes` in `path` where a declaration repairs a hole, each
    /// with the key of its location there (see `RecordBook::owed`).
    fn owed_on(&self, path: &str, bytes: &Range<u64>) -> Vec<(Range<u64>, Key)> {
        let mut parts = Vec::new();
        for (number, holes) in &self.owed {
            let declaration = self.declarations.get(number);
            let Some(declaration) = declaration.filter(|by| !by.abandoned) else {
                continue;
            };
            for (at, hole) in holes {
                let part = hole.start.max(bytes.start)..hole.end.min(bytes.end);
                if **at == *path
                    && !part.is_empty()
                    && let Some(key) = declaration.key_on(*number, path, &part)
                {
                    parts.push((part, key));
                }
            }
        }
        parts
    }

    /// The write that carried `keys` to `file` landed: its locations are
    /// written there, and a declaration with every location written is no
    /// longer pending. The bytes are gone for the earlier declarations that
    /// waited for them: no later write gives them their key. `shown` are the
    /// keys that the bytes took ([`keys_at_landing`](Self::keys_at_landing)):
    /// a write that landed after a later one did not bring the record there.
    pub(crate) fn landed(
        &mut self,
        file: FileId,
        keys: &[(Range<u64>, Key)],
        shown: &[(Range<u64>, Key)],
    ) {
        let mut touched: Vec<u64> = Vec::new();
        // Most writes land for one owner and one declared path.
        let mut landed: BTreeMap<(Option<IpAddr>, Arc<str>), LandedRuns> = BTreeMap::new();
        for (bytes, key) in keys {
            let (number, index) = split_key(*key);
            let Some(declaration) = self.declarations.edit(number) else {
                continue;
            };
            let owner = declaration.owner;
            if let Some(location) = declaration.locations.get_mut(usize::from(index)) {
                // Where the code declared it: a rename can move the file while
                // the write is on its way.
                let place = (owner, Arc::clone(&location.path));
                (landed.entry(place).or_default()).push((bytes.clone(), number));
                cut_from(&mut location.unwritten, bytes);
                location.landed = true;
                cut_from(&mut location.adopted, bytes);
                let own = shown.iter().filter(|(_, by)| by == key);
                for (run, _) in own.filter(|(run, _)| overlaps(run, bytes)) {
                    let run = run.start.max(bytes.start)..run.end.min(bytes.end);
                    if !location.absent.is_empty() {
                        let mut absent = std::mem::take(&mut location.absent).into_vec();
                        cut_from(&mut absent, &run);
                        location.absent = absent.into();
                    }
                    if let Some(taken) = &mut location.overtaken {
                        taken.forget(&run);
                    }
                }
            }
            touched.push(number);
        }
        for ((owner, path), runs) in &landed {
            self.overtake(*owner, (file, path), runs, &mut touched);
        }
        let declarations = &self.declarations;
        self.adopting.retain(|number| {
            let adopted = |declaration: &Declaration| {
                let mut locations = declaration.locations.iter();
                locations.any(|location| !location.adopted.is_empty())
            };
            declarations.get(number).is_some_and(adopted)
        });
        self.drop_landed(touched);
    }

    /// The bytes `runs` of `file` carry the keys of the declarations with
    /// these numbers now, which `owner` declared for the file at `path`: take
    /// them from the earlier declarations of `owner` that still wait for a
    /// write there, and name those in `touched`.
    fn overtake(
        &mut self,
        owner: Option<IpAddr>,
        (file, path): (FileId, &str),
        runs: &[(Range<u64>, u64)],
        touched: &mut Vec<u64>,
    ) {
        // The runs are in the order of the bytes, so those that reach into a
        // location stand together.
        let taken_from = |number: u64, at: &Location| {
            let (start, end) = (at.bytes.start, at.bytes.end);
            let first = runs.partition_point(|(run, _)| run.end <= start);
            let reach = runs[first..]
                .iter()
                .take_while(move |(run, _)| run.start < end);
            let later = reach.filter(move |(_, winner)| number < *winner);
            later.map(|(run, _)| run)
        };
        let waits = |at: &Location, run: &Range<u64>| {
            let mut parts = at.unwritten.iter().chain(&at.adopted);
            parts.any(|part| overlaps(part, run))
        };
        let losers: BTreeSet<u64> = self
            .of_owner(self.pending.iter().chain(&self.adopting), owner)
            .filter(|(number, by)| {
                let mut locations = by.locations_in(*number, path);
                locations.any(|(_, at)| taken_from(*number, at).any(|run| waits(at, run)))
            })
            .map(|(number, _)| number)
            .collect();
        for number in losers {
            let Some(declaration) = self.declarations.edit(number) else {
                continue;
            };
            for location in &mut declaration.locations {
                if *location.path != *path {
                    continue;
                }
                let taken: Vec<Range<u64>> = taken_from(number, location)
                    .filter(|run| waits(location, run))
                    .map(|run| run.start.max(location.bytes.start)..run.end.min(location.bytes.end))
                    .collect();
                for part in taken {
                    cut_from(&mut location.unwritten, &part);
                    cut_from(&mut location.adopted, &part);
                    let overtaken = location.overtaken.get_or_insert_default();
                    // What another record had already stays what it was.
                    let mut rest = vec![part];
                    for (_, padding) in overtaken.padding.iter().filter(|(at, _)| *at == file) {
                        cut_from(&mut rest, padding);
                    }
                    for part in rest {
                        overtaken.forget(&part);
                        overtaken.volatile.push((file, part));
                    }
                }
            }
            self.overtaken.insert(number);
            touched.push(number);
        }
    }

    /// A sync of `file` ended, and `is_durable` says which of its bytes no
    /// crash takes back now (see [`Overtaken`]). The bytes carry `keys`.
    pub(crate) fn synced(
        &mut self,
        (file, keys): (FileId, &KeyMap),
        is_durable: impl Fn(&Range<u64>) -> bool,
    ) {
        self.settle_overtaken((file, keys), Settling::Synced(&is_durable));
    }

    /// `sectors` of `file` hold their durable bytes again, and the file
    /// carries `keys` now.
    pub(crate) fn taken_back(&mut self, file: (FileId, &KeyMap), sectors: &BTreeSet<u64>) {
        self.settle_overtaken(file, Settling::TakenBack(sectors));
    }

    /// A crash left the unsynced bytes of `file` in the sectors `kept` only,
    /// and the disk shows `image` now. The file had `durable` durable bytes
    /// before.
    pub(crate) fn kept_new(
        &mut self,
        (file, image): (FileId, &FileImage),
        durable: u64,
        kept: &BTreeSet<u64>,
    ) {
        // The crash kept a truncation when the file is shorter than its
        // durable bytes were.
        let size = image.size();
        let cut_at = if size < durable { size } else { u64::MAX };
        self.settle_overtaken((file, image.keys()), Settling::Crashed { kept, cut_at });
    }

    /// No name leads to `file` any more, and no crash brings one back: what
    /// the code gave away there is given away for good.
    pub(crate) fn deleted(&mut self, file: FileId) {
        self.settle_overtaken((file, &KeyMap::default()), Settling::Deleted);
    }

    /// A crash or a failed writeback gave bytes back, and a file carries
    /// `keys` now: a kept record has no hole where its key is.
    fn fill_holes(&mut self, keys: &KeyMap) {
        if self.holed.is_empty() {
            return;
        }
        for (run, key) in keys.runs() {
            let (number, index) = split_key(key);
            let has_hole = self.holed.contains(&number)
                && (self.declarations.get(&number))
                    .and_then(|by| by.locations.get(usize::from(index)))
                    .is_some_and(|at| at.absent.iter().any(|hole| overlaps(hole, &run)));
            if has_hole && let Some(location) = self.edit_location(key) {
                let mut absent = std::mem::take(&mut location.absent).into_vec();
                cut_from(&mut absent, &run);
                location.absent = absent.into();
            }
        }
    }

    /// Settle what the code gave to other bytes in `file`, which carries
    /// `keys` now.
    fn settle_overtaken(&mut self, (file, keys): (FileId, &KeyMap), how: Settling<'_>) {
        if matches!(how, Settling::TakenBack(_) | Settling::Crashed { .. }) {
            self.fill_holes(keys);
        }
        let declarations = &mut self.declarations;
        let waits_for = |at: &Location, of: Option<FileId>| {
            let taken = at.overtaken.as_ref();
            let mut files = taken.into_iter().flat_map(|taken| taken.waits_for());
            files.any(|at| of.is_none_or(|of| at == of))
        };
        self.overtaken.retain(|number| {
            let Some(declaration) = declarations.get(number) else {
                return false;
            };
            if declaration.abandoned {
                return false;
            }
            if (declaration.locations.iter()).any(|at| waits_for(at, Some(file)))
                && let Some(declaration) = declarations.edit(*number)
            {
                for (index, location) in declaration.locations.iter_mut().enumerate() {
                    location.settle(key_of(*number, index), (file, keys), how);
                }
            }
            (declarations.get(number))
                .is_some_and(|by| by.locations.iter().any(|at| waits_for(at, None)))
        });
    }

    /// The boot of the process at `ip` ended (a crash, a wipe, an exit at
    /// the end of a grace period): its pending declarations end, and the writes they wait for never come.
    pub(crate) fn crashed(&mut self, ip: IpAddr) {
        let declarations = &mut self.declarations;
        let is_of_boot = |declarations: &Declarations, number: &u64| {
            (declarations.get(number)).is_some_and(|declaration| declaration.owner == Some(ip))
        };
        self.pending.retain(|number| {
            let of_boot = is_of_boot(declarations, number);
            if of_boot && let Some(declaration) = declarations.edit(*number) {
                declaration.abandoned = !declaration.repairs_hole;
            }
            !of_boot
        });
        // A new boot writes nothing it declared before.
        self.adopting.retain(|number| {
            let of_boot = is_of_boot(declarations, number);
            if of_boot && let Some(declaration) = declarations.edit(*number) {
                for location in &mut declaration.locations {
                    location.adopted.clear();
                }
            }
            !of_boot && declarations.contains_key(number)
        });
    }

    /// The declarations keyed on `images` that a location does not hold
    /// though the code did not take it away: the ones a crash tore.
    pub(crate) fn torn<'a>(&self, images: impl IntoIterator<Item = &'a FileImage>) -> Vec<u64> {
        self.carried(images.into_iter().map(FileImage::keys))
            .into_iter()
            .filter(|(number, locations)| self.is_torn(*number, locations))
            .map(|(number, _)| number)
            .collect()
    }

    /// The declarations that carry their key on fewer bytes in `after` than
    /// in `before`.
    pub(crate) fn taken<'a>(
        &self,
        before: impl IntoIterator<Item = &'a KeyMap>,
        after: impl IntoIterator<Item = &'a KeyMap>,
    ) -> BTreeSet<u64> {
        let after = self.carried(after);
        self.carried(before)
            .into_iter()
            .filter(|(number, locations)| {
                locations.iter().any(|(index, bytes)| {
                    let kept = after.get(number).and_then(|kept| kept.get(index));
                    kept.is_none_or(|kept| kept < bytes)
                })
            })
            .map(|(number, _)| number)
            .collect()
    }

    /// Whether `ip` may hold a record with a hole in a location that it
    /// keeps (see `Location::absent`) or repairs (see `RecordBook::owed`).
    pub(crate) fn may_hold_holes(&self, ip: IpAddr) -> bool {
        self.holed
            .iter()
            .filter_map(|number| self.declarations.get(number))
            .any(|by| by.owner == Some(ip) && (by.has_hole() || by.repairs_hole))
    }

    /// The declarations that the process at `ip` still writes.
    pub(crate) fn pending_of(&self, ip: IpAddr) -> BTreeSet<u64> {
        self.pending
            .iter()
            .copied()
            .filter(|number| {
                self.declarations
                    .get(number)
                    .is_some_and(|declaration| declaration.owner == Some(ip))
            })
            .collect()
    }

    /// The files that share a declaration with a file of the declarations
    /// `numbers`, and hold none of those: the hint file beside the data file
    /// of an entry, which the header of the pair names. The files of a cut
    /// record are not among them: more damage on a record that is torn
    /// already changes nothing, and a twin (both copies are its locations)
    /// is read from its other copy.
    pub(crate) fn files_beside(&self, numbers: &BTreeSet<u64>) -> BTreeSet<Arc<str>> {
        let held: BTreeSet<(Option<IpAddr>, &Arc<str>)> = numbers
            .iter()
            .filter_map(|number| self.declarations.get(number))
            .flat_map(|cut| cut.locations.iter().map(|at| (cut.owner, &at.path)))
            .collect();
        if held.is_empty() {
            return BTreeSet::new();
        }
        let holds = |owner, path| held.contains(&(owner, path));
        self.declarations
            .values()
            .filter(|beside| {
                let mut locations = beside.locations.iter();
                locations.any(|at| holds(beside.owner, &at.path))
            })
            .flat_map(|beside| beside.locations.iter().map(|at| (beside.owner, &at.path)))
            .filter(|(owner, path)| !holds(*owner, path))
            .map(|(_, path)| Arc::clone(path))
            .collect()
    }

    /// The declarations still being written that hold a location in `path`.
    pub(crate) fn pending_in(&self, ip: IpAddr, path: &str) -> BTreeSet<u64> {
        let mut pending = self.pending_of(ip);
        pending.retain(|number| {
            self.declarations
                .get(number)
                .is_some_and(|cut| cut.locations.iter().any(|at| *at.path == *path))
        });
        pending
    }

    /// What `bytes` with `key` show, when `damaged` says whether some of them
    /// are damaged: nothing for a declaration that the book forgot.
    fn place_of(&self, bytes: &Range<u64>, key: Key, damaged: bool) -> Option<Place> {
        let (number, index) = split_key(key);
        let location = self
            .declarations
            .get(&number)?
            .locations
            .get(usize::from(index));
        Some(Place {
            number,
            index,
            carried: location.map_or(0, |at| overlap(bytes, &at.bytes)),
            damaged,
        })
    }

    /// Whether declaration `number`, which a disk shows at `places`, changes
    /// a view only through its shard, the files it joins and the older copies
    /// it replaces: it is whole there with no damage, or gone in part by the
    /// code's own act, and the code does not write it.
    fn is_quiet(
        &self,
        number: u64,
        declaration: &Declaration,
        places: &[(Arc<str>, Place)],
    ) -> bool {
        let carried = |index: usize| -> u64 {
            let places = places.iter().map(|(_, place)| place);
            let here = places.filter(|place| usize::from(place.index) == index);
            here.map(|place| place.carried).sum()
        };
        !declaration.abandoned
            && !declaration.repairs_hole
            && !declaration.held
            && !self.is_pending(number)
            && !matches!(declaration.joins(), Joins::More)
            && places.iter().all(|(_, place)| !place.damaged)
            && declaration.locations.iter().enumerate().all(|(index, at)| {
                at.adopted.is_empty()
                    && at.absent.is_empty()
                    && !at.has_given()
                    && (at.retired || at.holds(Reading::Now, carried(index)))
            })
    }

    /// Whether `maps` hold a declaration whole that is neither pending nor
    /// abandoned.
    pub(crate) fn any_whole<'a>(&self, maps: impl IntoIterator<Item = &'a KeyMap>) -> bool {
        self.carried(maps).iter().any(|(number, locations)| {
            !self.is_pending(*number)
                && self.declarations.get(number).is_some_and(|declaration| {
                    let mut places = (0u16..).zip(&declaration.locations);
                    !declaration.abandoned
                        && !declaration.has_hole()
                        && places.all(|(index, at)| {
                            let carried = locations.get(&index).copied().unwrap_or_default();
                            at.is_retired(Reading::Now) || at.holds(Reading::Now, carried)
                        })
                })
        })
    }

    /// Whether a location of declaration `number` does not hold its record,
    /// when `locations` says how many of its bytes carry its key.
    fn is_torn(&self, number: u64, locations: &BTreeMap<u16, u64>) -> bool {
        self.declarations.get(&number).is_some_and(|declaration| {
            let carried = |index| locations.get(&index).copied().unwrap_or_default();
            declaration.tears(Reading::Now, carried)
        })
    }

    /// How many bytes of each location of each declaration carry its key.
    fn carried<'a>(&self, maps: impl IntoIterator<Item = &'a KeyMap>) -> Carried {
        let mut carried = Carried::new();
        for map in maps {
            for (bytes, key) in map.runs() {
                let (number, index) = split_key(key);
                let inside = self
                    .declarations
                    .get(&number)
                    .and_then(|declaration| declaration.locations.get(usize::from(index)))
                    .map_or(0, |at| overlap(&bytes, &at.bytes));
                *carried.entry(number).or_default().entry(index).or_default() += inside;
            }
            for (_, key) in map.open_holes() {
                let hole = Place::of_hole(key);
                let locations = carried.entry(hole.number).or_default();
                *locations.entry(hole.index).or_default() += hole.carried;
            }
        }
        carried
    }

    /// Abandon the declarations `numbers` that a crash tore (see
    /// [`Declaration::abandoned`]).
    pub(crate) fn abandon(&mut self, numbers: Vec<u64>) {
        for number in numbers {
            if let Some(declaration) = self.declarations.edit(number) {
                declaration.abandoned |= !declaration.repairs_hole;
            }
        }
    }

    /// The code of `owner` gives up what it wrote in `places`: each
    /// declaration with bytes there never finished
    /// ([`Declaration::abandoned`]).
    pub(crate) fn withdraw(&mut self, owner: IpAddr, places: &[(String, Range<u64>)]) {
        let meets = |at: &Location| {
            let mut places = places.iter();
            places.any(|(path, bytes)| *at.path == **path && overlaps(&at.bytes, bytes))
        };
        let given_up: Vec<u64> = self
            .of_owner(self.declarations.keys(), Some(owner))
            .filter(|(_, by)| by.locations.iter().any(meets))
            .map(|(number, _)| number)
            .collect();
        for number in &given_up {
            if let Ok(at) = self.pending.binary_search(number) {
                self.pending.remove(at);
            }
            self.adopting.remove(number);
            if let Some(declaration) = self.declarations.edit(*number) {
                declaration.abandoned = true;
            }
        }
    }

    /// Whether the book holds many more declarations than at its last
    /// sweep, so a sweep of the dead ones is worth a pass over the disks.
    pub(crate) fn wants_sweep(&self) -> bool {
        self.declarations.len() > 2 * self.swept_at + 1024
    }

    /// Forget every declaration that is not pending and has no key on any
    /// of `images`, nor lost one there to a torn write.
    pub(crate) fn sweep<'a>(&mut self, images: impl IntoIterator<Item = &'a FileImage>) {
        let mut live: BTreeSet<u64> = self.pending.iter().copied().collect();
        for image in images {
            for map in [image.keys(), image.durable_keys()] {
                let keys = map.runs().chain(map.open_holes());
                live.extend(keys.map(|(_, key)| split_key(key).0));
            }
            live.extend(image.torn_keys().map(|key| split_key(key).0));
        }
        self.declarations.keep_only(&live);
        let declarations = &self.declarations;
        for numbers in [&mut self.adopting, &mut self.holed, &mut self.overtaken] {
            numbers.retain(|number| declarations.contains_key(number));
        }
        (self.owed).retain(|number, _| declarations.contains_key(number));
        self.standing.retain(|_, copies| {
            copies.retain(|number, _| declarations.contains_key(number));
            !copies.is_empty()
        });
        self.swept_at = self.declarations.len();
    }

    /// Add to `runs`, the keys on `path`, the holes of the records that the
    /// code keeps there: no write brought them a key, and the record is
    /// damaged there already, so damage in a hole costs nothing more.
    fn add_holes_in(&self, path: &str, seen: &SeenDeclarations, runs: &mut KeyRuns) {
        if self.holed.is_empty() {
            return;
        }
        let mut holes = Vec::new();
        for (number, seen) in seen
            .iter()
            .filter(|(number, _)| self.holed.contains(number))
        {
            let Some(declaration) = self.declarations.get(&number) else {
                continue;
            };
            for (index, location) in declaration.locations.iter().enumerate() {
                let carried = seen.at(u16::try_from(index).unwrap_or(u16::MAX)).0;
                if *location.path == *path && location.shows_hole(carried) {
                    let key = key_of(number, index);
                    holes.extend(location.absent.iter().map(|part| (part.clone(), key)));
                }
            }
            let owed = self.owed.get(&number).into_iter().flatten();
            for (at, hole) in owed.filter(|(at, _)| **at == *path) {
                holes.extend((declaration.key_on(number, at, hole)).map(|key| (hole.clone(), key)));
            }
        }
        for (hole, key) in holes {
            // Another record can stand in the hole since.
            let free: Vec<Range<u64>> = gaps_in(runs, hole).collect();
            runs.extend(free.into_iter().map(|part| (part, key)));
            runs.sort_by_key(|(run, _)| run.start);
        }
    }

    /// The shards of the keys in each directory of the disk: of the keys that
    /// count, and of the `abandoned` ones, which count as no key (rule 6).
    /// A record with no shard keys the shards claimed in its directory.
    fn directories_of(
        &self,
        side: &Side,
        looked: &Looked<'_>,
        abandoned: &BTreeSet<u64>,
        fault: &Hypothesis,
    ) -> [Directories; 2] {
        let mut dirs = [Directories::new(), Directories::new()];
        for (directory, shards) in side.quiet_shards(self, looked) {
            if !shards.is_empty() {
                dirs[0].insert(directory.to_string(), shards);
            }
        }
        for (number, places) in looked {
            let Some(declaration) = self.declarations.get(number) else {
                continue;
            };
            let dirs = &mut dirs[usize::from(abandoned.contains(number))];
            for (path, _) in places {
                let directory = directory_of(path);
                if !dirs.contains_key(directory) {
                    dirs.insert(directory.to_string(), BTreeSet::new());
                }
                if let Some(shards) = dirs.get_mut(directory)
                    && !shards.contains(&declaration.shard)
                {
                    shards.insert(Arc::clone(&declaration.shard));
                }
            }
        }
        for (directory, shards) in dirs.iter_mut().flatten() {
            if shards.remove("") {
                shards.extend(fault.claimed.get(directory).into_iter().flatten().cloned());
            }
        }
        dirs
    }

    /// What the disk of one machine shows: its `files`, by normalized path,
    /// read with the damage marks and the keys that they carry, changed as
    /// `fault` says (see [`Hypothesis`]). With it, the declarations that the
    /// view counts, without the quiet ones that it did not look at.
    ///
    /// `index` holds the records of these files. With it, a view looks one by
    /// one only at the records that the fault can show other than quiet
    /// ([`Side::looked`]). Without it, it looks at all of them.
    pub(crate) fn view(
        &self,
        files: &[DiskFile<'_>],
        index: Option<&DiskIndex>,
        fault: &Hypothesis,
    ) -> (RecordView, SeenDeclarations) {
        let mut view = RecordView::default();
        // With `durable`, every file is read with its keys of the last
        // sync, as a sector a crash keeps old holds them. Without it, the
        // keys as they are now, as a sector a crash loses holds them. Under
        // a crash a declaration that is not durable is abandoned either way
        // (see `Declaration::abandoned`).
        let nothing = Side::default();
        let (side, looked) = match index.map(|index| index.side(fault)) {
            Some(side) => (side, side.looked(self, files, fault)),
            None => (&nothing, look_at_all(self, files, fault)),
        };
        let places = looked.values().flatten().map(|(_, place)| *place);
        let mut seen = SeenDeclarations::new(places.collect());
        let abandoned = self.abandoned_in(&seen, fault);
        seen.remove(&abandoned);
        // Directories with damage on bytes with no key.
        let mut bare_damage: BTreeMap<String, BareDamage> = BTreeMap::new();
        for path in &fault.lost {
            let damage = bare_damage.entry(directory_of(path).to_string());
            damage.or_default().in_use |= !fault.given_up.contains(path);
        }
        let mut bare_files = BTreeSet::new();
        let hurt = fault.hurt_files();
        for DiskFile { path, image, .. } in files {
            // With no damaged byte, `Hypothesis::bare_in` finds nothing.
            if !hurt.contains(path) && !image.has_damage() && image.unreadable_sectors().is_empty()
            {
                continue;
            }
            // The full read, which checks the answer of the index, takes every
            // key.
            let mut kept = match index {
                Some(_) => fault.runs_near(path, image, &fault.asked_in(path, image)),
                None => fault.runs_of(path, image),
            };
            kept.retain(|(_, key)| {
                let number = split_key(*key).0;
                self.declarations.contains_key(&number) && !abandoned.contains(&number)
            });
            self.add_holes_in(path, &seen, &mut kept);
            if let Some(unreadable) = fault.bare_in(path, image, &kept) {
                bare_files.insert(normalize_path(path));
                let damage = bare_damage.entry(directory_of(path).to_string());
                let damage = damage.or_default();
                damage.unreadable |= unreadable;
                damage.in_use |= !fault.given_up.contains(*path);
            }
        }
        if !bare_files.is_empty() {
            let pairs = side.quiet_pairs(self, &looked);
            for directory in self.damaged_pairs(&seen, pairs, &bare_files, &fault.linked) {
                bare_damage.entry(directory).or_default().unreadable = true;
            }
        }
        let [keyed_dirs, abandoned_dirs] = self.directories_of(side, &looked, &abandoned, fault);
        let lost_keyed = self.lost_keyed(files, fault);
        let dirs = (&keyed_dirs, &abandoned_dirs);
        cost_bare(&bare_damage, dirs, &lost_keyed, fault, &mut view);
        // A file that held keys and lost its directory entry: every record
        // it held is gone, with nothing in the copy to rebuild it from.
        for shards in lost_keyed.values() {
            view.whole.extend(shards.iter().cloned());
            view.ruined.extend(shards.iter().cloned());
        }
        view.machine |= fault.unsaid != Unsaid::Nothing;
        // A lost record that names no shard may be of any copy, also one
        // that the crash abandons.
        view.unowned |= fault.unsaid == Unsaid::Record
            || files.iter().any(|DiskFile { path, image, .. }| {
                fault.lost.iter().any(|lost| lost == path)
                    && !fault.claimed.contains_key(directory_of(path))
                    && !fault.given_up.contains(*path)
                    && self.shards_keyed_in(image).contains("")
            });
        for (directory, owners) in &fault.lost_owned {
            view.whole.extend(owners.iter().cloned());
            view.whole.extend(
                [keyed_dirs.get(directory), fault.claimed.get(directory)]
                    .into_iter()
                    .flatten()
                    .flatten()
                    .cloned(),
            );
        }
        self.copy_damage(&seen, fault, &mut view);
        (view, seen)
    }

    /// The directories where damage stands in two files that the code reads
    /// together: they share a record (a journal names the data file and the
    /// hint file of a pair in the header of both) or a unit of writes
    /// (`linked`). It is in one of them at least on bytes with no key
    /// (`bare`). Damage in one of the files is read around with the help of
    /// the other. With damage in both, a journal refuses to open, also one
    /// that repairs nothing: wrong bytes past the last entry and past its
    /// hint look like an acknowledged batch that lost both copies, and an
    /// old entry that is not the copy of its record any more needs its hint.
    /// The record that spans the files does not count itself: it is read
    /// from its other location.
    /// `quiet` are the pairs of files that share a record which `seen` leaves
    /// out: it has no damage.
    fn damaged_pairs<'a>(
        &'a self,
        seen: &SeenDeclarations,
        quiet: impl Iterator<Item = (&'a str, &'a str)>,
        bare: &BTreeSet<String>,
        linked: &[BTreeSet<Arc<str>>],
    ) -> BTreeSet<String> {
        let mut hurt = bare.clone();
        // The files that share a record, once for all the records they share.
        let mut spans: BTreeSet<(&str, &str)> = quiet.collect();
        let mut wide = Vec::new();
        for (number, seen) in seen.iter() {
            let Some(declaration) = self.declarations.get(&number) else {
                continue;
            };
            match declaration.joins() {
                Joins::One(path) => {
                    if seen.is_damaged() && !hurt.contains(&**path) {
                        hurt.insert(path.to_string());
                    }
                }
                Joins::Two(first, other) => {
                    spans.insert((first, other));
                }
                Joins::More => wide.push(declaration),
            }
        }
        // The store of a declaration is the directory of its first file.
        let spans = spans
            .into_iter()
            .map(|(first, other)| (directory_of(first), BTreeSet::from([first, other])));
        let wide = wide.into_iter().map(|declaration| {
            let locations = declaration.locations.iter();
            (&*declaration.store, locations.map(|at| &*at.path).collect())
        });
        let mut together: Vec<(&str, BTreeSet<&str>)> = spans.chain(wide).collect();
        together.extend(linked.iter().filter_map(|files| {
            let store = directory_of(files.first()?);
            Some((store, files.iter().map(|path| &**path).collect()))
        }));
        together
            .into_iter()
            .filter(|(_, files)| {
                files.iter().any(|path| bare.contains(*path))
                    && files.iter().filter(|path| hurt.contains(**path)).count() >= 2
            })
            .map(|(store, _)| store.to_string())
            .collect()
    }

    /// Whether a crash cuts a declaration of `seen` short: it abandons one
    /// that a process still writes, or one with a part of its bytes gone
    /// (rule 6), and it takes the writes still to come beside a kept
    /// location.
    pub(crate) fn crash_cuts_any(&self, seen: &SeenDeclarations) -> bool {
        seen.iter().any(|(number, seen)| {
            self.declarations.get(&number).is_some_and(|declaration| {
                self.crash_abandons(number, declaration, (Reading::Now, seen))
                    || (declaration.held
                        && (declaration.locations.iter())
                            .any(|at| !at.kept && !at.adopted.is_empty()))
            })
        })
    }

    /// Whether a crash abandons declaration `number`, of which `reading` shows
    /// `seen`.
    fn crash_abandons(
        &self,
        number: u64,
        declaration: &Declaration,
        (reading, seen): (Reading, Seen<'_>),
    ) -> bool {
        self.is_pending(number) || declaration.tears(reading, |index| seen.at(index).0)
    }

    /// The files that lost their directory entry and held keys, per
    /// directory, with the shards of their keys: those a crash already took
    /// or brings back damaged (`fault.lost_keyed`), and those the fault
    /// takes (`fault.lost`). A record with no shard names the shards
    /// claimed in its directory.
    fn lost_keyed<'a>(
        &self,
        files: &[DiskFile<'a>],
        fault: &'a Hypothesis,
    ) -> BTreeMap<&'a str, BTreeSet<Arc<str>>> {
        let mut lost_keyed: BTreeMap<&str, BTreeSet<Arc<str>>> = BTreeMap::new();
        for (directory, shards) in &fault.lost_keyed {
            let claimed = fault.claimed.get(directory);
            let entry = lost_keyed.entry(directory.as_str()).or_default();
            for shard in shards {
                if shard.is_empty() {
                    entry.extend(claimed.into_iter().flatten().cloned());
                } else {
                    entry.insert(Arc::clone(shard));
                }
            }
        }
        for DiskFile { path, image, .. } in files {
            if fault.lost.iter().any(|lost| lost == path) {
                let shards: Vec<Arc<str>> = self
                    .declared_in(image)
                    .flat_map(|declaration| owners(declaration, fault))
                    .collect();
                if !shards.is_empty() {
                    lost_keyed
                        .entry(directory_of(path))
                        .or_default()
                        .extend(shards);
                }
            }
        }
        // The store misses a file of its keys and refuses to open: each
        // shard claimed in the directory loses its copy too.
        // A lost file with no key leaves the store whole.
        lost_keyed.retain(|_, shards| !shards.is_empty());
        for (directory, shards) in &mut lost_keyed {
            shards.extend(fault.claimed.get(*directory).into_iter().flatten().cloned());
        }
        lost_keyed
    }

    /// The declarations of `seen` whose keys count as no key (rule 6):
    /// abandoned already, or, under a crash or the end of a boot, still
    /// being written by a process, or torn by the crash. The repair of a hole
    /// is not: the record is damaged until it is there.
    fn abandoned_in(&self, seen: &SeenDeclarations, fault: &Hypothesis) -> BTreeSet<u64> {
        let reading = fault.reading();
        seen.iter()
            .filter(|(number, seen)| {
                self.declarations.get(number).is_some_and(|declaration| {
                    if declaration.abandoned || declaration.repairs_hole {
                        return declaration.abandoned;
                    }
                    fault.torn.contains(number)
                        || (fault.exit && declaration.owner.is_some() && self.is_pending(*number))
                        || (fault.crash
                            && self.crash_abandons(*number, declaration, (reading, *seen)))
                })
            })
            .map(|(number, _)| number)
            .collect()
    }

    /// Mark in `view` the records whose copy is damaged: the last complete
    /// declaration of each record in each store, and a declaration that
    /// holds two bad locations costs the whole copy.
    fn copy_damage(&self, seen: &SeenDeclarations, fault: &Hypothesis, view: &mut RecordView) {
        // The declarations that count as a copy or stand in the way of one.
        let mut found: Vec<Found<'_>> = Vec::new();
        let reading = fault.reading();
        for (number, seen) in seen.iter() {
            let Some(declaration) = self.declarations.get(&number) else {
                continue;
            };
            let mut bad = 0;
            let mut complete = true;
            let mut removed = false;
            // Some location damaged, and every location damaged: nothing of
            // the record reads.
            let (mut hurt, mut spent) = (false, true);
            // A declaration whose writes are still coming is not bad where
            // they have not landed yet: the code is writing it.
            let repairs = declaration.repairs_hole;
            let writing = self.is_pending(number) || repairs;
            for (index, location) in declaration.locations.iter().enumerate() {
                let index = u16::try_from(index).unwrap_or(u16::MAX);
                let (carried, damaged) = seen.at(index);
                let landed = if fault.crash {
                    location.holds(reading, carried)
                } else {
                    location.holds_until_a_crash(reading, carried)
                };
                let held = landed || declaration.stands_without(location, reading);
                complete &= held;
                // A hole is not a bad location: it costs the record, and not
                // the rest of the store. Where the code repairs a hole, what is
                // not there yet is one.
                let hole = location.shows_hole(carried)
                    || (repairs && !held && !location.is_gone(reading));
                let hurts = damaged || (fault.holes == Holes::Damaged && hole);
                hurt |= hurts;
                spent &= hurts;
                removed |= location.is_retired(reading) && !held;
                // Nor where it writes over adopted bytes, or beside a
                // location that it keeps.
                let writing = writing || !(fault.ends_boot() || location.adopted.is_empty());
                if damaged || !(landed || location.is_gone(reading) || writing) {
                    bad += 1;
                }
            }
            if bad >= 2 {
                // The store refuses to open (a journal's double fault): its
                // copy of every shard it holds is lost, also of each shard
                // claimed in its directory.
                let lost: Vec<Arc<str>> = owners(declaration, fault)
                    .into_iter()
                    .chain(claimed_in(declaration, fault))
                    .collect();
                view.unowned |= lost.is_empty() && !fault.gave_up(number);
                view.whole.extend(lost.iter().cloned());
                view.ruined.extend(lost);
            }
            removed &= declaration.was_whole();
            if complete || removed || (writing && hurt) {
                // A declaration the code took away stands in the way of
                // the earlier ones: the code no longer holds the record
                // there, and an earlier declaration is not its copy. A
                // declaration still being written with damage on what
                // landed is the copy it will be: damaged.
                let damaged = (complete || writing) && hurt;
                let spent = damaged && spent;
                found.push(Found {
                    number,
                    declaration,
                    damaged,
                    spent,
                });
            }
        }
        // The last complete declaration of each record in each store is its
        // copy. Only the records with some damage need the search.
        let damaged_ids: BTreeSet<u64> = found
            .iter()
            .filter(|copy| copy.damaged)
            .map(|copy| copy.declaration.id)
            .collect();
        let mut copies: BTreeMap<(u64, &str, &str), Found<'_>> = BTreeMap::new();
        for copy in found {
            let record = copy.declaration;
            if damaged_ids.contains(&record.id) {
                // In the order of the numbers: a later one replaces it.
                copies.insert((record.id, &record.shard, &record.store), copy);
            }
        }
        for ((id, ..), copy) in copies {
            let Found {
                number,
                declaration,
                damaged,
                spent,
            } = copy;
            if !damaged {
                continue;
            }
            let owners = owners(declaration, fault);
            view.unowned |= spent && owners.is_empty() && !fault.gave_up(number);
            for owner in owners {
                if spent {
                    view.unreadable.insert(Arc::clone(&owner));
                }
                if let Some(ids) = self.stands_of(id, number) {
                    let span = Span::new(id, ids);
                    view.spans.insert((Arc::clone(&owner), span));
                }
                view.damaged.insert((owner, id));
            }
        }
    }
}

impl RecordBook {
    /// The copy of each record among the declarations that `carried` says the
    /// bytes of: per shard, store and identifier, the last declaration whose
    /// locations all carry its key.
    fn copies(&self, carried: &Carried) -> Vec<crate::storage::RecordCopy> {
        let mut last: BTreeMap<(&str, &str, u64), (u64, &Declaration, bool)> = BTreeMap::new();
        for (number, locations) in carried {
            let Some(declaration) = self
                .declarations
                .get(number)
                .filter(|declaration| !declaration.abandoned)
            else {
                continue;
            };
            let held = |(index, at): (usize, &Location)| {
                let index = u16::try_from(index).unwrap_or(u16::MAX);
                let carried = locations.get(&index).copied().unwrap_or_default();
                at.holds_until_a_crash(Reading::Now, carried)
                    || declaration.stands_without(at, Reading::Now)
            };
            let complete = declaration.locations.iter().enumerate().all(held);
            let mut locations = declaration.locations.iter().enumerate();
            let removed = declaration.was_whole()
                && locations.any(|(index, at)| at.is_retired(Reading::Now) && !held((index, at)));
            if complete || removed {
                // In the order of the numbers: a later one replaces it.
                last.insert(
                    (&declaration.shard, &declaration.store, declaration.id),
                    (*number, declaration, complete),
                );
            }
        }
        last.into_values()
            .filter(|(_, _, complete)| *complete)
            .map(|(number, declaration, _)| crate::storage::RecordCopy {
                shard: declaration.shard.to_string(),
                stands: self.stands_of(declaration.id, number),
                id: declaration.id,
                locations: declaration
                    .locations
                    .iter()
                    .map(|at| (at.path.to_string(), at.bytes.clone()))
                    .collect(),
                declaration: number,
            })
            .collect()
    }
}

impl RecordView {
    /// The view, for a test, without
    /// [`reads_wrong`](crate::storage::RecordDamage::reads_wrong), which
    /// needs the bytes.
    pub(crate) fn report(&self) -> crate::storage::RecordDamage {
        crate::storage::RecordDamage {
            damaged: self
                .damaged
                .iter()
                .map(|(shard, id)| (shard.to_string(), *id))
                .collect(),
            reads_wrong: BTreeMap::new(),
            whole: self.whole.iter().map(ToString::to_string).collect(),
            ruined: self.ruined.iter().map(ToString::to_string).collect(),
            machine: self.machine,
        }
    }
}

impl super::state::StorageState {
    /// The copy of each record on `ip`'s disk ([`RecordBook::copies`]). With
    /// `only`, of the records with one of its identifiers.
    pub(crate) fn record_copies(
        &self,
        ip: IpAddr,
        only: Option<&BTreeSet<u64>>,
    ) -> Vec<crate::storage::RecordCopy> {
        let copies = self.with_index(ip, |_, index| self.records.copies(&index.carried(only)));
        if self.kept.is_checked() {
            let maps = self.images_of(ip).map(|(_, _, image)| image.keys());
            let mut read = self.records.copies(&self.records.carried(maps));
            read.retain(|copy| only.is_none_or(|ids| ids.contains(&copy.id)));
            assert_eq!(copies, read, "the index of the disk of {ip} is old");
        }
        copies
    }

    /// Whether the code on `ip` may hold the record of `key` lost in memory
    /// after a read showed it wrong, until it writes the record again. Not
    /// when every shard that the record counts for repairs nothing: such a
    /// store goes on with another location. An abandoned record, and one
    /// that counts for no shard, may be held.
    pub(super) fn may_hold_lost(&self, ip: IpAddr, key: Key) -> bool {
        self.counts_for(ip, key, |shard| self.repairs_of(shard))
    }

    /// Whether the record of `key` on `ip`'s disk counts for a shard that `of`
    /// names. An abandoned record, and one that no shard claims, may count for
    /// any.
    fn counts_for(&self, ip: IpAddr, key: Key, of: impl Fn(&str) -> bool) -> bool {
        let declaration = self.records.declarations.get(&split_key(key).0);
        let Some(declaration) = declaration.filter(|declaration| !declaration.abandoned) else {
            return true;
        };
        if !declaration.shard.is_empty() {
            return of(&declaration.shard);
        }
        // The owners of a record with no shard (see `owners`).
        let mut owners = (self.claimed_files(ip).into_iter())
            .filter(|(path, _)| *directory_of(&normalized(path)) == *declaration.store)
            .peekable();
        owners.peek().is_none() || owners.any(|(_, shard)| of(&shard))
    }

    /// A wrong read of `asked`, in a file of `ip`, cost the copy of a store
    /// that repairs nothing: no location of a record there is left. The store
    /// refuses the copy also on the other locations that it read wrong
    /// before, so their marks stay as well.
    pub(super) fn refuse_misread(&mut self, ip: IpAddr, asked: &[(Range<u64>, Key)]) {
        let numbers: BTreeSet<u64> = asked.iter().map(|(_, key)| split_key(*key).0).collect();
        for file in self.files.values_mut() {
            if file.owner_ip != ip || !(file.image.has_misread() || file.image.has_wrong_reads()) {
                continue;
            }
            let runs = file.image.keys().runs();
            let runs: Vec<Range<u64>> = runs
                .filter(|(_, key)| numbers.contains(&split_key(*key).0))
                .map(|(bytes, _)| bytes)
                .collect();
            for bytes in runs {
                file.image.keep_misread(bytes.clone());
                file.image.keep_wrong_reads(bytes);
            }
        }
    }

    /// The program of `ip` read the records `asked` from the wrong place. Where
    /// they are of a copy that is lost already, of a store that repairs
    /// nothing, the store may refuse that copy in this boot too.
    pub(super) fn refuse_again(&mut self, ip: IpAddr, mut asked: Vec<(Range<u64>, Key)>) {
        let lost = self.lost_unrepaired_copies(ip);
        asked.retain(|(_, key)| {
            !lost.is_empty() && self.counts_for(ip, *key, |shard| lost.contains(shard))
        });
        if !asked.is_empty() {
            self.refuse_misread(ip, &asked);
        }
    }

    /// The program of `ip` read `bytes` of `file_id`, and some of them count
    /// as damaged. When a shard that repairs nothing has lost its copy, its
    /// store may refuse the copy on what it reads now, for good. Then what it
    /// read wrong stays damaged until the code writes it, or until a later boot
    /// reads it right ([`FileImage::end_refusals`]), also where the disk serves
    /// the right bytes again ([`FileImage::corrupt_reads`]): of
    /// a record that it reads now, or, when it reads bytes with no record, all
    /// such bytes of the store. A store that still has its copy went on with
    /// another location, and one that repairs damage forgets what it held lost
    /// with its boot: their copy counts again once the bytes read right.
    pub(super) fn note_wrong_reads(&mut self, ip: IpAddr, file_id: FileId, bytes: &Range<u64>) {
        let Some(file) = self.files.get_mut(&file_id) else {
            return;
        };
        if file.image.has_wrong_reads() {
            file.image.saw_wrong_reads(bytes);
        }
        let wrong: Vec<FileId> = (self.files.iter())
            .filter(|(_, file)| file.owner_ip == ip && file.image.has_wrong_reads())
            .map(|(id, _)| *id)
            .collect();
        if wrong.is_empty() {
            return;
        }
        let lost = self.lost_unrepaired_copies(ip);
        let Some(file) = self.files.get(&file_id).filter(|_| !lost.is_empty()) else {
            return;
        };
        let read: Vec<(Range<u64>, Key)> = file.image.keys().overlapping(bytes.clone()).collect();
        let beside = gaps_in(&read, bytes.clone()).any(|gap| file.image.damage_overlaps(gap));
        let refused: BTreeSet<u64> = (read.into_iter())
            .filter(|(_, key)| self.counts_for(ip, *key, |shard| lost.contains(shard)))
            .map(|(_, key)| split_key(key).0)
            .collect();
        let stores = if beside {
            self.stores_of(ip, &lost)
        } else {
            BTreeSet::new()
        };
        for id in wrong {
            let Some(file) = self.files.get_mut(&id) else {
                continue;
            };
            let runs = file.image.keys().runs();
            let runs: Vec<(Range<u64>, Key)> = runs.collect();
            let mut kept: Vec<Range<u64>> = (runs.iter())
                .filter(|(_, key)| refused.contains(&split_key(*key).0))
                .map(|(bytes, _)| bytes.clone())
                .collect();
            if stores.contains(directory_of(&normalized(&file.path))) {
                kept.extend(gaps_in(&runs, 0..file.image.size()));
            }
            for bytes in kept {
                file.image.keep_wrong_reads(bytes);
            }
        }
    }

    /// The directories of `ip`'s disk with a copy of one of `shards`: a claimed
    /// file or a record of it.
    fn stores_of(&self, ip: IpAddr, shards: &BTreeSet<String>) -> BTreeSet<String> {
        let claimed = (self.claimed_files(ip).into_iter())
            .filter(|(_, shard)| shards.contains(&**shard))
            .map(|(path, _)| directory_of(&normalized(path)).to_string());
        let keyed = (self.files.values())
            .filter(|file| file.owner_ip == ip)
            .flat_map(|file| file.image.keys().runs())
            .filter_map(|(_, key)| self.records.declarations.get(&split_key(key).0))
            .filter(|declaration| shards.contains(&*declaration.shard))
            .map(|declaration| declaration.store.to_string());
        claimed.chain(keyed).collect()
    }

    /// The files of `ip`'s disk that a task claimed, once for each shard it
    /// claimed the file for: by name (`record::claim`), or by a family
    /// (`record::claim_family`), for each shard with a copy on `ip` whose
    /// name starts with the family's prefix.
    pub(crate) fn claimed_files(&self, ip: IpAddr) -> Vec<(&str, Arc<str>)> {
        let claims = self.claims.get(&ip);
        let families = self.families.get(&ip);
        if claims.is_none() && families.is_none() {
            return Vec::new();
        }
        let machine: Vec<Arc<str>> = if families.is_some() {
            self.machine_shards(ip).into_iter().map(Arc::from).collect()
        } else {
            Vec::new()
        };
        let mut claimed = Vec::new();
        for ((_, path), _) in self
            .path_to_file
            .range((ip, String::new())..)
            .take_while(|((owner, _), _)| *owner == ip)
        {
            let path_there = normalized(path);
            if let Some(shards) = claims.and_then(|claims| claims.get(&*path_there)) {
                claimed.extend(
                    shards
                        .iter()
                        .map(|shard| (path.as_str(), Arc::clone(shard))),
                );
            }
            if let Some(prefixes) = families.and_then(|families| families.get(&*path_there)) {
                claimed.extend(
                    machine
                        .iter()
                        .filter(|shard| prefixes.iter().any(|prefix| shard.starts_with(&**prefix)))
                        .map(|shard| (path.as_str(), Arc::clone(shard))),
                );
            }
        }
        claimed
    }

    /// What the disk of `ip` shows for the records of its shards, changed
    /// as `fault` says. Only the files that have a name count: an unlinked
    /// file is gone from the disk for every later open.
    pub(crate) fn record_view(&self, ip: IpAddr, fault: &Hypothesis) -> RecordView {
        self.read_records(ip, fault).0
    }

    /// The [`record_view`](Self::record_view), and the declarations it
    /// counts.
    pub(crate) fn read_records(
        &self,
        ip: IpAddr,
        fault: &Hypothesis,
    ) -> (RecordView, SeenDeclarations) {
        self.read_files(ip, fault, None)
    }

    /// Whether the disk of `ip` shows damage or a loss in the store of
    /// `directory` that no shard owns, so it costs others on the machine.
    pub(super) fn costs_others(&self, ip: IpAddr, directory: &str) -> bool {
        let mut fault = self.disk_now(ip);
        fault.lost.retain(|path| directory_of(path) == directory);
        fault.unsaid = Unsaid::Nothing;
        let (view, _) = self.read_files(ip, &fault, Some(directory));
        view.machine || view.unowned
    }

    /// The files with a name on the disk of `ip`.
    fn disk_files(&self, ip: IpAddr) -> impl Iterator<Item = DiskFile<'_>> {
        self.path_to_file
            .range((ip, String::new())..)
            .take_while(move |((owner, _), _)| *owner == ip)
            .filter_map(|((_, path), file_id)| {
                self.files.get(file_id).map(|file| DiskFile {
                    path: path.as_str(),
                    version: file.version(),
                    image: &file.image,
                })
            })
    }

    /// Give `read` the files of the disk of `ip` and the index of their
    /// records, which follows the disk from one read to the next.
    pub(super) fn with_index<T>(
        &self,
        ip: IpAddr,
        read: impl FnOnce(&[DiskFile<'_>], &DiskIndex) -> T,
    ) -> T {
        let files: Vec<DiskFile<'_>> = self.disk_files(ip).collect();
        let mut indexes = self.kept.indexes();
        let index = indexes.entry(ip).or_default();
        index.follow(&self.records, &files);
        read(&files, index)
    }

    /// The files on the disk of `ip` that a store left when the code gave it
    /// up, and the declarations with bytes in no other file. A declaration
    /// says the names that its files had then, and a rename changes them, so
    /// the keys say it: those of now, and those that a crash goes back to.
    fn given_up_on(&self, ip: IpAddr) -> (BTreeSet<String>, BTreeSet<u64>) {
        let numbers = |image: &FileImage| -> BTreeSet<u64> {
            // A record that the disk lost whole is a hole there.
            let of = |keys: &KeyMap| -> Vec<u64> {
                let runs = keys.runs().chain(keys.open_holes());
                runs.map(|(_, key)| split_key(key).0).collect()
            };
            let mut numbers = of(image.keys());
            numbers.extend(of(image.durable_keys()));
            numbers.into_iter().collect()
        };
        let named = || {
            let files = self.path_to_file.range((ip, String::new())..);
            files
                .take_while(|((owner, _), _)| *owner == ip)
                .filter_map(|((_, path), file_id)| Some((path, self.files.get(file_id)?)))
        };
        let (mut paths, mut records) = (BTreeSet::new(), BTreeSet::new());
        for (path, file) in named().filter(|(_, file)| file.given_up) {
            paths.insert(path.clone());
            records.extend(numbers(&file.image));
        }
        if !records.is_empty() {
            for (_, file) in named().filter(|(_, file)| !file.given_up) {
                for number in numbers(&file.image) {
                    records.remove(&number);
                }
            }
        }
        (paths, records)
    }

    /// The shards of `ip` whose code repairs nothing and that lost, now or with
    /// `fault`, the last file that was claimed for them, with no record left.
    /// A claim says that the file belongs to the shard, so nothing of the copy
    /// is there any more. A store that repairs pays for each lost file.
    fn lost_last_claim(&self, ip: IpAddr, fault: &Hypothesis) -> BTreeSet<Arc<str>> {
        if fault.lost.is_empty() && fault.lost_claims.is_empty() {
            return BTreeSet::new();
        }
        let is_lost = |path: &str| fault.lost.iter().any(|lost| lost == path);
        let mut claimed = self.claimed_files(ip);
        claimed.retain(|(path, _)| !fault.given_up.contains(*path));
        let gone = claimed.iter().filter(|(path, _)| is_lost(path));
        let mut bare: BTreeSet<Arc<str>> = (gone.map(|(_, shard)| shard))
            .chain(&fault.lost_claims)
            .filter(|shard| !self.repairs_of(shard))
            .cloned()
            .collect();
        for (_, shard) in claimed.iter().filter(|(path, _)| !is_lost(path)) {
            bare.remove(shard);
        }
        if bare.is_empty() {
            return bare;
        }
        for (path, _, image) in self.images_of(ip).filter(|(path, _, _)| !is_lost(path)) {
            for (_, key) in fault.runs_of(path, image) {
                let declaration = self.records.declarations.get(&split_key(key).0);
                for shard in declaration.iter().flat_map(|by| owners(by, fault)) {
                    bare.remove(&shard);
                }
            }
        }
        bare
    }

    /// [`read_records`](Self::read_records), of the files in the directory
    /// `within` when it names one.
    fn read_files(
        &self,
        ip: IpAddr,
        fault: &Hypothesis,
        within: Option<&str>,
    ) -> (RecordView, SeenDeclarations) {
        let mut claimed = fault.claimed.clone();
        for (path, shard) in self.claimed_files(ip) {
            claimed
                .entry(directory_of(path).to_string())
                .or_default()
                .insert(shard);
        }
        let cut = self.cut_files_of(ip, fault);
        let (mut given_up, given_up_records) = self.given_up_on(ip);
        let ends = fault.ends_boot();
        let repairs = |shard: &String| self.repairs_of(shard);
        // A store that repairs pays for wrong bytes with no record anyway.
        let (exposed, beside_torn, linked) =
            if self.linked.is_empty() || self.machine_shards(ip).iter().all(repairs) {
                (BTreeMap::new(), BTreeMap::new(), Vec::new())
            } else {
                (
                    self.exposed_by_units(ip, ends, fault.crash),
                    self.exposed_by_units(ip, false, false),
                    self.linked_files(ip),
                )
            };
        let left = self.left_directories(ip, &given_up, fault);
        // Files that the fault brings back, with no name now.
        given_up.extend(fault.given_up.iter().cloned());
        let plain = claimed.is_empty()
            && cut.is_empty()
            && linked.is_empty()
            && given_up.is_empty()
            && left.is_empty();
        let on_disk;
        let fault = if plain {
            fault
        } else {
            on_disk = Hypothesis {
                claimed,
                given_up,
                given_up_records,
                left,
                cut,
                exposed,
                beside_torn,
                linked,
                ..fault.clone()
            };
            &on_disk
        };
        // A read of every record.
        let in_full = || {
            let files = self.disk_files(ip);
            let files: Vec<_> = files
                .filter(|file| within.is_none_or(|within| directory_of(file.path) == within))
                .collect();
            self.records.view(&files, None, fault)
        };
        let (mut view, seen) = if within.is_some() {
            in_full()
        } else {
            let read = self.with_index(ip, |files, index| {
                self.records.view(files, Some(index), fault)
            });
            if self.kept.is_checked() {
                let cut = |seen| self.records.crash_cuts_any(seen);
                let (view, seen) = in_full();
                assert_eq!(read.0, view, "the index of the disk of {ip} is old");
                assert_eq!(
                    cut(&read.1),
                    cut(&seen),
                    "the index of the disk of {ip} is old"
                );
            }
            read
        };
        view.struck = self.is_struck(ip);
        if within.is_none() {
            let bare = self.lost_last_claim(ip, fault);
            view.whole.extend(bare.iter().cloned());
            view.ruined.extend(bare);
        }
        (view, seen)
    }
}

/// How a view reads the holes of the locations that the code keeps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Holes {
    /// As damage: the code says that it holds the record.
    #[default]
    Damaged,
    /// As landed: the disk without the damage that the code itself said.
    Landed,
}

/// A fault the book prices, as the bytes it changes: what it would damage,
/// the files it would take away, and the keys of the write it rides on.
/// The default changes nothing: the disk as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Hypothesis {
    /// Byte ranges, by normalized path, that the fault leaves holding the
    /// wrong bytes.
    pub(crate) damage: Vec<(String, Range<u64>)>,
    /// Paths whose file the fault takes away: damage with no key in its
    /// directory, since the keys go with the bytes.
    pub(crate) lost: Vec<String>,
    /// A write the fault strikes, whose keys replace the keys on its bytes
    /// before the damage is read.
    pub(crate) rekey: Option<Rekey>,
    /// The fault takes the disk back to its durable keys (a crash, a
    /// failed writeback that drops the cache): the bytes it damages are
    /// read with the keys they had at the last sync.
    pub(crate) durable: bool,
    /// The fault is a crash of the machine: each file's length goes back
    /// to its durable one (an unsynced growth is gone, not damaged), and
    /// the boot ends, so a declaration that is not durable is abandoned.
    pub(crate) crash: bool,
    /// The fault ends the boot of the machine with no crash physics (a
    /// kill that keeps the page cache, a graceful reboot, a restart in
    /// place): the bytes keep what they hold, and every declaration of the
    /// boot still being written is abandoned (rule 6), so damage on the
    /// bytes it already holds has no key.
    pub(crate) exit: bool,
    /// How to read the holes of the kept locations (`Location::absent`).
    pub(crate) holes: Holes,
    /// For each directory, the shards keyed in the files that lost their
    /// directory entry there: their keys went with the file, but those
    /// copies lost it.
    pub(crate) lost_keyed: BTreeMap<String, BTreeSet<Arc<str>>>,
    /// For each directory, the owners of the entries that a crash lost
    /// there: an entry costs them, and never every shard on the machine,
    /// also when no file there shows a key or a claim any more.
    pub(crate) lost_owned: BTreeMap<String, BTreeSet<Arc<str>>>,
    /// The shards that lost a file that was claimed for them.
    pub(crate) lost_claims: BTreeSet<Arc<str>>,
    /// What a directory that a crash lost held in stores that nothing names.
    pub(crate) unsaid: Unsaid,
    /// For each directory, the shards that a file present there claims
    /// (`record::claim`), or a file that the fault brings back there: the
    /// directory belongs to those shards even while
    /// it holds no record, so damage with no key there costs them, never
    /// every shard on the machine (rule 2).
    pub(crate) claimed: BTreeMap<String, BTreeSet<Arc<str>>>,
    /// The files left of the stores that the code gave up
    /// (`FileState::given_up`). The copy there is lost already, so damage in
    /// them that names no shard any more costs nobody: the code deletes the
    /// file that claimed the store before the rest.
    pub(crate) given_up: BTreeSet<String>,
    /// The declarations with bytes in the files `given_up` and in no other
    /// file of the disk.
    pub(crate) given_up_records: BTreeSet<u64>,
    /// The directories with records or claims only in the files `given_up`
    /// ([`StorageState::left_directories`]): the code may start a new store
    /// there, and a file of that one costs what it costs beside no store.
    pub(crate) left: BTreeSet<String>,
    /// Byte ranges, by normalized path, where the fault plants a latent
    /// sector error: the bytes do not read at all, rather than reading
    /// wrong. Each is in `damage` too.
    pub(crate) unreadable: Vec<(String, Range<u64>)>,
    /// The numbers of the declarations the fault may tear: a crash that
    /// loses some sectors of a write and keeps others abandons the
    /// declaration, so its keys on the bytes kept count as no key.
    pub(crate) torn: BTreeSet<u64>,
    /// The files beside a record that a crash or the end of a boot cut, now
    /// or with this fault ([`StorageState::cut_files_of`] fills it in). A
    /// journal reads its last batch without knowing if it was acknowledged:
    /// damage beside a torn entry, also on bytes that hold no record (the
    /// zeros where its hints would go), looks like a second fault in an
    /// acknowledged batch, and even a store that repairs nothing refuses.
    ///
    /// [`StorageState::cut_files_of`]: super::state::StorageState::cut_files_of
    pub(crate) cut: BTreeSet<Arc<str>>,
    /// The files beside a torn part of a unit of writes, now or with this
    /// fault, each with the bytes where damage costs the copy
    /// ([`StorageState::exposed_by_units`] fills it in). What a crash itself
    /// tears is not that damage: the code writes one part after the other.
    ///
    /// [`StorageState::exposed_by_units`]: super::state::StorageState::exposed_by_units
    pub(crate) exposed: BTreeMap<Arc<str>, Vec<Range<u64>>>,
    /// Those of [`Self::exposed`] beside a part that is torn already, in a
    /// unit that the code left. There, a write that this crash tears is damage
    /// too: a later boot wrote the other part again. A length change is not:
    /// a crash takes it back or keeps it, and tears no byte.
    pub(crate) beside_torn: BTreeMap<Arc<str>, Vec<Range<u64>>>,
    /// The wrong bytes that the fault itself writes, by normalized path. Not
    /// what a crash tears, and not a write that a failed writeback stranded:
    /// both only take a write back.
    pub(crate) strikes: Vec<(String, Range<u64>)>,
    /// The writes that a crash or a dropped cache tears, by normalized path.
    /// [`Self::damage`] also holds the whole file of a length change.
    pub(crate) tears: Vec<(String, Range<u64>)>,
    /// The files that the code reads together
    /// ([`StorageState::linked_files`] fills it in).
    ///
    /// [`StorageState::linked_files`]: super::state::StorageState::linked_files
    pub(crate) linked: Vec<BTreeSet<Arc<str>>>,
}

/// A write as the record book prices it: its normalized path, its bytes,
/// and the keys it gives them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rekey {
    /// The normalized path of the file.
    pub(crate) path: String,
    /// The bytes of the write.
    pub(crate) bytes: Range<u64>,
    /// The keys the write gives its bytes, in the order of the bytes.
    pub(crate) keys: Vec<(Range<u64>, Key)>,
}

impl Hypothesis {
    /// The keys that the fault leaves on the disk.
    fn reading(&self) -> Reading {
        if self.durable {
            Reading::LastSync
        } else {
            Reading::Now
        }
    }

    /// Whether the fault ends the boot of the machine: the code writes
    /// nothing more of what it declared.
    fn ends_boot(&self) -> bool {
        self.crash || self.exit
    }

    /// Whether the declaration `number` is a record of a store that the code
    /// gave up.
    fn gave_up(&self, number: u64) -> bool {
        self.given_up_records.contains(&number)
    }

    /// The fault damages `bytes` of `path`.
    pub(crate) fn damage(path: &str, bytes: Range<u64>) -> Self {
        Self {
            damage: vec![(path.to_string(), bytes)],
            ..Self::default()
        }
    }

    /// Whether the fault changes nothing.
    pub(crate) fn is_empty(&self) -> bool {
        self.damage.is_empty()
            && !self.loses_names()
            && self.rekey.is_none()
            && !self.exit
            && self.torn.is_empty()
    }

    /// Whether the fault takes a directory entry.
    pub(crate) fn loses_names(&self) -> bool {
        !self.lost.is_empty() || !self.lost_owned.is_empty() || self.unsaid != Unsaid::Nothing
    }

    /// The keys of `image` that the fault reads: those of the last sync, when
    /// it takes the disk back to them.
    fn keys_of<'a>(&self, image: &'a FileImage) -> &'a KeyMap {
        if self.durable {
            image.durable_keys()
        } else {
            image.keys()
        }
    }

    /// The keys on `path` (those of the last sync, when the fault takes the
    /// disk back to them) once the fault's write gave its bytes theirs, in
    /// the order of the bytes. The write's keys stand in both readings:
    /// where the damage it brings is still there after a crash, its keys
    /// are too.
    pub(super) fn runs_of(&self, path: &str, image: &FileImage) -> KeyRuns {
        self.written_over(path, self.keys_of(image).runs().collect())
    }

    /// The runs of [`runs_of`](Self::runs_of) that `hits` touch, and maybe
    /// some others.
    fn runs_near(&self, path: &str, image: &FileImage, hits: &Hits) -> KeyRuns {
        let held = self.keys_of(image);
        let near = hits.0.iter().flat_map(|hit| held.touching(hit.clone()));
        let mut near: KeyRuns = near.collect();
        // One run can reach into two hits, and these stand in order.
        near.dedup();
        self.written_over(path, near)
    }

    /// `runs`, some keys on `path`, once the fault's write gave its bytes
    /// its own.
    fn written_over(&self, path: &str, runs: KeyRuns) -> KeyRuns {
        let rekey = self.rekey.as_ref().filter(|rekey| rekey.path == path);
        let Some(Rekey { bytes, keys, .. }) = rekey else {
            return runs;
        };
        let mut runs: KeyRuns = runs
            .into_iter()
            .flat_map(|(run, key)| {
                subtract(&run, bytes)
                    .into_iter()
                    .map(move |part| (part, key))
            })
            .chain(keys.iter().cloned())
            .collect();
        runs.sort_by_key(|(run, _)| run.start);
        runs
    }

    /// The whole locations that the code keeps in the file at `path` though
    /// the disk has nothing of them, once the fault's write landed.
    fn holes_of(&self, path: &str, image: &FileImage) -> Vec<(Range<u64>, Key)> {
        let held = self.keys_of(image);
        let rekey = self.rekey.as_ref().filter(|rekey| rekey.path == path);
        let Some(Rekey { bytes, keys, .. }) = rekey else {
            return held.open_holes().collect();
        };
        let mut held = held.clone();
        held.clear(bytes.clone());
        for (run, key) in keys {
            held.assign(run.clone(), *key);
        }
        held.open_holes().collect()
    }

    /// The files with a byte that this fault damages.
    fn hurt_files(&self) -> BTreeSet<&str> {
        let struck = self.damage.iter().chain(&self.unreadable);
        struck.map(|(path, _)| path.as_str()).collect()
    }

    /// The bytes of `path` that [`bare_in`](Self::bare_in) asks about: those
    /// that a mark or the fault damages.
    fn asked_in(&self, path: &str, image: &FileImage) -> Hits {
        let size = crate::storage::SECTOR_SIZE as u64;
        let marked = image.damaged_sectors();
        let sectors = marked.into_iter().chain(image.unreadable_sectors());
        let struck = [&self.damage, &self.unreadable, &self.tears, &self.strikes];
        let struck = struck.into_iter().flatten().filter(|(at, _)| at == path);
        Hits::new(
            sectors
                .map(|sector| sector * size..(sector + 1) * size)
                .chain(struck.map(|(_, hit)| hit.clone()))
                .collect(),
        )
    }

    /// Whether bytes of `path` with no key are damaged, and then whether a
    /// store that repairs nothing refuses them too: they do not read, or
    /// they stand beside a record that a crash cut ([`Self::cut`]).
    fn bare_in(&self, path: &str, image: &FileImage, runs: &[(Range<u64>, Key)]) -> Option<bool> {
        if self.bare_unreadable_in(path, image, runs) {
            return Some(true);
        }
        self.bare_damage_in(path, image, runs).then(|| {
            let mut beside_torn = self.beside_torn.get(path).into_iter().flatten();
            self.cut.contains(path)
                || beside_torn
                    .any(|within| self.strikes_bare(&self.tears, path, image, runs, within))
                || self.exposed.get(path).into_iter().flatten().any(|within| {
                    self.bare_mark_in(path, image, runs, within)
                        || self.strikes_bare(&self.strikes, path, image, runs, within)
                })
        })
    }

    /// Whether a sector of `path` that does not read (a latent sector error,
    /// or one this fault plants) holds bytes with no key. A store reads
    /// around wrong bytes that hold no record, but what a sector it cannot
    /// read held is unknown: it may be a record the store must find (a
    /// journal's hint past its last batch), so even a store that repairs
    /// nothing refuses its copy there.
    fn bare_unreadable_in(
        &self,
        path: &str,
        image: &FileImage,
        runs: &[(Range<u64>, Key)],
    ) -> bool {
        let size = crate::storage::SECTOR_SIZE as u64;
        let end = if self.crash {
            image.durable_size()
        } else {
            image.size()
        };
        let planted = image.unreadable_sectors().into_iter().any(|sector| {
            let bytes = sector * size..((sector + 1) * size).min(end);
            bytes.start < bytes.end && gaps_in(runs, bytes).next().is_some()
        });
        planted
            || self
                .unreadable
                .iter()
                .filter(|(at, _)| at == path)
                .any(|(_, hit)| gaps_in(runs, hit.start..hit.end.min(end)).next().is_some())
    }

    /// Whether a damaged byte of `path` (marked on `image`, or struck by
    /// the fault) carries none of `runs`.
    fn bare_damage_in(&self, path: &str, image: &FileImage, runs: &[(Range<u64>, Key)]) -> bool {
        self.bare_mark_in(path, image, runs, &(0..u64::MAX))
            || self.strikes_bare(&self.damage, path, image, runs, &(0..u64::MAX))
    }

    /// The end of `path` as the fault's own write leaves it.
    fn visible_end(&self, path: &str, image: &FileImage) -> u64 {
        // The bytes past the file's end are not there: a mark on the last
        // sector damages none of them. After a crash the end is the
        // durable one: an unsynced growth is gone, not damaged.
        self.rekey
            .as_ref()
            .filter(|rekey| rekey.path == path)
            .map_or(0, |rekey| rekey.bytes.end)
            .max(image.size())
    }

    /// Whether a damage mark of `image` is on bytes `within` a range that
    /// carry none of `runs`.
    fn bare_mark_in(
        &self,
        path: &str,
        image: &FileImage,
        runs: &[(Range<u64>, Key)],
        within: &Range<u64>,
    ) -> bool {
        let size = crate::storage::SECTOR_SIZE as u64;
        let visible = self.visible_end(path, image);
        // A mark a fault left past the durable end can outlive a crash: the
        // unsynced length may survive it, and a sector the crash keeps new
        // keeps its marks. The price takes that worse side.
        image.damaged_sectors().into_iter().any(|sector| {
            let bytes = (sector * size).max(within.start)
                ..((sector + 1) * size).min(visible).min(within.end);
            bytes.start < bytes.end && gaps_in(runs, bytes).any(|gap| image.damage_overlaps(gap))
        })
    }

    /// Whether one of `strikes` hits bytes of `path` `within` a range that
    /// carry none of `runs`.
    fn strikes_bare(
        &self,
        strikes: &[(String, Range<u64>)],
        path: &str,
        image: &FileImage,
        runs: &[(Range<u64>, Key)],
        within: &Range<u64>,
    ) -> bool {
        let end = if self.crash {
            image.durable_size()
        } else {
            self.visible_end(path, image)
        };
        strikes.iter().filter(|(at, _)| at == path).any(|(_, hit)| {
            let end = hit.end.min(end).min(within.end);
            gaps_in(runs, hit.start.max(within.start)..end)
                .next()
                .is_some()
        })
    }
}

/// The parts of `range` that carry none of `runs` (sorted, not
/// overlapping).
pub(super) fn gaps_in(
    runs: &[(Range<u64>, Key)],
    range: Range<u64>,
) -> impl Iterator<Item = Range<u64>> {
    let first = runs.partition_point(|(run, _)| run.end <= range.start);
    let mut gaps = Vec::new();
    let mut at = range.start;
    for (run, _) in &runs[first..] {
        if run.start >= range.end {
            break;
        }
        if run.start > at {
            gaps.push(at..run.start);
        }
        at = at.max(run.end);
    }
    if at < range.end {
        gaps.push(at..range.end);
    }
    gaps.into_iter()
}

/// The number of bytes two byte ranges share.
fn overlap(a: &Range<u64>, b: &Range<u64>) -> u64 {
    a.end.min(b.end).saturating_sub(a.start.max(b.start))
}

/// Whether two byte ranges share a byte.
fn overlaps(a: &Range<u64>, b: &Range<u64>) -> bool {
    a.start < b.end && b.start < a.end
}

impl RecordView {
    /// What `self` or `other` loses: the price of a fault that may leave
    /// either view.
    pub(crate) fn join(mut self, other: &Self) -> Self {
        self.damaged.extend(other.damaged.iter().cloned());
        self.spans.extend(other.spans.iter().cloned());
        self.whole.extend(other.whole.iter().cloned());
        self.ruined.extend(other.ruined.iter().cloned());
        self.unreadable.extend(other.unreadable.iter().cloned());
        self.machine |= other.machine;
        self.unowned |= other.unowned;
        self.struck |= other.struck;
        self
    }

    /// What `self` loses beyond `base`: the price of the fault that turns
    /// `base` into `self`. A record of a shard whose whole copy the fault
    /// loses is counted in the whole copy only. A record damaged on a copy
    /// already lost whole still counts: the copy can come back (the code
    /// heals what cost it, a crash that could tear it does not come) with
    /// the record damaged.
    pub(crate) fn beyond(&self, base: &Self) -> Self {
        let machine = self.machine && !base.machine;
        let whole: BTreeSet<Arc<str>> = if self.machine || base.machine {
            BTreeSet::new()
        } else {
            self.whole.difference(&base.whole).cloned().collect()
        };
        let damaged = if machine {
            BTreeSet::new()
        } else {
            self.damaged
                .iter()
                .filter(|(shard, _)| !whole.contains(shard))
                .filter(|record| !base.loses(record))
                .cloned()
                .collect()
        };
        let spans = if machine {
            BTreeSet::new()
        } else {
            self.spans
                .iter()
                .filter(|(shard, _)| !whole.contains(shard))
                .filter(|span| !base.spans.contains(*span))
                .cloned()
                .collect()
        };
        let ruined = self.ruined.difference(&base.ruined).cloned().collect();
        let unreadable = self
            .unreadable
            .difference(&base.unreadable)
            .cloned()
            .collect();
        Self {
            damaged,
            spans,
            whole,
            ruined,
            machine,
            unreadable,
            unowned: self.unowned && !base.unowned,
            struck: self.struck && !base.struck,
        }
    }
}

impl crate::storage::sim::state::StorageState {
    /// The keys that a write of `file_id` with `keys` gives its bytes when it
    /// lands now ([`RecordBook::keys_at_landing`]).
    pub(super) fn keys_at_landing(
        &self,
        file_id: FileId,
        keys: &[(Range<u64>, Key)],
    ) -> Vec<(Range<u64>, Key)> {
        self.files.get(&file_id).map_or_else(Vec::new, |file| {
            self.records
                .keys_at_landing(keys, (&file.path, file.image.keys()))
        })
    }
}

impl StorageEngine {
    /// The record whose key is on the byte at `offset` of `ip`'s file at
    /// `path`, as it reads now: its shard and identifier.
    ///
    /// # Errors
    ///
    /// [`StorageError::NotFound`](crate::storage::StorageError::NotFound)
    /// if `ip` has no file at `path`.
    pub(crate) fn record_at(
        &self,
        ip: IpAddr,
        path: &str,
        offset: u64,
    ) -> Result<Option<(String, u64)>, crate::storage::StorageError> {
        let file_id = self.file_id_of(ip, path)?;
        let key = self
            .state
            .files
            .get(&file_id)
            .and_then(|file| file.image.keys().key_at(offset));
        Ok(key.and_then(|key| {
            let declaration = self.state.records.declarations.get(&split_key(key).0)?;
            Some((declaration.shard.to_string(), declaration.id))
        }))
    }

    /// The copy of each record on `ip`'s disk.
    pub(crate) fn record_copies(&self, ip: IpAddr) -> Vec<crate::storage::RecordCopy> {
        self.state.record_copies(ip, None)
    }

    /// The damage `ip`'s disk shows, in records, as the fault engine counts
    /// it: also a file that lost its directory entry, and a write a failed
    /// writeback stranded in the cache.
    pub(crate) fn record_damage(&self, ip: IpAddr) -> crate::storage::RecordDamage {
        let read = || self.read_record_damage(ip);
        let kept = &self.state.kept;
        kept.get(&self.state, ip, |disk| &mut disk.damage, read)
            .as_ref()
            .clone()
    }

    fn read_record_damage(&self, ip: IpAddr) -> crate::storage::RecordDamage {
        let mut damage = self
            .state
            .record_view(ip, &self.state.disk_now(ip))
            .report();
        if !damage.damaged.is_empty() {
            let damaged = damage.damaged.iter().map(|(_, id)| *id).collect();
            damage.reads_wrong = self
                .state
                .record_copies(ip, Some(&damaged))
                .into_iter()
                .filter(|copy| {
                    copy.locations
                        .iter()
                        .any(|(path, bytes)| self.reads_wrong(ip, path, bytes))
                })
                .map(|copy| ((copy.shard, copy.id), copy.declaration))
                .filter(|(record, _)| damage.damaged.contains(record))
                .collect();
        }
        damage
    }

    /// Whether a read of `bytes` of `ip`'s file at `path` surely shows
    /// damage.
    pub(crate) fn reads_wrong(&self, ip: IpAddr, path: &str, bytes: &Range<u64>) -> bool {
        self.file_id_of(ip, path)
            .ok()
            .and_then(|file_id| self.state.files.get(&file_id))
            .is_some_and(|file| file.image.reads_wrong(bytes))
    }

    /// Keep a [`claim`](moonpool_buggify::record::claim) of a task of
    /// `owner`: the file at `path` on its disk belongs to its copy of
    /// `shard`. A file may belong to the copies of several shards (two
    /// shards over one store): each claim adds its shard.
    pub(crate) fn claim_file(&mut self, owner: IpAddr, shard: &str, path: &str) {
        // The claim of the code outlives the one that the engine kept.
        let name = (owner, normalize_path(path));
        self.state.kept_owners.remove(&(name, Arc::from(shard)));
        self.state
            .claims
            .entry(owner)
            .or_default()
            .entry(normalize_path(path))
            .or_default()
            .insert(Arc::from(shard));
        self.state.holds_store_again(owner, path);
        self.state.note_owners_from(owner, &normalize_path(path));
        self.state.settle_strikes(owner);
    }

    /// Keep a [`claim_family`](moonpool_buggify::record::claim_family) of
    /// a task of `owner`: the file at `path` on its disk belongs to its
    /// copy of every shard whose name starts with `prefix`.
    pub(crate) fn claim_family(&mut self, owner: IpAddr, prefix: &str, path: &str) {
        self.state
            .families
            .entry(owner)
            .or_default()
            .entry(normalize_path(path))
            .or_default()
            .insert(Arc::from(prefix));
        self.state.holds_store_again(owner, path);
        self.state.note_owners_from(owner, &normalize_path(path));
        self.state.settle_strikes(owner);
    }

    /// Keep a [`unit`](moonpool_buggify::record::unit) of a task of `owner`:
    /// its next writes at `locations` count together.
    pub(crate) fn declare_unit(
        &mut self,
        owner: IpAddr,
        locations: &[moonpool_buggify::record::Location],
    ) {
        self.state.declare_unit(owner, locations);
    }

    /// Keep a [`grow`](moonpool_buggify::record::grow) of a task of `owner`.
    pub(crate) fn declare_growth(
        &mut self,
        owner: IpAddr,
        zeros: &moonpool_buggify::record::Location,
        beside: &moonpool_buggify::record::Location,
    ) {
        self.state.declare_growth(owner, zeros, beside);
    }

    /// Keep a [`withdraw`](moonpool_buggify::record::withdraw) of a task of
    /// `owner`.
    pub(crate) fn withdraw_records(
        &mut self,
        owner: IpAddr,
        locations: &[moonpool_buggify::record::Location],
    ) {
        let places: Vec<(String, Range<u64>)> = locations
            .iter()
            .map(|at| (normalize_path(&at.path), at.bytes.clone()))
            .collect();
        self.state.records.withdraw(owner, &places);
    }

    /// Keep a [`give_up`](moonpool_buggify::record::give_up) of a task of
    /// `owner`: no file in `directory` on its disk holds a copy.
    pub(crate) fn give_up_store(&mut self, owner: IpAddr, directory: &str) {
        // The root is the empty name, as `directory_of` gives it.
        let directory = normalize_path(directory);
        let directory = directory.trim_end_matches('/').to_string();
        let names = self.state.path_to_file.iter();
        // A crash can bring a deleted file back.
        let left: BTreeSet<super::state::FileId> = names
            .chain(self.state.durable_paths.iter())
            .filter(|((ip, path), _)| *ip == owner && directory_of(path) == directory)
            .map(|(_, file_id)| *file_id)
            .collect();
        for file_id in left {
            if let Some(file) = self.state.files.get_mut(&file_id) {
                file.given_up = true;
                file.clear_strikes();
            }
        }
        // The same for a file whose name a crash took before, alone or with
        // the whole directory: when nothing said whose it was, it was of the
        // store that the code drops. A directory lost in there may be another
        // store, so its entry stays.
        self.state.lost_entries.retain(|(ip, path), entry| {
            *ip != owner || !entry.is_of_store(path, &directory) || !entry.names_no_shard()
        });
        self.state
            .given_up
            .entry(owner)
            .or_default()
            .insert(directory);
    }

    /// Keep a `record!` call of a task of `owner`.
    pub(crate) fn declare_record(&mut self, owner: Option<IpAddr>, record: Record) {
        if let Some(ip) = owner {
            for location in &record.locations {
                self.state.holds_store_again(ip, &location.path);
            }
        }
        let rewrite = (record.stands == Stands::AsBefore).then_some(record.id);
        let number = self.state.records.declare(owner, record);
        let Some(ip) = owner else {
            return;
        };
        // A repair in place goes on with the copy whose bytes it keeps, also
        // when a crash cut that copy before its last location landed. Bytes
        // that the code writes again say nothing: they can be left from a cut
        // copy. A merge reads the last copy written whole, looked for before
        // its keys move.
        let last = rewrite.and_then(|_| self.copy_before(ip, number));
        let kept = self.adopt(ip, number);
        if let Some(id) = rewrite
            && let Some(old) = kept.or(last)
        {
            self.state.records.goes_on(id, (old, number));
        }
    }

    /// The last copy of the record of declaration `number` that `ip` wrote
    /// before it and that its disk still shows, all of it or a part, under
    /// any name. The code can cut a copy off again (a batch that the disk had
    /// no room for).
    fn copy_before(&self, ip: IpAddr, number: u64) -> Option<u64> {
        let copies: BTreeSet<u64> = self.state.records.written_before(number).collect();
        if copies.is_empty() {
            return None;
        }
        self.state
            .path_to_file
            .range((ip, String::new())..)
            .take_while(|((owner, _), _)| *owner == ip)
            .filter_map(|(_, file)| self.state.files.get(file))
            .flat_map(|file| file.image.keys().runs())
            .map(|(_, key)| split_key(key).0)
            .filter(|shown| copies.contains(shown))
            .max()
    }

    /// The copy of the record of declaration `number` that the disk of `ip`
    /// shows, when a part of it is a hole that no sync filled, with its holes.
    fn hole_before(&self, ip: IpAddr, number: u64) -> Option<Repaired> {
        if self.state.records.keeps_any(number) {
            // It holds the record already.
            return None;
        }
        let old = self.state.records.holed_before(number)?;
        let maps = |durable: bool| {
            (self.state.images_of(ip)).map(move |(_, _, image)| {
                if durable {
                    image.durable_keys()
                } else {
                    image.keys()
                }
            })
        };
        self.state.records.holes_of(old, maps(false), maps(true))
    }

    /// A new declaration of a record adopts the bytes that an earlier
    /// declaration of the same record, in the same store, keys on `ip`'s
    /// disk inside its locations: each such run of the earlier key, all of
    /// it, takes the new key, now and at the last sync, and counts as
    /// landed. The code says again what those bytes hold: it rewrites
    /// part of a record (a hint block) and keeps the rest where it is.
    /// Where the code keeps a location and the disk shows nothing of the
    /// record, all of it is a hole ([`FileImage::add_hole`]).
    /// Answers the last declaration whose bytes, as the disk shows them now,
    /// it adopted at a location that the code keeps.
    fn adopt(&mut self, ip: IpAddr, number: u64) -> Option<u64> {
        let mut last = None;
        let (mut named, mut any_gone) = (None, false);
        let repaired = self.hole_before(ip, number);
        let mut repairs = false;
        for (index, (path, bytes, key)) in (self.state.records.locations_of(number))
            .into_iter()
            .enumerate()
        {
            let Some(file_id) = self
                .state
                .path_to_file
                .get(&(ip, path.to_string()))
                .copied()
            else {
                continue;
            };
            let Some(file) = self.state.files.get_mut(&file_id) else {
                continue;
            };
            let records = &self.state.records;
            let kept = (records.declarations.get(&number))
                .is_some_and(|declaration| declaration.locations[index].kept);
            if kept {
                // The code found the record there by reading it, also where a
                // crash tore the sector beside it.
                for (part, old) in file.image.intact_torn_keys(&bytes) {
                    if records.same_record(old, number) {
                        file.image.key_again(part, old);
                    }
                }
            }
            // Landed are the bytes the disk shows now; a key left only in
            // the durable map (bytes overwritten since the last sync) moves
            // too, but those bytes do not hold the record.
            let mut taken = Vec::new();
            let mut old_keys = Vec::new();
            for (visible, map) in [
                (true, file.image.keys()),
                (false, file.image.durable_keys()),
            ] {
                for (run, old) in map.touching(bytes.clone()) {
                    if records.same_record(old, number) {
                        if visible {
                            let old = Some(split_key(old).0);
                            named = named.max(old);
                            if kept {
                                last = last.max(old);
                            }
                            taken.push(run);
                        }
                        old_keys.push(old);
                    }
                }
                for (_, old) in map.open_holes_on(&bytes) {
                    if records.same_record(old, number) {
                        if kept {
                            last = last.max(Some(split_key(old).0));
                        }
                        old_keys.push(old);
                    }
                }
            }
            let is_gone = kept && taken.is_empty() && !bytes.is_empty();
            if is_gone {
                let torn = file.image.torn_keys_on(&bytes);
                let torn = torn.filter(|old| records.same_record(*old, number));
                named = named.max(torn.map(|old| split_key(old).0).max());
            }
            any_gone |= is_gone;
            if old_keys.is_empty() && !kept {
                continue;
            }
            let others = if kept {
                records.others_in((file_id, &file.image), &bytes, (number, &old_keys))
            } else {
                OfOthers::default()
            };
            if let Some(file) = self.state.files.get_mut(&file_id) {
                file.image.adopt(&old_keys, key);
                if is_gone {
                    file.image.add_hole(&bytes, key);
                }
                if let Some(repaired) = &repaired
                    && old_keys.iter().any(|key| split_key(*key).0 == repaired.0)
                {
                    repairs = true;
                    if taken.is_empty() {
                        repaired.keep_holes(&mut file.image, (&path, &bytes), key);
                    }
                }
            }
            self.state.records.retire(old_keys);
            let landed: Vec<Range<u64>> = taken
                .iter()
                .map(|run| run.start.max(bytes.start)..run.end.min(bytes.end))
                .filter(|run| !run.is_empty())
                .collect();
            self.state.records.adopted(key, (&landed, is_gone), &others);
        }
        if repairs && let Some(Repaired(_, holes)) = repaired {
            self.state.records.repairs(number, holes);
        }
        // A copy with nothing left of its entry is known by its hint, or by
        // what the crash tore.
        last.or(named.filter(|_| any_gone))
    }

    /// The keys that a write of `len` bytes at `offset` to `file_id`, made
    /// now by the task being polled, gives its bytes. It finishes a short
    /// write that put the bytes `again` there before: they keep their keys.
    pub(super) fn write_keys(
        &mut self,
        file_id: FileId,
        (offset, len): (u64, usize),
        again: Range<u64>,
    ) -> Vec<(Range<u64>, Key)> {
        let Some(file) = self.state.files.get(&file_id) else {
            return Vec::new();
        };
        let end = offset.saturating_add(len as u64);
        let writer = crate::executor::current_owner();
        let records = &mut self.state.records;
        let mut keys = records.keys_for_write(writer, &file.path, offset..end);
        let kept: Vec<(Range<u64>, Key)> = (file.image.keys().overlapping(again))
            .flat_map(|(run, key)| gaps_in(&keys, run).map(move |part| (part, key)))
            .collect();
        if !kept.is_empty() {
            keys.extend(kept);
            keys.sort_by_key(|(run, _)| run.start);
        }
        if !keys.is_empty() && writer.is_some_and(|writer| writer != file.owner_ip) {
            records.declarations.shared.get_or_insert_with(Version::new);
        }
        keys
    }

    /// The program wrote `asked` to `file_id`, and the first `len` bytes of it
    /// landed (or the disk lost them): they take `keys`, and no key elsewhere.
    /// The write got the keys `issued` when the program made it.
    pub(super) fn land_keys(
        &mut self,
        file_id: FileId,
        (asked, len): (&Range<u64>, usize),
        issued: &[(Range<u64>, Key)],
        keys: &[(Range<u64>, Key)],
    ) {
        self.state.note_unfinished(file_id, asked, len);
        if let Some(file) = self.state.files.get_mut(&file_id) {
            let bytes = asked.start..asked.start.saturating_add(len as u64);
            let mut replaced: Vec<(Range<u64>, Key)> = file
                .image
                .keys()
                .overlapping(bytes.clone())
                .filter(|(_, key)| !keys.iter().any(|(_, new)| new == key))
                .collect();
            let mut for_no_record: Vec<Range<u64>> = std::iter::once(bytes.clone()).collect();
            for (run, _) in keys {
                cut_from(&mut for_no_record, run);
            }
            // Before the keys: those of a write that the disk lost are
            // durable at once, with the holes.
            for part in &for_no_record {
                replaced.extend(file.image.overwrite_holes(part));
            }
            file.image.rekey(bytes, keys);
            replaced.extend(file.image.take_covered_holes());
            self.state.records.give_away(file_id, replaced);
        }
        if issued.is_empty() {
            return;
        }
        // The declaration that made the write waits for it no more. One that
        // adopted the bytes since then still has its own write to come.
        self.state.records.landed(file_id, issued, keys);
        if !self.state.lost_entries.is_empty()
            && let Some(file) = self.state.files.get(&file_id)
            && self
                .state
                .path_to_file
                .get(&(file.owner_ip, file.path.clone()))
                == Some(&file_id)
        {
            let owners = self.state.records.shards_of(keys);
            let (ip, path) = (file.owner_ip, file.path.clone());
            self.state.add_owners(ip, &path, &owners, &BTreeSet::new());
        }
        if self.state.records.wants_sweep() {
            let images = self.state.files.values().map(|file| &file.image);
            self.state.records.sweep(images);
        }
    }
}

/// The directory of a normalized path: everything before its last `/`.
pub(crate) fn directory_of(path: &str) -> &str {
    path.rfind('/').map_or("", |at| &path[..at])
}

/// How many bytes `parts` have together.
fn length<'a>(parts: impl IntoIterator<Item = &'a Range<u64>>) -> u64 {
    parts.into_iter().map(|part| part.end - part.start).sum()
}

/// Take the bytes of `cut` off each of `parts`.
fn cut_from(parts: &mut Vec<Range<u64>>, cut: &Range<u64>) {
    if parts.iter().any(|part| overlaps(part, cut)) {
        *parts = parts.iter().flat_map(|part| subtract(part, cut)).collect();
    }
}

/// `part` without the bytes of `cut`.
pub(super) fn subtract(part: &Range<u64>, cut: &Range<u64>) -> Vec<Range<u64>> {
    let mut left = Vec::new();
    if cut.start > part.start {
        left.push(part.start..cut.start.min(part.end));
    }
    if cut.end < part.end {
        left.push(cut.end.max(part.start)..part.end);
    }
    left.retain(|range| !range.is_empty());
    left
}

#[cfg(test)]
mod tests {
    mod landing;

    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;

    use moonpool_core::{OpenOptions, StorageFile, StorageProvider};

    use super::{FileId, Hypothesis, RecordView, Rekey, key_of};
    use crate::SimWorld;

    const SECTOR: u64 = crate::storage::SECTOR_SIZE as u64;
    const SECTOR_BYTES: usize = crate::storage::SECTOR_SIZE;

    /// The file of the tests that work on a book with no disk.
    const FILE: FileId = FileId(1);

    /// A world whose disk at `ip` has the directories `d` and `other`.
    fn world(seed: u64) -> SimWorld {
        let mut sim = SimWorld::new_with_seed(seed);
        let provider = sim.storage_provider(ip());
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            provider.create_dir_all("d").await.expect("mkdir");
            provider.create_dir_all("other").await.expect("mkdir");
        }));
        sim
    }

    fn ip() -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 0, 1, 1))
    }

    fn view(sim: &SimWorld) -> RecordView {
        sim.inner
            .read()
            .storage
            .state
            .record_view(ip(), &Hypothesis::default())
    }

    fn damaged(records: &[(&str, u64)]) -> std::collections::BTreeSet<(Arc<str>, u64)> {
        records
            .iter()
            .map(|(shard, id)| (Arc::from(*shard), *id))
            .collect()
    }

    #[test]
    fn joined_hits_answer_as_each_hit_alone() {
        let damage: Vec<(String, std::ops::Range<u64>)> =
            [(2, 5), (4, 9), (9, 11), (14, 14), (16, 18), (17, 17)]
                .map(|(start, end)| ("d/f".to_string(), start..end))
                .into_iter()
                .chain([("d/other".to_string(), 0..40)])
                .collect();
        let hits = &super::Hits::by_file(&damage)["d/f"];
        for start in 0..20 {
            for end in start + 1..21 {
                let mut alone = damage.iter().filter(|(path, _)| path == "d/f");
                assert_eq!(
                    hits.overlaps(&(start..end)),
                    alone.any(|(_, hit)| super::overlaps(hit, &(start..end))),
                    "{start}..{end}"
                );
            }
        }
    }

    /// A merge holds what the copy that its owner can read holds: not what a
    /// later copy says whose bytes are still to be written, or that the code
    /// cut off again. With no copy left it holds only itself.
    #[test]
    fn a_merge_holds_what_the_copy_that_it_reads_holds() {
        use moonpool_buggify::record::Stands;
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Later {
            /// One location of the later copy is still to be written.
            Pending,
            /// The code cut the later copy off.
            Cut,
            /// The code cut every copy off, so there is nothing to hold.
            Gone,
            /// The file of the copy has another name now.
            Renamed,
        }
        for later in [Later::Pending, Later::Cut, Later::Gone, Later::Renamed] {
            let mut sim = world(5);
            let provider = sim.storage_provider(ip());
            owned(&mut sim, async move {
                let file = provider
                    .open("d/f", OpenOptions::create_write())
                    .await
                    .expect("open");
                let put = async |sector: u64, stands| {
                    let bytes = sector * SECTOR..(sector + 1) * SECTOR;
                    moonpool_buggify::record!("s", 9, [("d/f", bytes)], stands = stands);
                };
                let write = async |sector: u64| {
                    let at = sector * SECTOR;
                    file.write_at(at, &[5; SECTOR_BYTES]).await.expect("write");
                    file.sync_all().await.expect("sync");
                };
                put(0, Stands::For(1..3)).await;
                write(0).await;
                match later {
                    Later::Pending => {
                        let parts = [1, 4].map(|at| ("d/f", at * SECTOR..(at + 1) * SECTOR));
                        moonpool_buggify::record!("s", 9, parts, stands = Stands::For(1..5));
                        write(1).await;
                    }
                    Later::Cut => {
                        put(1, Stands::For(1..5)).await;
                        write(1).await;
                        file.set_len(SECTOR).await.expect("cut");
                        file.sync_all().await.expect("sync");
                    }
                    Later::Gone => {
                        file.set_len(0).await.expect("cut");
                        file.sync_all().await.expect("sync");
                    }
                    Later::Renamed => {
                        provider.rename("d/f", "d/g").await.expect("rename");
                        provider.sync_dir("d").await.expect("sync");
                    }
                }
                let to = if later == Later::Renamed {
                    "d/g"
                } else {
                    "d/f"
                };
                let bytes = 2 * SECTOR..3 * SECTOR;
                moonpool_buggify::record!("s", 9, [(to, bytes)], stands = Stands::AsBefore);
                write(2).await;
            });
            let copies = sim.record_copies(ip());
            let held: Vec<_> = copies.into_iter().map(|copy| copy.stands).collect();
            let read = (later != Later::Gone).then_some(1..3);
            assert_eq!(held, [read], "{later:?}");
        }
    }

    /// A boot ends before the last location of a second copy lands. A merge
    /// that writes over what landed of it still holds what the first copy
    /// holds: it reads that one.
    #[test]
    fn a_merge_over_a_cut_copy_holds_what_the_whole_one_holds() {
        use moonpool_buggify::record::Stands;
        for (at, cut) in [(1, 1..5), (1, 1..2), (2, 1..2)] {
            let mut sim = world(5);
            let provider = sim.storage_provider(ip());
            owned(&mut sim, async move {
                let file = provider
                    .open("d/f", OpenOptions::create_write())
                    .await
                    .expect("open");
                let whole = [("d/f", 0..SECTOR)];
                moonpool_buggify::record!("s", 9, whole, stands = Stands::For(1..3));
                file.write_at(0, &[5; SECTOR_BYTES]).await.expect("write");
                let parts = [1, 4].map(|at| ("d/f", at * SECTOR..(at + 1) * SECTOR));
                moonpool_buggify::record!("s", 9, parts, stands = Stands::For(cut));
                file.write_at(SECTOR, &[5; SECTOR_BYTES])
                    .await
                    .expect("write");
                file.sync_all().await.expect("sync");
            });
            let _ = sim.inner.write().storage.simulate_exit(ip());
            let provider = sim.storage_provider(ip());
            owned(&mut sim, async move {
                let file = provider
                    .open("d/f", OpenOptions::read_write())
                    .await
                    .expect("open");
                let to = [("d/f", at * SECTOR..(at + 1) * SECTOR)];
                moonpool_buggify::record!("s", 9, to, stands = Stands::AsBefore);
                file.write_at(at * SECTOR, &[5; SECTOR_BYTES])
                    .await
                    .expect("write");
                file.sync_all().await.expect("sync");
            });
            let copies = sim.record_copies(ip());
            let held: Vec<_> = copies.into_iter().map(|copy| copy.stands).collect();
            assert_eq!(held, [Some(1..3)], "over sector {at}");
        }
    }

    /// A crash cuts a second copy after its entry landed. A repair that keeps
    /// the entry holds what that copy holds, not what the older one does.
    #[test]
    fn a_repair_holds_what_the_bytes_that_it_keeps_hold() {
        use moonpool_buggify::record::{Location, Stands};
        let mut sim = world(5);
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let file = provider
                .open("d/f", OpenOptions::create_write())
                .await
                .expect("open");
            let whole = [("d/f", 0..SECTOR)];
            moonpool_buggify::record!("s", 9, whole, stands = Stands::For(1..3));
            file.write_at(0, &[5; SECTOR_BYTES]).await.expect("write");
            let parts = [1, 2].map(|at| ("d/f", at * SECTOR..(at + 1) * SECTOR));
            moonpool_buggify::record!("s", 9, parts, stands = Stands::For(1..5));
            file.write_at(2 * SECTOR, &[5; SECTOR_BYTES])
                .await
                .expect("write");
            file.sync_all().await.expect("sync");
        });
        let _ = sim.inner.write().storage.simulate_exit(ip());
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let file = provider
                .open("d/f", OpenOptions::read_write())
                .await
                .expect("open");
            let parts = [
                Location::new("d/f", SECTOR..2 * SECTOR),
                Location::kept("d/f", 2 * SECTOR..3 * SECTOR),
            ];
            moonpool_buggify::record!("s", 9, parts, stands = Stands::AsBefore);
            file.write_at(SECTOR, &[5; SECTOR_BYTES])
                .await
                .expect("write");
            file.sync_all().await.expect("sync");
        });
        let copies = sim.record_copies(ip());
        let held: Vec<_> = copies.into_iter().map(|copy| copy.stands).collect();
        assert_eq!(held, [Some(1..5)]);
    }

    /// What a copy holds beside its record is part of what a read of the disk
    /// takes, so a change of it makes a kept read old.
    #[test]
    fn a_copy_that_goes_on_changes_the_version_of_its_disk() {
        let mut book = super::RecordBook::default();
        let mut declare = |stands| {
            let record = moonpool_buggify::record::Record {
                shard: "s".to_string(),
                id: 9,
                locations: vec![moonpool_buggify::record::Location {
                    path: "d/f".to_string(),
                    bytes: 0..SECTOR,
                    kept: false,
                }],
                stands,
                site: "test",
            };
            book.declare(Some(ip()), record)
        };
        let old = declare(moonpool_buggify::record::Stands::For(1..3));
        let number = declare(moonpool_buggify::record::Stands::AsBefore);
        let before = book.version_of(ip());
        book.goes_on(9, (old, number));
        assert_eq!(book.stands_of(9, number), Some(1..3));
        assert_ne!(book.version_of(ip()), before);
    }

    /// A declaration waits as long as a write of its owner can still come: not
    /// when it has no byte, and not when later ones took all its bytes.
    #[test]
    fn only_a_declaration_with_a_write_to_come_is_pending() {
        let mut book = super::RecordBook::default();
        let declare = |book: &mut super::RecordBook, id, bytes| {
            let at = moonpool_buggify::record::Location {
                path: "d/f".to_string(),
                bytes,
                kept: false,
            };
            let record = moonpool_buggify::record::Record {
                shard: "s".to_string(),
                id,
                locations: vec![at],
                stands: moonpool_buggify::record::Stands::Itself,
                site: "test",
            };
            book.declare(Some(ip()), record)
        };
        let empty = declare(&mut book, 1, 0..0);
        let early = declare(&mut book, 2, 0..SECTOR);
        book.landed(FILE, &[], &[]);
        assert_eq!(book.pending, [early], "no write waits for {empty}");
        let late = declare(&mut book, 3, 0..SECTOR);
        let other = declare(&mut book, 4, SECTOR..2 * SECTOR);
        let keys = book.keys_for_write(Some(ip()), "d/f", 0..SECTOR);
        assert_eq!(keys, [(0..SECTOR, key_of(late, 0))]);
        assert_eq!(
            book.pending,
            [early, late, other],
            "a write that may still fail takes nothing"
        );
        book.landed(FILE, &keys, &keys);
        assert_eq!(book.pending, [other], "the later one took it");
    }

    /// A write of an earlier declaration was on its way when the code made a
    /// later one for the same bytes: the later one still waits for its write.
    #[test]
    fn a_write_that_lands_late_takes_nothing_from_a_later_declaration() {
        let mut book = super::RecordBook::default();
        let record = |id| moonpool_buggify::record::Record {
            shard: "s".into(),
            id,
            locations: vec![moonpool_buggify::record::Location::new("d/f", 0..SECTOR)],
            stands: moonpool_buggify::record::Stands::Itself,
            site: "test",
        };
        book.declare(Some(ip()), record(1));
        let early = book.keys_for_write(Some(ip()), "d/f", 0..SECTOR);
        let late = book.declare(Some(ip()), record(2));
        book.landed(FILE, &early, &early);
        assert_eq!(book.pending, [late]);
        let keys = book.keys_for_write(Some(ip()), "d/f", 0..SECTOR);
        assert_eq!(keys, [(0..SECTOR, key_of(late, 0))]);
    }

    /// `ip` writes record `id` of shard `s` with its identity in `d/hint`
    /// (one sector at `id`) and its data in `d/data` (one sector at `id`),
    /// and syncs both.
    fn put(sim: &mut SimWorld, ids: &[u64]) {
        let provider = sim.storage_provider(ip());
        let ids = ids.to_vec();
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let hint = provider
                .open("d/hint", OpenOptions::create_write())
                .await
                .expect("open");
            let data = provider
                .open("d/data", OpenOptions::create_write())
                .await
                .expect("open");
            for id in ids {
                let at = id * SECTOR;
                moonpool_buggify::record!(
                    "s",
                    id,
                    [("d/hint", at..at + SECTOR), ("./d/data", at..at + SECTOR)]
                );
                hint.write_at(at, &[1; SECTOR_BYTES]).await.expect("write");
                data.write_at(at, &[2; SECTOR_BYTES]).await.expect("write");
            }
            hint.sync_all().await.expect("sync");
            data.sync_all().await.expect("sync");
        }));
    }

    fn corrupt(sim: &SimWorld, path: &str, sector: u64) {
        sim.corrupt_process_file_bytes(ip(), path, sector * SECTOR..sector * SECTOR + 8)
            .expect("corrupt");
    }

    #[test]
    fn one_damaged_location_costs_its_record_and_two_cost_the_copy() {
        let mut sim = world(1);
        put(&mut sim, &[0, 1, 2]);
        assert_eq!(
            view(&sim),
            RecordView::default(),
            "clean records cost nothing"
        );
        corrupt(&sim, "d/data", 1);
        let seen = view(&sim);
        assert_eq!(seen.damaged, damaged(&[("s", 1)]));
        assert!(seen.whole.is_empty() && !seen.machine);
        corrupt(&sim, "d/hint", 1);
        let seen = view(&sim);
        assert!(
            seen.whole.contains("s"),
            "a second location of one record costs the copy"
        );
    }

    #[test]
    fn a_record_written_again_is_clean_again_and_its_old_bytes_are_dead() {
        let mut sim = world(2);
        put(&mut sim, &[0]);
        corrupt(&sim, "d/data", 0);
        assert_eq!(view(&sim).damaged, damaged(&[("s", 0)]));
        // The same record, again, somewhere else in the same store.
        let provider = sim.storage_provider(ip());
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let hint = provider
                .open("d/hint", OpenOptions::read_write())
                .await
                .expect("open");
            let data = provider
                .open("d/data", OpenOptions::read_write())
                .await
                .expect("open");
            moonpool_buggify::record!(
                "s",
                0,
                [
                    ("d/hint", 4 * SECTOR..5 * SECTOR),
                    ("d/data", 4 * SECTOR..5 * SECTOR)
                ]
            );
            hint.write_at(4 * SECTOR, &[3; SECTOR_BYTES])
                .await
                .expect("write");
            data.write_at(4 * SECTOR, &[4; SECTOR_BYTES])
                .await
                .expect("write");
            hint.sync_all().await.expect("sync");
            data.sync_all().await.expect("sync");
        }));
        assert_eq!(
            view(&sim),
            RecordView::default(),
            "the last complete declaration is the copy"
        );
        // A second damaged location of the dead declaration still costs
        // the copy: an open reads the dead records too.
        corrupt(&sim, "d/hint", 0);
        assert!(view(&sim).whole.contains("s"));
    }

    #[test]
    fn a_declaration_that_lands_in_part_is_not_the_copy() {
        let mut sim = world(3);
        put(&mut sim, &[0]);
        let provider = sim.storage_provider(ip());
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let hint = provider
                .open("d/hint", OpenOptions::read_write())
                .await
                .expect("open");
            moonpool_buggify::record!(
                "s",
                0,
                [
                    ("d/hint", 4 * SECTOR..5 * SECTOR),
                    ("d/data", 4 * SECTOR..5 * SECTOR)
                ]
            );
            hint.write_at(4 * SECTOR, &[3; SECTOR_BYTES])
                .await
                .expect("write");
            hint.sync_all().await.expect("sync");
        }));
        // The new declaration has one location that never landed: it is a
        // damaged record that is not the copy. The old one stays the copy.
        assert_eq!(view(&sim), RecordView::default());
        corrupt(&sim, "d/data", 0);
        assert_eq!(
            view(&sim).damaged,
            damaged(&[("s", 0)]),
            "the old copy is the one that counts"
        );
        corrupt(&sim, "d/hint", 4);
        assert_eq!(
            view(&sim).damaged,
            damaged(&[("s", 0)]),
            "a declaration still being written is the copy it will be"
        );
        assert!(
            view(&sim).whole.is_empty(),
            "the data has not landed yet: no second bad location"
        );
    }

    /// A commit that a full disk cut short, and that the code cut away: the
    /// old copy never stopped to be the copy, so damage there costs the record.
    #[test]
    fn a_declaration_that_never_landed_whole_and_is_cut_away_deletes_no_record() {
        let mut sim = world(3);
        put(&mut sim, &[0]);
        let provider = sim.storage_provider(ip());
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let hint = provider.open("d/hint", OpenOptions::read_write());
            let hint = hint.await.expect("open");
            let data = provider.open("d/data", OpenOptions::read_write());
            let data = data.await.expect("open");
            moonpool_buggify::record!(
                "s",
                0,
                [
                    ("d/hint", 4 * SECTOR..5 * SECTOR),
                    ("d/hint", 5 * SECTOR..6 * SECTOR),
                    ("d/data", 4 * SECTOR..5 * SECTOR)
                ]
            );
            let write = data.write_at(4 * SECTOR, &[4; SECTOR_BYTES]);
            write.await.expect("write");
            data.sync_all().await.expect("sync");
            // The second location in the hint file never lands. The code cuts
            // that file, and leaves the data for later.
            let write = hint.write_at(4 * SECTOR, &[3; SECTOR_BYTES]);
            write.await.expect("write");
            hint.set_len(4 * SECTOR).await.expect("cut");
            hint.sync_all().await.expect("sync");
        }));
        let copies = sim.record_copies(ip());
        assert_eq!(copies.len(), 1, "the old copy: {copies:?}");
        assert_eq!(copies[0].locations[0].1, 0..SECTOR);
        corrupt(&sim, "d/data", 0);
        assert_eq!(view(&sim).damaged, damaged(&[("s", 0)]));
    }

    /// The code gave up a write of a record and used the place for another
    /// one. The first of the two never landed whole, so the older copy stays
    /// the copy.
    #[test]
    fn a_declaration_whose_place_another_record_took_before_it_landed_deletes_no_record() {
        let mut sim = world(3);
        put(&mut sim, &[0]);
        let provider = sim.storage_provider(ip());
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let hint = provider.open("d/hint", OpenOptions::read_write());
            let hint = hint.await.expect("open");
            let data = provider.open("d/data", OpenOptions::read_write());
            let data = data.await.expect("open");
            moonpool_buggify::record!(
                "s",
                0,
                [
                    ("d/hint", 4 * SECTOR..5 * SECTOR),
                    ("d/data", 4 * SECTOR..5 * SECTOR),
                    ("d/data", 5 * SECTOR..6 * SECTOR)
                ]
            );
            let write = data.write_at(4 * SECTOR, &[4; 2 * SECTOR_BYTES]);
            write.await.expect("write");
            data.sync_all().await.expect("sync");
            // Its hint never lands. The next record is shorter.
            moonpool_buggify::record!(
                "s",
                1,
                [
                    ("d/hint", 4 * SECTOR..5 * SECTOR),
                    ("d/data", 4 * SECTOR..5 * SECTOR)
                ]
            );
            for file in [&data, &hint] {
                let write = file.write_at(4 * SECTOR, &[5; SECTOR_BYTES]);
                write.await.expect("write");
                file.sync_all().await.expect("sync");
            }
        }));
        let copies = sim.record_copies(ip());
        let old = copies.iter().find(|copy| copy.id == 0);
        let old = old.expect("a copy of record 0");
        assert_eq!(old.locations[0].1, 0..SECTOR, "{copies:?}");
        corrupt(&sim, "d/data", 0);
        assert_eq!(view(&sim).damaged, damaged(&[("s", 0)]));
    }

    /// A location landed in part, and the code then cut a part of that away.
    /// What is left never held the record: the older copy stays the copy.
    #[test]
    fn a_part_of_a_location_that_never_landed_whole_is_no_copy() {
        let mut sim = world(3);
        put(&mut sim, &[0]);
        let provider = sim.storage_provider(ip());
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let hint = provider.open("d/hint", OpenOptions::read_write());
            let hint = hint.await.expect("open");
            let data = provider.open("d/data", OpenOptions::read_write());
            let data = data.await.expect("open");
            moonpool_buggify::record!(
                "s",
                0,
                [
                    ("d/hint", 4 * SECTOR..5 * SECTOR),
                    ("d/data", 4 * SECTOR..7 * SECTOR)
                ]
            );
            let write = hint.write_at(4 * SECTOR, &[3; SECTOR_BYTES]);
            write.await.expect("write");
            hint.sync_all().await.expect("sync");
            let write = data.write_at(4 * SECTOR, &[4; 2 * SECTOR_BYTES]);
            write.await.expect("write");
            data.set_len(5 * SECTOR).await.expect("cut");
            data.sync_all().await.expect("sync");
        }));
        let copies = sim.record_copies(ip());
        let old = copies.iter().find(|copy| copy.id == 0);
        let old = old.expect("a copy of record 0");
        assert_eq!(old.locations[0].1, 0..SECTOR, "{copies:?}");
        corrupt(&sim, "d/data", 0);
        assert_eq!(view(&sim).damaged, damaged(&[("s", 0)]));
    }

    /// Run `job` to its end as a task that the machine owns, stepping the
    /// world between polls.
    fn owned(sim: &mut SimWorld, job: impl std::future::Future<Output = ()> + Send + 'static) {
        let mut job = Some(job);
        let mut task = None;
        crate::executor::Executor::new(0)
            .block_on(std::future::poll_fn(|context| {
                let handle = task.get_or_insert_with(|| {
                    crate::executor::spawn_owned("writer", ip(), job.take().expect("once"))
                });
                if let std::task::Poll::Ready(done) = std::pin::Pin::new(handle).poll(context) {
                    return std::task::Poll::Ready(done);
                }
                if sim.has_pending_events() {
                    sim.step();
                }
                context.waker().wake_by_ref();
                std::task::Poll::Pending
            }))
            .expect("the job ends");
    }

    /// The disk was full in the middle of a batch, after a record of it was
    /// whole and durable. The code gives the batch up and cuts one file after
    /// the other. The older copy is the copy all the time.
    #[test]
    fn a_record_that_the_code_withdraws_hides_no_older_copy() {
        for (withdraws, cuts) in [(true, 0), (true, 1), (true, 2), (false, 1)] {
            let mut sim = world(3);
            put(&mut sim, &[0]);
            let provider = sim.storage_provider(ip());
            let job = async move {
                let hint = provider.open("d/hint", OpenOptions::read_write());
                let hint = hint.await.expect("open");
                let data = provider.open("d/data", OpenOptions::read_write());
                let data = data.await.expect("open");
                let new = 4 * SECTOR..5 * SECTOR;
                moonpool_buggify::record!("s", 0, [("d/hint", new.clone()), ("d/data", new)]);
                for file in [&data, &hint] {
                    let write = file.write_at(4 * SECTOR, &[4; SECTOR_BYTES]);
                    write.await.expect("write");
                    file.sync_all().await.expect("sync");
                }
                if withdraws {
                    let end = 4 * SECTOR..u64::MAX;
                    let places = [("d/hint", end.clone()), ("d/data", end)];
                    moonpool_buggify::record::withdraw(|| places);
                }
                for file in [&data, &hint].into_iter().take(cuts) {
                    file.set_len(4 * SECTOR).await.expect("cut");
                    file.sync_all().await.expect("sync");
                }
            };
            owned(&mut sim, job);
            let copies = sim.record_copies(ip());
            let old = copies.iter().any(|copy| copy.locations[0].1 == (0..SECTOR));
            assert_eq!(old, withdraws, "{cuts} cuts: {copies:?}");
            corrupt(&sim, "d/data", 0);
            let expected = if withdraws {
                damaged(&[("s", 0)])
            } else {
                damaged(&[])
            };
            assert_eq!(view(&sim).damaged, expected, "{cuts} cuts");
        }
    }

    /// The disk was full before the hint of a record landed. The code gives
    /// the batch up, and then writes zeros over the place of the hint to make
    /// room for the next batch. They finish no record that it withdrew.
    #[test]
    fn a_later_write_finishes_no_record_that_the_code_withdrew() {
        for withdraws in [true, false] {
            let mut sim = world(3);
            put(&mut sim, &[0]);
            let provider = sim.storage_provider(ip());
            let job = async move {
                let hint = provider.open("d/hint", OpenOptions::read_write());
                let hint = hint.await.expect("open");
                let data = provider.open("d/data", OpenOptions::read_write());
                let data = data.await.expect("open");
                let new = 4 * SECTOR..5 * SECTOR;
                moonpool_buggify::record!("s", 0, [("d/hint", new.clone()), ("d/data", new)]);
                let write = data.write_at(4 * SECTOR, &[4; SECTOR_BYTES]);
                write.await.expect("write");
                data.sync_all().await.expect("sync");
                if withdraws {
                    let end = 4 * SECTOR..u64::MAX;
                    let places = [("d/hint", end.clone()), ("d/data", end)];
                    moonpool_buggify::record::withdraw(|| places);
                }
                data.set_len(4 * SECTOR).await.expect("cut");
                data.sync_all().await.expect("sync");
                let zeros = hint.write_at(4 * SECTOR, &[0; SECTOR_BYTES]);
                zeros.await.expect("write");
                hint.sync_all().await.expect("sync");
            };
            owned(&mut sim, job);
            corrupt(&sim, "d/data", 0);
            let expected = if withdraws {
                damaged(&[("s", 0)])
            } else {
                damaged(&[])
            };
            assert_eq!(view(&sim).damaged, expected, "withdraws: {withdraws}");
        }
    }

    #[test]
    fn a_record_declared_again_and_rewritten_in_place_keeps_its_key() {
        let mut sim = world(11);
        put(&mut sim, &[0]);
        let provider = sim.storage_provider(ip());
        // In a task the machine owns: a declaration adopts on its owner's
        // disk.
        let job = async move {
            let hint = provider
                .open("d/hint", OpenOptions::read_write())
                .await
                .expect("open");
            // A journal declares a record again, then writes back only its
            // hint: the entry stays where it was.
            moonpool_buggify::record!("s", 0, [("d/hint", 0..SECTOR), ("d/data", 0..SECTOR)]);
            hint.write_at(0, &[5; SECTOR_BYTES]).await.expect("write");
            hint.sync_all().await.expect("sync");
        };
        owned(&mut sim, job);
        assert_eq!(view(&sim), RecordView::default());
        assert_eq!(
            sim.record_copies(ip()).len(),
            1,
            "the new declaration is the copy"
        );
        corrupt(&sim, "d/data", 0);
        assert_eq!(
            view(&sim).damaged,
            damaged(&[("s", 0)]),
            "the entry still holds it"
        );
        corrupt(&sim, "d/hint", 0);
        assert!(
            view(&sim).whole.contains("s"),
            "two bad locations cost the copy"
        );
    }

    /// A write that fails leaves its declaration waiting, and the code goes on
    /// in the same boot: a journal opens again, keeps the entry and writes the
    /// hint back. The bytes then belong to the later declaration, so damage
    /// there costs the record. (`sim-journal` keyed 2230182024572263752.)
    #[test]
    fn a_write_after_a_failed_one_belongs_to_the_later_declaration() {
        use moonpool_buggify::record::Location;

        let mut sim = world(11);
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let hint = provider.open("d/hint", OpenOptions::create_write());
            let hint = hint.await.expect("open");
            let data = provider.open("d/data", OpenOptions::create_write());
            let data = data.await.expect("open");
            moonpool_buggify::record!("s", 0, [("d/hint", 0..SECTOR), ("d/data", 0..SECTOR)]);
            data.write_at(0, &[2; SECTOR_BYTES]).await.expect("write");
            data.sync_all().await.expect("sync");
            // The write of the hint never comes, as after an I/O error.
            moonpool_buggify::record!(
                "s",
                0,
                [
                    Location::new("d/hint", 0..SECTOR),
                    Location::kept("d/data", 0..SECTOR)
                ]
            );
            hint.write_at(0, &[1; SECTOR_BYTES]).await.expect("write");
            hint.sync_all().await.expect("sync");
        });
        assert_eq!(view(&sim), RecordView::default());
        corrupt(&sim, "d/hint", 0);
        assert_eq!(view(&sim).damaged, damaged(&[("s", 0)]));
        corrupt(&sim, "d/data", 0);
        assert!(view(&sim).whole.contains("s"), "both locations are bad");
    }

    #[test]
    fn damage_with_no_key_costs_the_shards_of_its_directory_or_the_machine() {
        let mut sim = world(4);
        put(&mut sim, &[0]);
        let provider = sim.storage_provider(ip());
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            for path in ["d/meta", "other/file"] {
                let file = provider
                    .open(path, OpenOptions::create_write())
                    .await
                    .expect("open");
                file.write_at(0, &[9; SECTOR_BYTES]).await.expect("write");
                file.sync_all().await.expect("sync");
            }
        }));
        corrupt(&sim, "d/meta", 0);
        let seen = view(&sim);
        assert!(
            seen.whole.contains("s") && !seen.machine,
            "no key in a keyed directory"
        );
        let mut sim = world(4);
        put(&mut sim, &[0]);
        let provider = sim.storage_provider(ip());
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let file = provider
                .open("other/file", OpenOptions::create_write())
                .await
                .expect("open");
            file.write_at(0, &[9; SECTOR_BYTES]).await.expect("write");
            file.sync_all().await.expect("sync");
        }));
        corrupt(&sim, "other/file", 0);
        let seen = view(&sim);
        assert!(
            seen.machine && seen.whole.is_empty(),
            "no key in the whole directory"
        );
    }

    #[test]
    fn keys_move_with_a_rename_and_go_with_a_delete() {
        let mut sim = world(5);
        put(&mut sim, &[0]);
        let provider = sim.storage_provider(ip());
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            provider.rename("d/data", "d/data2").await.expect("rename");
        }));
        corrupt(&sim, "d/data2", 0);
        assert_eq!(
            view(&sim).damaged,
            damaged(&[("s", 0)]),
            "the key moved with its bytes"
        );
        let provider = sim.storage_provider(ip());
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            provider.delete("d/data2").await.expect("delete");
        }));
        // The data location is gone: the declaration is no longer complete,
        // so it is not a copy; its one bad location costs nothing more.
        assert_eq!(view(&sim), RecordView::default());
    }

    #[test]
    fn a_location_written_in_two_short_writes_lands_whole() {
        let mut sim = world(6);
        let provider = sim.storage_provider(ip());
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let file = provider
                .open("d/one", OpenOptions::create_write())
                .await
                .expect("open");
            moonpool_buggify::record!("s", 7, [("d/one", 0..2 * SECTOR)]);
            file.write_at(0, &[1; SECTOR_BYTES]).await.expect("write");
            file.write_at(SECTOR, &[1; SECTOR_BYTES])
                .await
                .expect("write");
            file.sync_all().await.expect("sync");
        }));
        assert_eq!(view(&sim), RecordView::default());
        corrupt(&sim, "d/one", 1);
        assert_eq!(view(&sim).damaged, damaged(&[("s", 7)]));
    }

    fn view_of(sim: &SimWorld, fault: &Hypothesis) -> RecordView {
        sim.inner.read().storage.state.record_view(ip(), fault)
    }

    /// `ip` writes `len` bytes at `at` in `path`, under `record` when one is
    /// given, and syncs them when `synced`.
    fn write(
        sim: &mut SimWorld,
        path: &'static str,
        at: u64,
        len: usize,
        record: Option<u64>,
        synced: bool,
    ) {
        let provider = sim.storage_provider(ip());
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let file = provider
                .open(path, OpenOptions::create_write())
                .await
                .expect("open");
            if let Some(id) = record {
                moonpool_buggify::record!("s", id, [(path, at..at + len as u64)]);
            }
            file.write_at(at, &vec![5; len]).await.expect("write");
            if synced {
                file.sync_all().await.expect("sync");
            }
        }));
    }

    #[test]
    fn a_crash_reads_the_bytes_it_reverts_with_their_durable_keys() {
        let mut sim = world(7);
        put(&mut sim, &[0]);
        // Synced bytes that no record names, then record 9 over them, not
        // synced: a crash that keeps the old bytes leaves no key there.
        write(&mut sim, "d/data", 3 * SECTOR, SECTOR_BYTES, None, true);
        write(&mut sim, "d/data", 3 * SECTOR, SECTOR_BYTES, Some(9), false);
        let strike = |durable| Hypothesis {
            damage: vec![("d/data".to_string(), 3 * SECTOR..4 * SECTOR)],
            durable,
            ..Hypothesis::default()
        };
        assert_eq!(
            view_of(&sim, &strike(false)).damaged,
            damaged(&[("s", 9)]),
            "damage as the bytes are now costs record 9"
        );
        let seen = view_of(&sim, &strike(true));
        assert!(
            seen.whole.contains("s"),
            "after a crash the bytes carry no key: they cost the copy"
        );
    }

    /// Record 5 on three sectors, then again on the first one alone. The old
    /// bytes keep its key, also on the far side of a sector that lost it.
    #[test]
    fn a_fault_on_the_old_bytes_of_a_shorter_record_costs_the_record() {
        let mut sim = world(11);
        let provider = sim.storage_provider(ip());
        owned(&mut sim, async move {
            let file = provider
                .open("d/data", OpenOptions::create_write())
                .await
                .expect("open");
            moonpool_buggify::record!("s", 5, [("d/data", 0..3 * SECTOR)]);
            file.write_at(0, &[1; 3 * SECTOR_BYTES])
                .await
                .expect("write");
            file.write_at(SECTOR, &[2; SECTOR_BYTES])
                .await
                .expect("write with no record");
            moonpool_buggify::record!("s", 5, [("d/data", 0..SECTOR)]);
            file.write_at(0, &[3; SECTOR_BYTES])
                .await
                .expect("write again");
            file.sync_all().await.expect("sync");
        });
        assert_eq!(view(&sim), RecordView::default());
        let fault = Hypothesis {
            damage: vec![("d/data".to_string(), 2 * SECTOR..3 * SECTOR)],
            ..Hypothesis::default()
        };
        let price = view_of(&sim, &fault);
        assert_eq!(price.damaged, damaged(&[("s", 5)]));
        corrupt(&sim, "d/data", 2);
        assert_eq!(view(&sim), price, "the fault costs what its price said");
    }

    /// Record 5 in two places over bytes already synced with no key,
    /// written again under the record, and synced too when `synced`.
    fn record_over_synced_bytes(synced: bool) -> SimWorld {
        let mut sim = world(10);
        let provider = sim.storage_provider(ip());
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let a = provider
                .open("d/a", OpenOptions::create_write())
                .await
                .expect("open");
            let b = provider
                .open("d/b", OpenOptions::create_write())
                .await
                .expect("open");
            a.write_at(0, &[0; 2 * SECTOR_BYTES]).await.expect("write");
            b.write_at(0, &[0; SECTOR_BYTES]).await.expect("write");
            a.sync_all().await.expect("sync");
            b.sync_all().await.expect("sync");
            moonpool_buggify::record!("s", 5, [("d/a", 0..2 * SECTOR), ("d/b", 0..SECTOR)]);
            a.write_at(0, &[1; 2 * SECTOR_BYTES]).await.expect("write");
            b.write_at(0, &[1; SECTOR_BYTES]).await.expect("write");
            if synced {
                a.sync_all().await.expect("sync");
                b.sync_all().await.expect("sync");
            }
        }));
        sim
    }

    /// A crash that damages `d/a`'s first sector.
    fn crash_on_first_sector() -> Hypothesis {
        Hypothesis {
            damage: vec![("d/a".to_string(), 0..SECTOR)],
            durable: true,
            crash: true,
            ..Hypothesis::default()
        }
    }

    #[test]
    fn a_crash_reads_a_record_that_is_not_durable_as_bytes_with_no_key() {
        // The record never reached the disk for good: after the crash its
        // bytes are the old ones, with no key, and their damage costs what
        // damage with no key costs (rule 2): here no durable key is left in
        // `d`, so every shard on the machine.
        let sim = record_over_synced_bytes(false);
        let seen = view_of(&sim, &crash_on_first_sector());
        assert!(seen.machine, "{seen:?}");
    }

    #[test]
    fn a_struck_write_keeps_its_keys_in_a_crash() {
        // The disk drops a write of record 9 over clean zeros, then the
        // machine loses power: the sector takes the write's keys durably,
        // with the damage, so it costs that record's shard, not every one.
        let mut sim = record_over_synced_bytes(false);
        let provider = sim.storage_provider(ip());
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            provider.create_dir_all("z").await.expect("mkdir");
            let options = OpenOptions::create_write();
            let file = provider.open("z/f", options).await.expect("open");
            file.write_at(0, &[0; SECTOR_BYTES]).await.expect("zeros");
            file.sync_all().await.expect("sync");
            moonpool_buggify::record!("s", 9, [("z/f", 0..SECTOR)]);
        }));
        let number = {
            let records = &sim.inner.read().storage.state.records;
            *records.declarations.keys().max().expect("record 9")
        };
        let fault = Hypothesis {
            rekey: Some(Rekey {
                path: "z/f".to_string(),
                bytes: 0..SECTOR,
                keys: vec![(0..SECTOR, key_of(number, 0))],
            }),
            durable: true,
            crash: true,
            ..Hypothesis::damage("z/f", 0..SECTOR)
        };
        let seen = view_of(&sim, &fault);
        assert!(!seen.machine && seen.whole.contains("s"), "{seen:?}");
    }

    #[test]
    fn a_crash_damages_a_durable_record_alone() {
        let sim = record_over_synced_bytes(true);
        let seen = view_of(&sim, &crash_on_first_sector());
        assert!(seen.whole.is_empty(), "{seen:?}");
        assert!(seen.damaged.contains(&(Arc::from("s"), 5)), "{seen:?}");
    }

    #[test]
    fn damage_past_the_end_of_a_file_costs_nothing() {
        let mut sim = world(8);
        write(&mut sim, "d/short", 0, 100, Some(5), true);
        // A mark on the whole last sector, as a torn crash leaves it.
        sim.inner
            .write()
            .storage
            .state
            .files
            .values_mut()
            .find(|file| file.path == "d/short")
            .expect("d/short")
            .image
            .mark_damaged(0..1);
        for durable in [false, true] {
            let seen = view_of(
                &sim,
                &Hypothesis {
                    damage: vec![("d/short".to_string(), 0..SECTOR)],
                    durable,
                    ..Hypothesis::default()
                },
            );
            assert_eq!(seen.damaged, damaged(&[("s", 5)]), "durable {durable}");
            assert!(seen.whole.is_empty() && !seen.machine, "durable {durable}");
        }
    }

    #[test]
    fn a_lost_directory_entry_costs_the_shards_its_file_held() {
        let mut sim = world(9);
        write(&mut sim, "d/data", 0, SECTOR_BYTES, Some(0), true);
        let provider = sim.storage_provider(ip());
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            provider.delete("d/data").await.expect("delete");
        }));
        let mut lost_keyed = std::collections::BTreeMap::new();
        lost_keyed.insert("d".to_string(), [Arc::from("s")].into_iter().collect());
        let seen = view_of(
            &sim,
            &Hypothesis {
                lost: vec!["d/data".to_string()],
                lost_keyed,
                ..Hypothesis::default()
            },
        );
        assert!(
            seen.whole.contains("s") && !seen.machine,
            "the lost file held only shard s: {seen:?}"
        );
    }

    #[test]
    fn a_crash_drops_the_declarations_that_wait_for_their_writes() {
        let mut book = super::RecordBook::default();
        let record = |id| moonpool_buggify::record::Record {
            shard: "s".into(),
            id,
            locations: vec![moonpool_buggify::record::Location::new("d/one", 0..SECTOR)],
            stands: moonpool_buggify::record::Stands::Itself,
            site: "test",
        };
        let other = IpAddr::V4(Ipv4Addr::new(10, 0, 1, 2));
        book.declare(Some(ip()), record(7));
        book.declare(Some(other), record(8));
        assert_eq!(book.keys_for_write(Some(ip()), "d/one", 0..SECTOR).len(), 1);
        assert!(
            book.keys_for_write(None, "d/one", 0..SECTOR).is_empty(),
            "another task's write"
        );
        book.crashed(ip());
        assert!(
            book.keys_for_write(Some(ip()), "d/one", 0..SECTOR)
                .is_empty(),
            "the next boot's write has no key"
        );
        assert_eq!(
            book.keys_for_write(Some(other), "d/one", 0..SECTOR).len(),
            1,
            "another process keeps its declaration"
        );
    }

    #[test]
    fn a_misdirected_write_past_the_end_still_moves_the_end_and_its_record_is_damaged() {
        let mut sim = world(3);
        let mut config = crate::StorageConfiguration::fast_local();
        config.misdirect_write_probability = 1.0;
        sim.set_storage_config(config);
        let provider = sim.storage_provider(ip());
        let size = crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let data = provider
                .open("d/data", OpenOptions::create_write())
                .await
                .expect("open");
            data.write_at(0, &[1; SECTOR_BYTES]).await.expect("write");
            // A write that grows the file: the one other offset it fits at
            // is 0, so it lands over the first sector.
            moonpool_buggify::record!("s", 1, [("d/data", SECTOR..2 * SECTOR)]);
            data.write_at(SECTOR, &[2; SECTOR_BYTES])
                .await
                .expect("write");
            data.sync_all().await.expect("sync");
            data.size().await.expect("size")
        }));
        assert_eq!(
            size,
            2 * SECTOR,
            "the code was told the write landed: the length moves"
        );
        let seen = view(&sim);
        assert_eq!(
            seen.damaged,
            damaged(&[("s", 1)]),
            "the record the write missed reads damaged"
        );
        assert!(
            seen.unreadable.contains("s"),
            "its only location is damaged: nothing of it reads"
        );
    }
}

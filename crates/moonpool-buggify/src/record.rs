//! Records: the code says which record of a shard the bytes of its next
//! write hold, so the simulator can damage one record on one machine and
//! the same record nowhere else.
//!
//! ```
//! use moonpool_buggify::record;
//!
//! // Slot 43 of the shard "journal/orders": its identity in the hint file
//! // and its data in the data file, written next.
//! record!("journal/orders", 43, [("j/0001.hint", 128..192), ("j/0001.data", 4096..8192)]);
//! // ... write_at(128, ..) on the hint file, write_at(4096, ..) on the data file ...
//! ```
//!
//! A **record** is one identifier of a shard (see [`shard!`](crate::shard!)):
//! a number that names the same thing on every member, such as a Paxos
//! slot or a page number. A record can live at several places of one store
//! (its **locations**), such as its identity and its data.
//!
//! [`record!`](crate::record!) is said just before the writes of those
//! bytes. The simulator keeps the declaration and puts its key on the bytes
//! of each location when the write that covers that location lands. Only
//! a write names bytes: the code never says when a record dies or moves.
//! The rules of the simulator:
//!
//! 1. **A key lives and dies with its bytes.** An overwrite, a truncate or
//!    a delete removes it. A rename moves it. A crash keeps the keys of the
//!    bytes that the disk keeps. A wipe removes all of them.
//! 2. **No key costs the shards of the directory.** Damage to bytes with
//!    no key counts against the whole copy of each shard that has a key in
//!    the same directory, or of every shard on the machine when the
//!    directory has no key at all. A key that the code forgets is safe.
//!    In a directory whose keys are all abandoned (rule 6), it counts
//!    against the shards of those keys.
//! 3. **A record is all its locations.** A record is damaged when one of
//!    its locations is damaged, or when one of them did not land while
//!    another did. A second damaged location of the same declaration costs
//!    the whole copy, also for an old declaration that is still on the disk.
//! 4. **The last complete declaration is the copy.** In one directory, the
//!    last declaration of an identifier whose locations all landed is the
//!    copy of that identifier.
//! 5. **Each identifier follows the rule of its shard.** A member loses an
//!    identifier when it loses its whole copy or when its copy of that
//!    identifier is damaged; the rule of the shard ([`Keep`](crate::shard::Keep))
//!    holds for each identifier. A member that never received the
//!    identifier counts as kept. An unreadable sector costs every key in
//!    its I/O block.
//!
//! A record can hold other records of its shard ([`Stands`]): a snapshot is
//! the machine's copy of each slot that the code folded into it and deleted.
//! While it is damaged, the machine holds none of them (rule 5 holds for each
//! one).
//!
//! A store whose shard is empty holds no record, and still holds a copy:
//! [`claim`] says that a file belongs to the machine's copy of a shard.
//! While the disk holds that file, the copy is there; a wipe or a delete
//! of the file ends it. A crash that takes the last claimed file, with no
//! record left, costs the copy. A machine that a wipe emptied holds no copy until
//! a record lands on it or its code claims a file again, so a copy that
//! the code lists on a machine where it never runs again stays lost.
//!
//! [`unit()`] says that the next writes, in more than one file, are one batch:
//! the code reads the parts together after a cut. [`grow`] says that the next
//! write makes room for such a batch with zeros.
//!
//! [`give_up`] says that the code drops the store of a directory for good,
//! before it deletes the first file: the files left there hold no copy, also
//! when a crash cuts the deletion.
//!
//! A store that is one copy of several shards, and names none of them,
//! declares its records with no shard (an empty name): such a record
//! counts for each shard that a file of its directory is claimed for
//! ([`claim`], [`claim_family`]), on that machine.
//!
//! The writes that follow the declaration land its locations, in one write
//! or in several. A write that fails changes nothing, and the code can make
//! it again with no new declaration. A write that lands gives its bytes to
//! the newest declaration of them, and overtakes an older one that no write
//! landed there yet. A declaration can also name a location that the code
//! keeps and does not write again ([`Location::kept`]): a hole there is damage. Like
//! [`shard!`](crate::shard!), a declaration is **inert** outside a
//! simulation: no sink is installed, the arguments are not evaluated, and
//! nothing is recorded.

use std::cell::RefCell;
use std::ops::Range;
use std::path::Path;

/// One place where a record lives: a byte range of one file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Location {
    /// The file's path, as the code opens it.
    pub path: String,
    /// The bytes of the record in that file.
    pub bytes: Range<u64>,
    /// The code keeps what the disk holds there ([`Location::kept`]).
    pub kept: bool,
}

impl Location {
    /// The bytes `bytes` of the file at `path`.
    pub fn new(path: impl AsRef<Path>, bytes: Range<u64>) -> Self {
        Self {
            path: path.as_ref().to_string_lossy().into_owned(),
            bytes,
            kept: false,
        }
    }

    /// The bytes `bytes` of the file at `path`, which the code keeps as the
    /// disk holds them and does not write again: it writes the record at its
    /// other locations. A journal says it of an entry when it writes only
    /// the hint of that entry again.
    ///
    /// The code holds the record from this declaration on, and the simulator
    /// waits for no write: a crash before the writes of the other locations
    /// does not abandon it. Bytes there that never landed are a hole: the
    /// record is damaged, by an act of the code, until the code writes it
    /// again. When a declaration of another record still waits for a write of
    /// these bytes, a write that lands here is the one of that record. When
    /// nothing of the record is left there (a crash lost its only sector, and
    /// a journal still knows it from its hint), all of it is a hole, except
    /// the bytes of other records. What a crash tore, but the file still
    /// holds as the code wrote it, is no hole.
    ///
    /// Keep only what an earlier `record!` of the same record named: the
    /// simulator knows no other bytes, and counts them as a hole. A file that
    /// is not there holds no location, and its lost name has its own price.
    pub fn kept(path: impl AsRef<Path>, bytes: Range<u64>) -> Self {
        Self {
            kept: true,
            ..Self::new(path, bytes)
        }
    }
}

/// One `record!` call, as the sink receives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The shard the record belongs to, as `shard!` names it. Empty: the
    /// record belongs to each shard claimed in its store's directory.
    pub shard: String,
    /// The identifier of the record in its shard: the same on every member.
    pub id: u64,
    /// Where the record lives.
    pub locations: Vec<Location>,
    /// The other records of the shard that this one holds too.
    pub stands: Stands,
    /// The call site, `file:line`.
    pub site: &'static str,
}

/// The other records of its shard that a record holds too: a snapshot
/// stands for each slot that the code folded into it and then deleted.
/// While such a record is damaged, the machine holds none of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Stands {
    /// The record holds itself only.
    #[default]
    Itself,
    /// The record also holds each record whose identifier is in the range. A
    /// copy of one of them that the machine has beside it does not count: the
    /// code gave it up for this record. This is also so for a copy written
    /// later, so do not write a record of the range again.
    For(Range<u64>),
    /// The code writes the record again as it is. A repair in place names the
    /// bytes that it keeps ([`Location::kept`]) and holds what the copy there
    /// holds, also when a crash cut it. Any other one (a merge) holds what the
    /// last copy written whole in the same store holds.
    AsBefore,
}

/// The simulator's side of the records, installed per thread for a run.
pub trait Sink {
    /// A `record!` call ran.
    fn declare(&self, record: Record);

    /// A [`claim`] call ran: the file at `path` belongs to the caller's
    /// copy of `shard`.
    fn claim(&self, shard: &str, path: &str) {
        let _ = (shard, path);
    }

    /// A [`claim_family`] call ran: the file at `path` belongs to the
    /// caller's copy of every shard whose name starts with `prefix`.
    fn claim_family(&self, prefix: &str, path: &str) {
        let _ = (prefix, path);
    }

    /// A [`unit()`] call ran: the caller writes `locations` next, and they
    /// count together.
    fn unit(&self, locations: &[Location]) {
        let _ = locations;
    }

    /// A [`grow`] call ran: the caller writes zeros at `zeros` next, and
    /// garbage there costs its copy together with damage at `beside`.
    fn grow(&self, zeros: &Location, beside: &Location) {
        let _ = (zeros, beside);
    }

    /// A [`withdraw`] call ran: the caller wrote no record in `locations`.
    fn withdraw(&self, locations: &[Location]) {
        let _ = locations;
    }

    /// A [`give_up`] call ran: no file in `directory` holds a copy of a
    /// shard on the caller's machine any more.
    fn give_up(&self, directory: &str) {
        let _ = directory;
    }
}

thread_local! {
    static SINK: RefCell<Option<Box<dyn Sink>>> = RefCell::new(None);
}

/// Install the simulator's sink on this thread.
pub fn set_sink(sink: Box<dyn Sink>) {
    SINK.with(|slot| *slot.borrow_mut() = Some(sink));
}

/// Remove the sink: every declaration is inert again.
pub fn clear_sink() {
    SINK.with(|slot| *slot.borrow_mut() = None);
}

/// Whether a sink is installed: [`record!`](crate::record!) evaluates its
/// arguments only then.
#[must_use]
pub fn is_active() -> bool {
    SINK.with(|slot| slot.borrow().is_some())
}

impl<P: AsRef<Path>> From<(P, Range<u64>)> for Location {
    fn from((path, bytes): (P, Range<u64>)) -> Self {
        Self::new(path, bytes)
    }
}

/// The locations of a `record!` call.
pub fn locations(locations: impl IntoIterator<Item: Into<Location>>) -> Vec<Location> {
    locations.into_iter().map(Into::into).collect()
}

/// Send one declaration to the sink. Use [`record!`](crate::record!), which
/// names the site and skips the call outside a simulation.
pub fn declare_at(record: Record) {
    SINK.with(|slot| {
        if let Some(sink) = slot.borrow().as_ref() {
            sink.declare(record);
        }
    });
}

/// The file at `path` belongs to this machine's copy of `shard`: while the
/// disk holds it, the copy is there, even with no record in it. Say it
/// once the file is on the disk (a store created, or opened). One file may
/// belong to the copies of several shards (a store that two shards count):
/// claim it once for each. Inert outside a simulation.
pub fn claim(shard: &str, path: impl AsRef<Path>) {
    SINK.with(|slot| {
        if let Some(sink) = slot.borrow().as_ref() {
            sink.claim(shard, &path.as_ref().to_string_lossy());
        }
    });
}

/// The file at `path` belongs to this machine's copy of every shard whose
/// name starts with `prefix`, also of a shard declared later: a store that
/// counts for shards whose names it cannot know (one per caller, one per
/// call) claims their common prefix once. A claim counts for a shard only
/// on a machine that the shard names. Say it once the file is on the disk,
/// as [`claim`]. Inert outside a simulation.
pub fn claim_family(prefix: &str, path: impl AsRef<Path>) {
    SINK.with(|slot| {
        if let Some(sink) = slot.borrow().as_ref() {
            sink.claim_family(prefix, &path.as_ref().to_string_lossy());
        }
    });
}

/// The next writes of `locations` are one unit, in the files of one store:
/// after a cut, the code reads the parts together to decide whether the unit
/// was acknowledged. Say it just before the first of these writes, once for
/// each batch that a store writes in more than one file.
///
/// A unit is not a record: damage in it has the price it has without this
/// call while each part is whole, or has nothing there. It says what a tear
/// costs. When the end of a boot, a failed write or a dropped future leaves a
/// part torn, wrong bytes in the other file, from the start of the unit
/// there, look like a second fault in an acknowledged batch, and even a store
/// that repairs nothing refuses to open. The simulator prices that damage
/// until a later record fences the unit: one that is durable and whole in a
/// newer file of the directory. The files also stay linked: damage in both
/// costs the copy.
///
/// A later boot that read one part whole, and writes the others again, says
/// the unit again with that part as a [`Location::kept`]: bytes there that
/// never landed are no hole then, as they are in a record. Without it, the
/// part counts as torn while some of its bytes never landed, also bytes that
/// the code never reads (a padding).
///
/// Sync a part before you write another one, when bytes of the unit are there
/// already: a repair of a torn part, or a write over a durable one. The
/// simulator does not price a crash that strikes both parts then, and the copy
/// can be lost with no fault that pays for it.
///
/// Inert outside a simulation, where the locations are not evaluated.
pub fn unit<L: Into<Location>, const N: usize>(locations: impl FnOnce() -> [L; N]) {
    SINK.with(|slot| {
        if let Some(sink) = slot.borrow().as_ref() {
            sink.unit(&self::locations(locations()));
        }
    });
}

/// The next write puts zeros at `zeros`, past the end of a file, to hold a
/// later [`unit()`]. A crash or a failed write can leave garbage there, and the
/// code reads that, beside wrong bytes at `beside` in another file of the
/// store, as a second fault in an acknowledged unit: even a store that repairs
/// nothing refuses to open. Say it just before the write.
///
/// Only garbage has a price. A growth that is not there, or there in part,
/// says that no unit was written. The price ends as the one of a unit does,
/// and when the code declares a unit that covers `beside`. The two files stay
/// linked, as the files of a unit.
///
/// Inert outside a simulation, where the locations are not evaluated.
pub fn grow<P: AsRef<Path>>(locations: impl FnOnce() -> [(P, Range<u64>); 2]) {
    SINK.with(|slot| {
        if let Some(sink) = slot.borrow().as_ref() {
            let [zeros, beside] = locations();
            sink.grow(&zeros.into(), &beside.into());
        }
    });
}

/// The code gives up the records that it began to write in `locations`: it
/// answers that they are not written, and it takes the bytes away next. Say it
/// before the first of these cuts, with bytes that hold no other record.
///
/// A disk that is full stops a batch in the middle. Its declarations still
/// wait for the writes that never came, and a later write to the same place
/// (the zeros that make room for the next batch) would finish them. The
/// simulator then takes such a record for the copy, and its older copy, which
/// the code still reads, for one that the code replaced. The same is so for a
/// record of the batch that was whole already. From this call on the
/// declarations there are those of a write that never finished, as after a
/// crash: the older copy is the copy.
///
/// Inert outside a simulation, where the locations are not evaluated.
pub fn withdraw<L: Into<Location>, const N: usize>(locations: impl FnOnce() -> [L; N]) {
    SINK.with(|slot| {
        if let Some(sink) = slot.borrow().as_ref() {
            sink.withdraw(&self::locations(locations()));
        }
    });
}

/// The code of this machine gives up the store in `directory`: from now on
/// no file there holds a copy of a shard. Say it before the first delete.
///
/// A store is deleted file by file, and a crash can cut that in half. The
/// damage that made the code drop the store can go with the first file, and
/// what is left then looks like a whole copy with no damage. After this call
/// the machine's copy counts as lost whatever is left, until the code puts a
/// store there again: the next [`claim`], [`claim_family`] or
/// [`record!`](crate::record!) of a file in `directory` ends it, and so does
/// the rename of a file with a record into it from another directory. Damage
/// in the files left in `directory` that names no shard costs no other store
/// of the machine, until the code uses the file again, and neither does such
/// a file whose name a crash took before the call. Inert outside a
/// simulation.
pub fn give_up(directory: impl AsRef<Path>) {
    SINK.with(|slot| {
        if let Some(sink) = slot.borrow().as_ref() {
            sink.give_up(&directory.as_ref().to_string_lossy());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    struct Recording(Rc<RefCell<Vec<Record>>>);

    impl Sink for Recording {
        fn declare(&self, record: Record) {
            self.0.borrow_mut().push(record);
        }
    }

    #[test]
    fn without_a_sink_the_arguments_are_not_evaluated() {
        clear_sink();
        let evaluated = std::cell::Cell::new(false);
        let id = || {
            evaluated.set(true);
            7
        };
        crate::record!("idle", id(), [("a", 0..4)]);
        unit(|| [("a", 0..id())]);
        assert!(!evaluated.get());
    }

    #[test]
    fn a_sink_receives_the_record_and_its_locations() {
        let seen = Rc::new(RefCell::new(Vec::new()));
        set_sink(Box::new(Recording(Rc::clone(&seen))));
        crate::record!("s", 43, [("j/1.hint", 128..192), ("j/1.data", 4096..8192)]);
        let dynamic = vec![(std::path::PathBuf::from("j/2.data"), 0..512)];
        crate::record!(String::from("s"), 44, dynamic,);
        crate::record!("s", 45, [("j/3", 0..4)], stands = Stands::For(10..20));
        clear_sink();
        let seen = seen.borrow();
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0].shard, "s");
        assert_eq!(seen[0].id, 43);
        assert_eq!(
            seen[0].locations,
            [
                Location::new("j/1.hint", 128..192),
                Location::new("j/1.data", 4096..8192)
            ]
        );
        assert_eq!(seen[1].locations, [Location::new("j/2.data", 0..512)]);
        assert_eq!(seen[0].stands, Stands::Itself);
        assert_eq!(seen[2].stands, Stands::For(10..20));
        assert!(seen[0].site.contains("record.rs"));
    }
}

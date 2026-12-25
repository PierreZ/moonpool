//! The journal's records: which bytes hold which position, said to the
//! simulator with [`moonpool_buggify::record!`] just before the write.
//!
//! A journal that names its shard ([`JournalConfig::shard`](crate::JournalConfig::shard))
//! declares each key it writes as a record of that shard, with
//! [`Key::record_id`] as the record's identifier (a position itself, or a
//! hash of a byte key): its hint record and, for a long key, its key in the
//! batch's key area in the hint file, and its entry in the data file.
//! Damage to one entry then costs that key on that machine, not the whole
//! copy. Everything else the
//! journal of a named shard writes (file headers, the meta file, the zeros
//! of a grow, clear records) has no key, and damage there costs the whole
//! copy.
//!
//! The padding of a batch (the rest of its last hint block and of its
//! last data block) belongs to the last write when that write is a put,
//! and the padding of its key area to the last write with a long key, when
//! that write is a put.
//! A rewrite of hint blocks (the open's rebuilt tail, a scrub repair)
//! declares each record again, hint record and entry: the simulator
//! gives the new declaration the bytes that the commit's declaration
//! keys in its entry (with its padding), so the record reads whole in
//! its new declaration. The old hint record is overwritten and the old
//! declaration is gone by the journal's own act, not damaged.
//! A live record with a damaged entry is declared again too: the journal
//! still reads its key there, damaged, until the caller writes it again,
//! and the simulator must count that damage. The entry may be damaged only
//! because a crash cut its commit, beside a fault on the empty hint block:
//! the declaration says that the entry is kept
//! ([`Location::kept`](moonpool_buggify::record::Location::kept)), so what
//! never landed of it counts as damage. The open says it before it writes the
//! fence that seals the batch, because every later open holds the record.
//! A rewrite declares only the records that are still live there: the
//! simulator takes the last declaration of a key as its copy, so a
//! dead hint declared again would hide the live copy (in a later pair,
//! after a merge) from the price of a fault. A dead record's rewritten
//! hint has no key, and damage to it costs the whole copy.
//!
//! A journal that names no shard but claims copies declares each put's
//! entry alone, as a record with no shard ([`declare_entries`]), and each
//! twin it reads either copy of as one record with no shard: the meta
//! file's two copies (`meta::declare`) and the two copies of a file pair's
//! header (`pair::declare_header`). A store that repairs nothing reads
//! around damage with no key, so only such a record tells the simulator
//! that damage on both copies loses the store. The open that seals a batch
//! with a damaged entry declares that entry again, as kept, before the fence,
//! like the journal of a named shard: no later open drops it.
//!
//! Both kinds of journal say each batch, tombstones included, as one unit
//! of writes in the two files (`moonpool_buggify::record::unit`): an open
//! that reads a torn last batch cannot tell damage beside it from a second
//! fault in an acknowledged one. The open says the last batch again when it
//! writes the hints back, with the entries as bytes that it keeps. They also
//! say each growth of a file
//! ([`declare_growth`]), because a crash can leave garbage in place of the
//! zeros.
//!
//! Outside a simulation, and when the journal names no shard and claims
//! nothing, nothing is declared and the arguments are not evaluated.

use std::ops::Range;

use moonpool_buggify::record::{Location, Stands};

use crate::format::{ENTRY_HEADER_U64, Kind};
use crate::key::Key;
use crate::recover::Resolved;

/// Declare the entry of each of `puts` in `data` as a record with no shard
/// (an empty name, see `moonpool_buggify::record`): the journal names no
/// shard and is one copy of each shard it claims, so the record counts for
/// each of them. Only the entry: the open rebuilds a damaged hint record
/// from its entry, so damage there alone leaves the put readable, as it
/// leaves bytes that hold no record. A damaged entry does not read.
/// `kept` says that the entries stay as they are, and are not written next.
pub(crate) fn declare_entries(data: &str, puts: &[Put], kept: bool) {
    for put in puts {
        let entry = Location {
            kept,
            ..Location::new(data, put.entry.clone())
        };
        moonpool_buggify::record!("", put.id, [entry], stands = put.stands.clone());
    }
}

/// Declare the zeros written next at `zeros`, past the end of one file of the
/// pair at the paths `(data, hint)`: of the hint file with `in_hint`, or
/// else of the data file. The `next` batch starts at `(data, hint)`, and the
/// hint file is `hint_len` bytes long.
///
/// An open looks for a last batch whose hints were written: any damage in the
/// hint file past the last batch, beside a next entry header that is not
/// zeros. Garbage from a growth can be the one or the other. No open reads
/// zeros of the data file that start past the next header.
pub(crate) fn declare_growth(
    (data, hint): &(String, String),
    next: (u64, u64),
    hint_len: u64,
    zeros: Range<u64>,
    in_hint: bool,
) {
    let header = next.0..next.0 + ENTRY_HEADER_U64;
    if in_hint {
        moonpool_buggify::record::grow(|| [(hint, zeros), (data, header)]);
    } else if zeros.start == next.0 {
        moonpool_buggify::record::grow(|| [(data, header), (hint, next.1..hint_len)]);
    }
}

/// Where one put of a batch lives: its hint record, its key in the key
/// area (a long key), its entry.
pub(crate) struct Put {
    pub id: u64,
    pub stands: Stands,
    pub hint_at: u64,
    pub key_area: Option<Range<u64>>,
    pub entry: Range<u64>,
}

/// Declare `puts`, the puts of one batch in write order, whose hint region
/// ends at `hint_end` (its hint blocks end at `slots_end`) and whose
/// entries end at `data_end` (`None`: the entries are kept as they are, not
/// written again, with the padding the commit declared). `last` is whether the batch's last write is
/// the last put; `last_long` whether its last write with a long key is the
/// last put with one. Each put gets its hint record, its key and its
/// entry, and the paddings that follow them when it owns them.
pub(crate) fn declare_puts(
    shard: &str,
    (hint, data): (&str, &str),
    puts: &[Put],
    (slots_end, hint_end, data_end): (u64, u64, Option<u64>),
    (last, last_long): (bool, bool),
) {
    let final_put = puts.len().checked_sub(1);
    let final_long = puts.iter().rposition(|put| put.key_area.is_some());
    for (index, put) in puts.iter().enumerate() {
        let owns_tail = last && Some(index) == final_put;
        let hint_stop = if owns_tail {
            slots_end
        } else {
            put.hint_at + crate::format::RECORD_U64
        };
        let entry = match data_end {
            Some(end) if owns_tail => put.entry.start..end,
            _ => put.entry.clone(),
        };
        let mut locations = vec![Location::new(hint, put.hint_at..hint_stop)];
        if let Some(area) = &put.key_area {
            let stop = if last_long && Some(index) == final_long {
                hint_end
            } else {
                area.end
            };
            locations.push(Location::new(hint, area.start..stop));
        }
        locations.push(if data_end.is_some() {
            Location::new(data, entry)
        } else {
            Location::kept(data, entry)
        });
        moonpool_buggify::record!(shard, put.id, locations, stands = put.stands.clone());
    }
}

/// The puts among `writes` that `chosen` picks, as they lie on the disk.
pub(crate) fn puts_of<K: Key>(writes: &[Resolved], chosen: impl Fn(&Resolved) -> bool) -> Vec<Put> {
    writes
        .iter()
        .filter(|write| write.ident.kind == Kind::Put && chosen(write))
        .filter_map(|write| {
            Some(Put {
                id: K::from_bytes(&write.key)?.record_id(),
                stands: Stands::AsBefore,
                hint_at: write.hint_at,
                key_area: write.key_area(),
                entry: write.offset..write.offset + write.ident.footprint(),
            })
        })
        .collect()
}

/// Declare the records of `writes`, all the writes of one batch, whose
/// hint region (hint blocks ending at `slots_end`, key area ending at
/// `end`) is written again in `path`, while the entries stay in `data`.
/// `declared` picks the writes whose bytes the rewrite holds and that are
/// the copy of their key the journal reads: each gets its hint record, its
/// key and its entry, and the paddings it owns. A write with a damaged
/// entry is declared too: the journal still holds its key, damaged, and the
/// rewrite holds its hint record, so the new declaration carries the damage
/// that the journal reports, also where a part of the entry never landed.
/// The entries are kept, not written again, with the padding that the commit
/// declared.
pub(crate) fn declare_rewrite<K: Key>(
    shard: &str,
    (path, data): (&str, &str),
    writes: &[Resolved],
    (slots_end, end): (u64, u64),
    declared: impl Fn(&Resolved) -> bool,
) {
    if !moonpool_buggify::record::is_active() {
        return;
    }
    let chosen = |write: &Resolved| write.ident.kind == Kind::Put && declared(write);
    let puts = puts_of::<K>(writes, chosen);
    // The last write and the last long key own their paddings only when
    // they are among the puts declared.
    let last = writes.last().is_some_and(chosen);
    let last_long = writes
        .iter()
        .rfind(|write| write.key_at.is_some())
        .is_some_and(chosen);
    declare_puts(
        shard,
        (path, data),
        &puts,
        (slots_end, end, None),
        (last, last_long),
    );
}

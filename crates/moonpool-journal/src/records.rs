//! The journal's records: which bytes hold which position, said to the
//! simulator with [`moonpool_buggify::record!`] just before the write.
//!
//! A journal that names its shard ([`JournalConfig::shard`](crate::JournalConfig::shard))
//! declares each position it writes as a record of that shard, with the
//! position as the record's identifier: its hint record in the hint file
//! and its entry in the data file. Damage to one entry then costs that
//! position on that machine, not the whole copy. Everything else the
//! journal writes (file headers, the meta file, the zeros of a grow, clear
//! records) has no key, and damage there costs the whole copy.
//!
//! The padding of a batch (the rest of its last hint block and of its
//! last data block) belongs to the last write when that write is a put.
//! A rewrite of hint blocks (the open's rebuilt tail, a scrub repair)
//! declares each record again, hint record and entry: the simulator
//! gives the new declaration the bytes that the commit's declaration
//! keys in its entry (with its padding), so the record reads whole in
//! its new declaration. The old hint record is overwritten and the old
//! declaration is gone by the journal's own act, not damaged.
//! A rewrite declares only the records that are still live there: the
//! simulator takes the last declaration of a position as its copy, so a
//! dead hint declared again would hide the live copy (in a later pair,
//! after a merge) from the price of a fault. A dead record's rewritten
//! hint has no key, and damage to it costs the whole copy.
//!
//! Outside a simulation, and when the journal names no shard, nothing is
//! declared and the arguments are not evaluated.

use std::ops::Range;

use crate::format::{Kind, RECORD_U64, entry_footprint};
use crate::recover::Resolved;

/// Declare `position` of `shard` at `locations`, written next.
pub(crate) fn declare(shard: &str, position: u64, locations: &[(&str, Range<u64>)]) {
    moonpool_buggify::record!(
        shard,
        position,
        locations.iter().map(|(path, bytes)| (*path, bytes.clone()))
    );
}

/// Declare the records of `writes`, whose hint records are written next
/// to `path` as hint blocks that end at `end` and whose entries stay in
/// `data`: each live put's hint record (the last one with the rest of the
/// blocks when it is the last write) and its entry. `live` says whether a
/// write is the copy of its position the journal reads.
pub(crate) fn declare_rewrite(
    shard: &str,
    (path, data): (&str, &str),
    writes: &[Resolved],
    end: u64,
    live: impl Fn(&Resolved) -> bool,
) {
    if !moonpool_buggify::record::is_active() {
        return;
    }
    let last = writes.len().saturating_sub(1);
    for (index, write) in writes.iter().enumerate() {
        // A damaged write keeps the hint record it had: nothing new holds
        // it.
        if write.ident.kind != Kind::Put || write.damaged || !live(write) {
            continue;
        }
        let stop = if index == last {
            end
        } else {
            write.hint_at + RECORD_U64
        };
        let entry = write.offset..write.offset + entry_footprint(write.ident.len);
        declare(
            shard,
            write.ident.position,
            &[(path, write.hint_at..stop), (data, entry)],
        );
    }
}

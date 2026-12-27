//! The keydir: what each key holds, in memory.
//!
//! Bitcask's `bitcask_nifs` keydir, sorted, with one entry for each key only
//! where one is needed. A key whose entry lies in a closed stretch is in an
//! [`Extent`](crate::extents::Extent): memory says that it is live and in
//! which stretch, and the disk says the rest. These keys keep an entry of
//! their own, a [`Located`]:
//!
//! - those of the stretch that is not closed yet;
//! - those whose entry is known damaged: a repair needs the identity;
//! - a key put more than once in one stretch: its extent could not say which
//!   write is the live one;
//! - keys that do not follow each other (byte keys).
//!
//! A key is in one of the two, never in both.
//!
//! A batch changes the keydir in two steps. First every range that it writes
//! or clears leaves the extents ([`Keydir::cover`]), then each write is
//! applied to the exact entries. A stretch closes only after the whole batch
//! ([`Keydir::close`]), so no batch cuts an extent that it made itself.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::ops::{Bound, RangeInclusive};

use super::State;
use moonpool_assertions::reachable;

use crate::batch::holds_nothing;
use crate::extents::{Extent, Extents, StretchId};
use crate::format::{ByteRange, Id, Ident, Kind, RECORD_U64};
use crate::key::Key;
use crate::recover::Resolved;
use crate::runs::Want;
use crate::stretch::Named;
use crate::{OpenError, ReadError};

/// Where one write lives. Its key is the keydir's: not kept twice.
#[derive(Clone, Copy, Debug)]
pub(super) struct Located {
    pub file: u64,
    pub ident: Ident,
    pub offset: u64,
    pub entry_crc: u32,
    /// Where its hint record is: `None` for a write after a lost one that
    /// only its entry names.
    pub hint_at: Option<NonZeroU64>,
    /// Where its key is in the key area, for a long key.
    pub key_at: Option<u64>,
    pub damaged: bool,
}

impl Located {
    /// Whether this is where `write`, read from pair `file`, lives.
    fn holds(&self, file: u64, write: &Resolved) -> bool {
        self.file == file && self.ident == write.ident && self.offset == write.offset
    }

    /// The bytes that belong to this write alone: its entry, its hint
    /// record, and its key when that one is in the key area. The padding of
    /// its batch is not in it.
    pub(super) fn bytes(&self) -> u64 {
        let key = if self.ident.long_key() {
            u64::from(self.ident.key_len)
        } else {
            0
        };
        self.ident.footprint() + RECORD_U64 + key
    }

    /// The entry this write expects in its data file.
    pub(super) fn want(&self) -> Want {
        Want {
            offset: self.offset,
            ident: self.ident,
            entry_crc: self.entry_crc,
        }
    }

    /// The write `named` that an expand of pair `file` gave back.
    pub(super) fn from_named(file: u64, named: &Named) -> Self {
        Self {
            file,
            ident: named.want.ident,
            offset: named.want.offset,
            entry_crc: named.want.entry_crc,
            hint_at: named.hint_at.and_then(NonZeroU64::new),
            key_at: None,
            damaged: false,
        }
    }

    /// What a read of `key` answers when the bytes here are damaged.
    pub(super) fn damage<K: Key>(&self, key: K) -> ReadError<K> {
        ReadError::Damaged {
            key,
            id: self.ident.id,
            stamp: self.ident.stamp,
        }
    }

    /// What the key here holds.
    fn state(&self) -> State {
        if self.damaged {
            State::Corrupt {
                id: self.ident.id,
                stamp: self.ident.stamp,
            }
        } else {
            State::Live
        }
    }
}

impl From<(u64, &Resolved)> for Located {
    fn from((file, write): (u64, &Resolved)) -> Self {
        Self {
            file,
            ident: write.ident,
            offset: write.offset,
            entry_crc: write.entry_crc,
            hint_at: NonZeroU64::new(write.hint_at),
            key_at: write.key_at,
            damaged: write.damaged,
        }
    }
}

/// The puts that an expanded stretch names, by key.
pub(super) type Entries<K> = BTreeMap<K, Located>;

/// The puts `named` of pair `file`, each under its key: one stretch puts each
/// key of an extent once, so one place for each is enough.
///
/// After a lost write, a copy of an entry in a wrong place can come beside the
/// write itself. What a hint record names goes first, then an entry that is
/// whole: two whole entries of one write hold the same bytes.
pub(super) fn entries_of<'a, K: Key>(
    file: u64,
    named: impl IntoIterator<Item = (K, &'a Named)>,
) -> Entries<K> {
    let rank = |named: &Named| (named.hint_at.is_some(), named.whole);
    let mut best: BTreeMap<K, &Named> = BTreeMap::new();
    for (key, named) in named {
        let known = best.entry(key).or_insert(named);
        if rank(named) > rank(known) {
            *known = named;
        }
    }
    let located = |(key, named)| (key, Located::from_named(file, named));
    best.into_iter().map(located).collect()
}

/// The key of `named`, when it is a put.
pub(super) fn key_of<K: Key>(named: &Named) -> Option<K> {
    if named.want.ident.kind != Kind::Put {
        return None;
    }
    K::from_bytes(&named.key)
}

/// The keys of a tombstone's bounds, in the key type.
pub(super) type KeyRange<K> = (Bound<K>, Bound<K>);

/// The bounds `range` holds as keys, if the key type reads both.
pub(super) fn decode_range<K: Key>(range: ByteRange<'_>) -> Option<KeyRange<K>> {
    let decode = |bound: Bound<&[u8]>| match bound {
        Bound::Included(bytes) => K::from_bytes(bytes).map(Bound::Included),
        Bound::Excluded(bytes) => K::from_bytes(bytes).map(Bound::Excluded),
        Bound::Unbounded => Some(Bound::Unbounded),
    };
    Some((decode(range.0)?, decode(range.1)?))
}

/// The ranges that some writes take, each once: no two of them touch.
pub(super) fn joined<K: Key>(mut ranges: Vec<RangeInclusive<K>>) -> Vec<RangeInclusive<K>> {
    ranges.sort_by(|a, b| a.start().cmp(b.start()));
    let mut out: Vec<RangeInclusive<K>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match out.last_mut() {
            Some(last)
                if range.start() <= last.end()
                    || last.end().after(1).as_ref() == Some(range.start()) =>
            {
                let end = last.end().max(range.end()).clone();
                *last = last.start().clone()..=end;
            }
            _ => out.push(range),
        }
    }
    out
}

/// Where the keydir finds a key.
#[derive(Clone, Copy, Debug)]
pub(super) enum Spot {
    /// Memory holds its place.
    Exact(Located),
    /// In this closed stretch: an expand gives its place.
    In(StretchId),
}

/// The bytes of the keys whose stretch a batch cuts: it read them before it
/// wrote.
pub(super) type Sizes<K> = BTreeMap<K, u64>;

/// The keydir: what each key holds, how many keys point into each pair, and
/// the bytes of all live writes.
pub(super) struct Keydir<K> {
    slots: BTreeMap<K, Located>,
    extents: Extents<K>,
    /// How many live keys each pair holds.
    refs: BTreeMap<u64, usize>,
    /// The keys of `slots` whose entry is known damaged.
    damaged: BTreeSet<K>,
    /// The sum of [`Located::bytes`] over the live writes.
    live_bytes: u64,
    /// The keys put in each stretch that is not in extents yet, with the
    /// place of the hint record: `None` for a key put more than once.
    fresh: BTreeMap<StretchId, BTreeMap<K, Option<NonZeroU64>>>,
    /// Whether closed stretches become extents.
    sparse: bool,
    /// The first key of each extent whose bytes are a guess, by stretch, until
    /// an expand finds all its keys.
    guessed: BTreeMap<StretchId, BTreeSet<K>>,
}

impl<K: Key> Keydir<K> {
    /// An empty keydir. With `exact`, each key keeps its place in memory.
    pub(super) fn new(exact: bool) -> Self {
        Self {
            slots: BTreeMap::new(),
            extents: Extents::default(),
            refs: BTreeMap::new(),
            damaged: BTreeSet::new(),
            live_bytes: 0,
            fresh: BTreeMap::new(),
            sparse: !exact && K::follows(),
            guessed: BTreeMap::new(),
        }
    }

    /// Whether closed stretches become extents.
    pub(super) fn is_sparse(&self) -> bool {
        self.sparse
    }

    /// How many keys hold something.
    pub(super) fn len(&self) -> usize {
        self.refs.values().sum()
    }

    pub(super) fn live_bytes(&self) -> u64 {
        self.live_bytes
    }

    /// How many live keys pair `number` holds.
    pub(super) fn live_in(&self, number: u64) -> usize {
        self.refs.get(&number).copied().unwrap_or(0)
    }

    /// The oldest pair that holds a live key.
    pub(super) fn oldest_pair(&self) -> Option<u64> {
        self.refs.keys().next().copied()
    }

    pub(super) fn spot(&self, key: &K) -> Option<Spot> {
        if let Some(at) = self.slots.get(key) {
            return Some(Spot::Exact(*at));
        }
        let (_, extent) = self.extents.holding(key)?;
        Some(Spot::In(extent.stretch))
    }

    pub(super) fn state(&self, key: &K) -> State {
        match self.spot(key) {
            None => State::Empty,
            Some(Spot::Exact(at)) => at.state(),
            Some(Spot::In(_)) => State::Live,
        }
    }

    /// Every key that holds something, in order.
    pub(super) fn states(&self) -> impl Iterator<Item = (K, State)> + '_ {
        let mut exact = self.slots.iter().peekable();
        let mut runs = self
            .extents
            .iter()
            .flat_map(|(first, extent)| Extents::keys_of(first, extent))
            .peekable();
        std::iter::from_fn(move || {
            let run_first = match (exact.peek(), runs.peek()) {
                (Some((key, _)), Some(run)) => run < *key,
                (exact, _) => exact.is_none(),
            };
            if run_first {
                return runs.next().map(|key| (key, State::Live));
            }
            exact.next().map(|(key, at)| (key.clone(), at.state()))
        })
    }

    /// The first key at or after `from` (after it, when excluded) that holds
    /// something, where, and about how many bytes its entry takes: the mean of
    /// its extent.
    pub(super) fn next_from(&self, from: Bound<&K>) -> Option<(K, Spot, u64)> {
        let exact = self.slots.range((from, Bound::Unbounded)).next();
        let start = match from {
            Bound::Included(key) => Some(key.clone()),
            Bound::Excluded(key) => key.after(1),
            Bound::Unbounded => Some(K::min_key()),
        };
        let run = start.and_then(|start| self.extents.next_from(&start));
        let of_exact =
            |(key, at): (&K, &Located)| (key.clone(), Spot::Exact(*at), at.ident.footprint());
        match (exact, run) {
            (Some(exact), Some((run, _))) if *exact.0 < run => Some(of_exact(exact)),
            (_, Some((run, extent))) => {
                // The bytes of an extent count the hint records too.
                let mean = (extent.bytes / extent.count).saturating_sub(RECORD_U64);
                Some((run, Spot::In(extent.stretch), mean))
            }
            (exact, None) => exact.map(of_exact),
        }
    }

    /// A live key of pair `number` that `met` does not hold.
    pub(super) fn missing(&self, number: u64, met: &BTreeSet<K>) -> Option<K> {
        let exact = self.slots.iter();
        let exact = exact
            .filter(|(_, at)| at.file == number)
            .map(|(key, _)| key.clone());
        let runs = self.extents.iter();
        let runs = runs
            .filter(|(_, extent)| extent.stretch.0 == number)
            .flat_map(|(first, extent)| Extents::keys_of(first, extent));
        exact.chain(runs).find(|key| !met.contains(key))
    }

    /// The keys whose entry is known damaged.
    pub(super) fn damaged(&self) -> Vec<(K, Id)> {
        let ids = self.damaged.iter();
        ids.map(|key| (key.clone(), self.slots[key].ident.id))
            .collect()
    }

    /// The keys of pair `number` whose entry is known damaged.
    pub(super) fn damaged_in(&self, number: u64) -> Vec<(K, Id)> {
        let keys = self.damaged.iter().map(|key| (key, &self.slots[key]));
        keys.filter(|(_, at)| at.file == number)
            .map(|(key, at)| (key.clone(), at.ident.id))
            .collect()
    }

    /// Whether `write` of stretch `stretch` is the copy of its key that the
    /// journal reads.
    pub(super) fn is_live(&self, stretch: StretchId, write: &Resolved) -> bool {
        if write.ident.kind != Kind::Put {
            return false;
        }
        let spot = K::from_bytes(&write.key).and_then(|key| self.spot(&key));
        match spot {
            Some(Spot::Exact(at)) => at.holds(stretch.0, write),
            // A key in an extent was put once in its stretch.
            Some(Spot::In(live)) => live == stretch,
            None => false,
        }
    }

    /// Mark the entry under `key` damaged: its bytes, at `at` in a pair, were
    /// found damaged. A key of an extent takes its own entry again; `size_of`
    /// gives the bytes of the other keys of its stretch. `None` when the
    /// keydir points at another write, else whether the damage is new.
    pub(super) fn mark_damaged(
        &mut self,
        key: &K,
        (at, stretch): (&Located, StretchId),
        size_of: impl Fn(&K) -> Option<u64>,
    ) -> Option<bool> {
        match self.spot(key)? {
            Spot::Exact(known) => {
                if known.file != at.file || known.offset != at.offset {
                    return None;
                }
                self.slots.get_mut(key)?.damaged = true;
                Some(self.damaged.insert(key.clone()))
            }
            Spot::In(live) => {
                if live != stretch {
                    return None;
                }
                self.cover(&[key.clone()..=key.clone()], size_of);
                let damaged = true;
                self.insert(key.clone(), Located { damaged, ..*at });
                // A known damaged key has an entry of its own, so the damage
                // is new, also when `at` already says it.
                Some(true)
            }
        }
    }

    fn insert(&mut self, key: K, at: Located) {
        *self.refs.entry(at.file).or_default() += 1;
        self.live_bytes += at.bytes();
        if at.damaged {
            self.damaged.insert(key.clone());
        } else {
            self.damaged.remove(&key);
        }
        if let Some(old) = self.slots.insert(key, at) {
            self.release(old.file, (1, old.bytes()));
        }
    }

    /// Count `keys` keys of pair `file` and their bytes as dead.
    fn release(&mut self, file: u64, (keys, bytes): (usize, u64)) {
        self.live_bytes -= bytes;
        if let Some(count) = self.refs.get_mut(&file) {
            *count -= keys;
            if *count == 0 {
                self.refs.remove(&file);
            }
        }
    }

    /// Drop the keys of `range` from the exact entries.
    fn remove_exact(&mut self, range: (Bound<&K>, Bound<&K>)) {
        if holds_nothing(&range) {
            return;
        }
        let gone: Vec<K> = self
            .slots
            .range(range)
            .map(|(key, _)| key.clone())
            .collect();
        for key in gone {
            self.damaged.remove(&key);
            if let Some(old) = self.slots.remove(&key) {
                self.release(old.file, (1, old.bytes()));
            }
        }
    }

    /// Drop every key below `floor`. `size_of` as for [`cover`](Self::cover).
    pub(super) fn remove_below(&mut self, floor: &K, size_of: impl Fn(&K) -> Option<u64>) {
        let range = (Bound::Unbounded, Bound::Excluded(floor));
        self.remove_exact(range);
        let span = self.span(range);
        let whole = span.as_ref().and_then(|span| {
            let (first, extent) = self.extents.holding(span.end())?;
            (Extents::last(first, extent) == *span.end()).then_some(extent.stretch)
        });
        self.cover(span.as_slice(), size_of);
        let next = self.extents.iter().next();
        if whole.is_some() && whole == next.map(|(_, extent)| extent.stretch) {
            reachable!("journal: a floor took one extent of a stretch and left another");
        }
    }

    /// The part of `range` where extents can be, as whole keys.
    pub(super) fn span(&self, range: (Bound<&K>, Bound<&K>)) -> Option<RangeInclusive<K>> {
        self.extents.span(range)
    }

    /// The extents that `ranges` ([`joined`]) take a part of, and not the
    /// whole: their first key, and the extent. By stretch, so that a caller
    /// expands each stretch once.
    pub(super) fn cut_by(&self, ranges: &[RangeInclusive<K>]) -> Vec<(K, Extent)> {
        let mut cut: Vec<K> = ranges
            .iter()
            .flat_map(|range| self.extents.parts(range))
            .collect();
        cut.dedup();
        let found = cut.into_iter().filter_map(|first| {
            let extent = *self.extents.holding(&first)?.1;
            Some((first, extent))
        });
        let mut found: Vec<(K, Extent)> = found.collect();
        found.sort_by_key(|(_, extent)| extent.stretch);
        found
    }

    /// Whether `key` is an extent of its own.
    pub(super) fn is_alone(&self, key: &K) -> bool {
        let extent = self.extents.holding(key);
        extent.is_some_and(|(_, extent)| extent.count == 1)
    }

    /// Take the keys of `ranges` out of the extents. `size_of` gives the
    /// bytes of each key of an extent that they [cut](Self::cut_by). A
    /// stretch with a part whose bytes it does not all give is
    /// [guessed](Self::guessed) from then on.
    pub(super) fn cover(
        &mut self,
        ranges: &[RangeInclusive<K>],
        size_of: impl Fn(&K) -> Option<u64>,
    ) {
        for range in ranges {
            for taken in self.extents.remove(range, &size_of) {
                let keys = usize::try_from(taken.count).expect("keys that memory counts");
                self.live_bytes += taken.after;
                self.release(taken.stretch.0, (keys, taken.before));
                if !taken.guessed.is_empty() {
                    let known = self.guessed.entry(taken.stretch).or_default();
                    known.extend(taken.guessed);
                }
            }
        }
    }

    /// The stretches with an extent whose bytes are a guess. A write since the
    /// guess can have taken all of them.
    pub(super) fn guessed(&mut self) -> Vec<StretchId> {
        self.guessed.retain(|stretch, guessed| {
            guessed.retain(|first| self.extents.starting(first, *stretch).is_some());
            !guessed.is_empty()
        });
        self.guessed.keys().copied().collect()
    }

    /// Give each extent of `stretch` whose bytes are a guess its bytes, if
    /// `entries` holds all its keys: some may be lost.
    pub(super) fn weigh(&mut self, stretch: StretchId, entries: &Entries<K>) {
        let Some(guessed) = self.guessed.get_mut(&stretch) else {
            return;
        };
        guessed.retain(|first| {
            // Since the guess, a write may have taken it.
            let Some(extent) = self.extents.starting(first, stretch) else {
                return false;
            };
            let sizes = Extents::keys_of(first, extent).map(|key| entries.get(&key));
            let Some(bytes) = sizes.map(|at| at.map(Located::bytes)).sum::<Option<u64>>() else {
                return true;
            };
            self.live_bytes += bytes;
            self.live_bytes -= std::mem::replace(&mut extent.bytes, bytes);
            false
        });
        if guessed.is_empty() {
            self.guessed.remove(&stretch);
        }
    }

    /// Forget the stretches of the pairs before `first`: they are gone.
    pub(super) fn forget_below(&mut self, first: u64) {
        self.guessed.retain(|(pair, _), _| *pair >= first);
    }

    /// The range of keys that a write of the log takes: `None` when no extent
    /// is there, or the key type does not read the bytes.
    pub(super) fn range_of(&self, ident: &Ident, key: &[u8]) -> Option<RangeInclusive<K>> {
        if !self.sparse {
            return None;
        }
        match ident.kind {
            Kind::Put => K::from_bytes(key).map(|key| key.clone()..=key),
            Kind::Clear => {
                let (start, end) = decode_range::<K>(ident.range(key))?;
                self.span((start.as_ref(), end.as_ref()))
            }
        }
    }

    /// Apply one write of the log, in stretch `stretch`, whose key bytes are
    /// `key`. A put below `floor` holds nothing any more. The range that it
    /// takes has left the extents ([`cover`](Self::cover)).
    ///
    /// # Errors
    /// [`OpenError::WrongKeyType`] when the key type has no value for the
    /// bytes.
    pub(super) fn apply(
        &mut self,
        (at, stretch): (Located, StretchId),
        key: &[u8],
        floor: &K,
    ) -> Result<(), OpenError> {
        let wrong = || OpenError::WrongKeyType {
            batch: at.ident.batch,
            len: key.len(),
        };
        match at.ident.kind {
            Kind::Put => {
                let key = K::from_bytes(key).ok_or_else(wrong)?;
                if key < *floor {
                    return Ok(());
                }
                if self.sparse {
                    let known = self.fresh.get(&stretch);
                    if known.is_some_and(|puts| puts.contains_key(&key)) {
                        if self.slots.contains_key(&key) {
                            reachable!("journal: a stretch holds two puts of one key");
                        } else {
                            reachable!(
                                "journal: a stretch holds a put, a clear and a put of one key"
                            );
                        }
                    }
                    self.fresh
                        .entry(stretch)
                        .or_default()
                        .entry(key.clone())
                        .and_modify(|place| *place = None)
                        .or_insert(at.hint_at);
                }
                self.insert(key, at);
            }
            Kind::Clear => {
                let (start, end) = decode_range::<K>(at.ident.range(key)).ok_or_else(wrong)?;
                self.remove_exact((start.as_ref(), end.as_ref()));
            }
        }
        Ok(())
    }

    /// Turn the entries of each stretch before `open` into extents: it is
    /// closed, and no batch is half applied.
    pub(super) fn close(&mut self, open: StretchId) {
        while let Some(first) = self.fresh.first_entry() {
            if *first.key() >= open {
                return;
            }
            let (stretch, puts) = first.remove_entry();
            let mut entries = Vec::with_capacity(puts.len());
            for (key, place) in puts {
                let same = |at: &&Located| {
                    at.file == stretch.0 && place.is_some() && at.hint_at == place && !at.damaged
                };
                if let Some(bytes) = self.slots.get(&key).filter(same).map(Located::bytes) {
                    self.slots.remove(&key);
                    entries.push((key, bytes));
                }
            }
            self.extents.close(stretch, entries);
        }
    }
}

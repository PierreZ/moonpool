//! The keys on the bytes of one file: which declared record each byte
//! holds.
//!
//! The code says, with [`record!`](moonpool_buggify::record!), "the bytes
//! that I write next at this place are identifier `id` of shard `s`". When
//! the write lands, the simulator puts the key of that declaration on those
//! bytes. A [`KeyMap`] keeps the keys of one file as runs of bytes; a file
//! image keeps two of them, as it keeps two images of its bytes: the keys
//! of the bytes that reads see, and the keys of the durable bytes. The rule
//! is the one of the bytes: a key lives and dies with its bytes. A write
//! replaces the keys of the bytes it covers, a truncate removes the keys of
//! the bytes it cuts, and a crash keeps the keys of the bytes that the disk
//! keeps.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

/// The key of one location of one declared record, as the simulator
/// numbers it. Plain data: the declaration book gives it its meaning.
pub(crate) type Key = u64;

/// The bits of a [`Key`] that number the location inside its declaration.
pub(crate) const LOCATION_BITS: u32 = 16;

/// The key of location `index` of declaration `number`.
pub(crate) fn key_of(number: u64, index: usize) -> Key {
    (number << LOCATION_BITS) | u64::try_from(index).unwrap_or(0)
}

/// The declaration and the location of a key.
pub(crate) fn split_key(key: Key) -> (u64, u16) {
    let index = u16::try_from(key & ((1 << LOCATION_BITS) - 1)).unwrap_or(u16::MAX);
    (key >> LOCATION_BITS, index)
}

/// The keys of the bytes of one file, as runs of bytes that do not overlap.
/// A byte in no run has no key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct KeyMap {
    /// The start of each run, to its end and its key. No run is empty, and
    /// no two runs share a byte.
    runs: BTreeMap<u64, (u64, Key)>,
    /// The locations that the code says it keeps here though no byte carries
    /// their key: a crash left nothing of them. They can lie past the end of
    /// the file, and no crash ends them.
    holes: Vec<(Range<u64>, Key)>,
}

impl KeyMap {
    /// The code keeps the location `key` at `bytes`, and none of them carries
    /// the key.
    pub(crate) fn add_hole(&mut self, bytes: Range<u64>, key: Key) {
        self.holes.push((bytes, key));
        self.sort_holes();
    }

    /// Two maps with the same holes are equal.
    fn sort_holes(&mut self) {
        (self.holes).sort_unstable_by_key(|(bytes, key)| (bytes.start, bytes.end, *key));
    }

    /// The whole locations that the code keeps and that are not here (see
    /// `holes`), while some byte there has no key.
    pub(crate) fn open_holes(&self) -> impl Iterator<Item = (Range<u64>, Key)> + '_ {
        let mut holes = self.holes.iter();
        std::iter::from_fn(move || holes.find(|hole| self.is_open(hole)).cloned())
    }

    fn is_open(&self, (bytes, key): &(Range<u64>, Key)) -> bool {
        self.has_gap(bytes.clone()) && !self.has_own(bytes, *key)
    }

    fn has_own(&self, bytes: &Range<u64>, key: Key) -> bool {
        self.overlapping(bytes.clone()).any(|(_, by)| by == key)
    }

    /// The open holes that touch `bytes`.
    pub(crate) fn open_holes_on(
        &self,
        bytes: &Range<u64>,
    ) -> impl Iterator<Item = (Range<u64>, Key)> + '_ {
        let bytes = bytes.clone();
        (self.holes.iter())
            .filter(move |(hole, _)| hole.start < bytes.end && bytes.start < hole.end)
            .filter(|hole| self.is_open(hole))
            .cloned()
    }

    /// The code wrote `bytes` for no record: they are no part of a hole any
    /// more. Take out the holes with nothing left.
    pub(crate) fn overwrite_holes(&mut self, bytes: &Range<u64>) -> Vec<(Range<u64>, Key)> {
        let touches = |hole: &Range<u64>| hole.start < bytes.end && bytes.start < hole.end;
        if !self.holes.iter().any(|(hole, _)| touches(hole)) {
            return Vec::new();
        }
        let mut written = Vec::new();
        for (hole, key) in std::mem::take(&mut self.holes) {
            let before = hole.start..hole.end.min(bytes.start);
            let after = hole.start.max(bytes.end)..hole.end;
            if touches(&hole) {
                written.push((hole, key));
            }
            let left = [before, after].into_iter().filter(|part| !part.is_empty());
            self.holes.extend(left.map(|part| (part, key)));
        }
        self.sort_holes();
        written.retain(|(_, key)| !self.holes.iter().any(|(_, left)| left == key));
        written
    }

    /// Forget the holes `keys`.
    pub(crate) fn forget_holes(&mut self, keys: &[Key]) {
        self.holes.retain(|(_, key)| !keys.contains(key));
    }

    /// Forget the holes that a write filled, and take out those that other
    /// records cover.
    pub(crate) fn take_covered_holes(&mut self) -> Vec<(Range<u64>, Key)> {
        let (open, closed) = std::mem::take(&mut self.holes)
            .into_iter()
            .partition(|hole| self.is_open(hole));
        self.holes = open;
        let closed: Vec<(Range<u64>, Key)> = closed;
        let is_covered = |(bytes, key): &(Range<u64>, Key)| !self.has_own(bytes, *key);
        closed.into_iter().filter(is_covered).collect()
    }

    /// Take out the holes at or past `len`.
    pub(crate) fn take_holes_past(&mut self, len: u64) -> Vec<(Range<u64>, Key)> {
        let (past, left) = std::mem::take(&mut self.holes)
            .into_iter()
            .partition(|(bytes, _)| bytes.start >= len);
        self.holes = left;
        past
    }

    /// Remove every key from the bytes of `range`, and split the runs that
    /// cross its edges.
    pub(crate) fn clear(&mut self, range: Range<u64>) {
        if range.is_empty() {
            return;
        }
        // A run that starts before the range and reaches into it.
        if let Some((&start, &(end, key))) = self.runs.range(..range.start).next_back()
            && end > range.start
        {
            self.runs.insert(start, (range.start, key));
            if end > range.end {
                self.runs.insert(range.end, (end, key));
            }
        }
        let inside: Vec<u64> = self.runs.range(range.clone()).map(|(&s, _)| s).collect();
        for start in inside {
            if let Some((end, key)) = self.runs.remove(&start)
                && end > range.end
            {
                self.runs.insert(range.end, (end, key));
            }
        }
    }

    /// Put `key` on the bytes of `range`, in place of their keys.
    pub(crate) fn assign(&mut self, range: Range<u64>, key: Key) {
        if range.is_empty() {
            return;
        }
        self.clear(range.clone());
        self.put(range, key);
    }

    /// Give the bytes of `range` the keys that `other` has there, and the
    /// holes.
    pub(crate) fn copy_from(&mut self, other: &Self, range: Range<u64>) {
        if !(self.holes.is_empty() && other.holes.is_empty()) {
            // Every part of a hole follows the part in the range.
            let there: BTreeSet<Key> = (self.holes.iter().chain(&other.holes))
                .filter(|(hole, _)| hole.start < range.end && range.start < hole.end)
                .map(|(_, key)| *key)
                .collect();
            self.take_holes_of(other, |(_, key)| there.contains(key));
        }
        self.clear(range.clone());
        for (bytes, key) in other.overlapping(range) {
            self.put(bytes, key);
        }
    }

    /// Take the holes at or past `len` from `other`.
    pub(crate) fn copy_holes_past(&mut self, other: &Self, len: u64) {
        self.take_holes_of(other, |(hole, _)| hole.start >= len);
    }

    fn take_holes_of(&mut self, other: &Self, is_one: impl Fn(&(Range<u64>, Key)) -> bool) {
        self.holes.retain(|hole| !is_one(hole));
        (self.holes).extend(other.holes.iter().filter(|hole| is_one(hole)).cloned());
        self.sort_holes();
    }

    /// Insert a run on bytes that carry no key, joined to a neighbour that
    /// touches it with the same key: a record copied sector by sector stays
    /// one run.
    fn put(&mut self, mut bytes: Range<u64>, key: Key) {
        if let Some((&start, &(end, before))) = self.runs.range(..bytes.start).next_back()
            && end == bytes.start
            && before == key
        {
            self.runs.remove(&start);
            bytes.start = start;
        }
        if let Some(&(end, after)) = self.runs.get(&bytes.end)
            && after == key
        {
            self.runs.remove(&bytes.end);
            bytes.end = end;
        }
        self.runs.insert(bytes.start, (bytes.end, key));
    }

    /// Remove the keys of every byte at or past `len`.
    pub(crate) fn truncate(&mut self, len: u64) {
        self.clear(len..u64::MAX);
    }

    /// The runs that reach into `range`, whole, in the order of the bytes.
    pub(crate) fn touching(&self, range: Range<u64>) -> impl Iterator<Item = (Range<u64>, Key)> {
        let before = self.runs.range(..range.start).next_back();
        before
            .filter(|(start, (end, _))| *end > range.start && **start < range.end)
            .into_iter()
            .chain(self.runs.range(range.start..range.end.max(range.start)))
            .map(|(&start, &(end, key))| (start..end, key))
    }

    /// The keys on the bytes of `range`, each with the part of its run that
    /// lies inside the range, in the order of the bytes.
    pub(crate) fn overlapping(&self, range: Range<u64>) -> impl Iterator<Item = (Range<u64>, Key)> {
        self.touching(range.clone()).filter_map(move |(run, key)| {
            let bytes = run.start.max(range.start)..run.end.min(range.end);
            (!bytes.is_empty()).then_some((bytes, key))
        })
    }

    /// The parts of `range` with no key.
    pub(crate) fn gaps(&self, range: Range<u64>) -> Vec<Range<u64>> {
        let mut gaps = Vec::new();
        let mut at = range.start;
        for (bytes, _) in self.overlapping(range.clone()) {
            if bytes.start > at {
                gaps.push(at..bytes.start);
            }
            at = bytes.end;
        }
        if at < range.end {
            gaps.push(at..range.end);
        }
        gaps
    }

    /// Whether some byte of `range` has no key.
    pub(crate) fn has_gap(&self, range: Range<u64>) -> bool {
        !self.gaps(range).is_empty()
    }

    /// The key of the byte at `offset`, if it has one.
    pub(crate) fn key_at(&self, offset: u64) -> Option<Key> {
        self.overlapping(offset..offset + 1)
            .next()
            .map(|(_, key)| key)
    }

    /// Every run, in the order of the bytes.
    pub(crate) fn runs(&self) -> impl Iterator<Item = (Range<u64>, Key)> + '_ {
        self.runs
            .iter()
            .map(|(&start, &(end, key))| (start..end, key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plain model: one optional key for each byte.
    fn model_of(map: &KeyMap, len: u64) -> Vec<Option<Key>> {
        (0..len).map(|at| map.key_at(at)).collect()
    }

    fn well_formed(map: &KeyMap) {
        let mut last_end = 0;
        for (bytes, _) in map.runs() {
            assert!(!bytes.is_empty(), "no run is empty");
            assert!(bytes.start >= last_end, "runs do not overlap");
            last_end = bytes.end;
        }
    }

    #[test]
    fn the_runs_that_touch_a_range_come_whole() {
        let mut map = KeyMap::default();
        map.assign(0..10, 1);
        map.assign(10..20, 2);
        map.assign(30..40, 3);
        // `touching` answers what a look at each run finds, also for a range
        // that is empty or reversed.
        for start in 0..45 {
            for end in 0..45 {
                let reaches = |run: &Range<u64>| run.start < end && start < run.end;
                let wanted: Vec<_> = map.runs().filter(|(run, _)| reaches(run)).collect();
                let range = Range { start, end };
                assert_eq!(
                    map.touching(range).collect::<Vec<_>>(),
                    wanted,
                    "{start}..{end}"
                );
            }
        }
    }

    #[test]
    fn the_runs_agree_with_one_key_for_each_byte() {
        // A small deterministic walk, against a byte-by-byte model.
        const LEN: u64 = 96;
        let mut map = KeyMap::default();
        let mut other = KeyMap::default();
        let mut model = vec![None; usize::try_from(LEN).expect("the test map fits")];
        let mut other_model = vec![None; usize::try_from(LEN).expect("the test map fits")];
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        for step in 0..5_000 {
            let a = next(LEN);
            let b = next(LEN + 1);
            let range = a.min(b)..a.max(b);
            match next(5) {
                0 => {
                    let key = next(4);
                    map.assign(range.clone(), key);
                    for at in range {
                        model[as_usize(at)] = Some(key);
                    }
                }
                1 => {
                    map.clear(range.clone());
                    for at in range {
                        model[as_usize(at)] = None;
                    }
                }
                2 => {
                    map.truncate(a);
                    for at in a..LEN {
                        model[as_usize(at)] = None;
                    }
                }
                3 => {
                    let key = next(4);
                    other.assign(range.clone(), key);
                    for at in range {
                        other_model[as_usize(at)] = Some(key);
                    }
                }
                _ => {
                    map.copy_from(&other, range.clone());
                    for at in range {
                        model[as_usize(at)] = other_model[as_usize(at)];
                    }
                }
            }
            well_formed(&map);
            assert_eq!(model_of(&map, LEN), model, "step {step}");
            let probe = next(LEN)..LEN;
            let gap = probe.clone().any(|at| model[as_usize(at)].is_none());
            assert_eq!(map.has_gap(probe), gap, "step {step}");
        }
    }

    fn as_usize(value: u64) -> usize {
        usize::try_from(value).expect("a small test offset")
    }
}

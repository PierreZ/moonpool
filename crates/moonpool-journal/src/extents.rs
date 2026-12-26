//! Extents: the live keys of the closed stretches, without a place for each.
//!
//! An [`Extent`] is a run of keys that follow each other with no hole, whose
//! live entries all lie in one stretch. Memory keeps the first key, how many
//! there are and the bytes that they take. Where one of them lies is on the
//! disk: [`expand`](crate::stretch::expand) reads it back.
//!
//! A range that covers a whole extent takes it away with no read. One that
//! covers a part of it needs the bytes of that part, so the caller expands the
//! stretch first: [`Extents::parts`] says which ones.

use std::collections::BTreeMap;
use std::ops::{Bound, RangeInclusive};

use crate::key::Key;

/// The number of a stretch: its pair, and its place in that pair.
pub(crate) type StretchId = (u64, usize);

/// Keys that follow each other, live in one stretch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Extent {
    pub stretch: StretchId,
    /// How many keys: one or more.
    pub count: u64,
    /// The bytes that their live entries take.
    pub bytes: u64,
}

/// Extents that never overlap, by their first key.
#[derive(Debug)]
pub(crate) struct Extents<K>(BTreeMap<K, Extent>);

impl<K> Default for Extents<K> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<K: Key> Extents<K> {
    /// The last key of an extent.
    fn last(first: &K, extent: &Extent) -> K {
        first
            .after(extent.count - 1)
            .expect("an extent holds keys that follow each other")
    }

    /// The extent that holds `key`, with its first key.
    pub(crate) fn holding(&self, key: &K) -> Option<(&K, &Extent)> {
        let (first, extent) = self.0.range(..=key).next_back()?;
        (key.since(first)? < extent.count).then_some((first, extent))
    }

    /// Each extent that holds a key of `range`, in order.
    pub(crate) fn meeting(&self, range: &RangeInclusive<K>) -> impl Iterator<Item = (&K, &Extent)> {
        let first = self.holding(range.start()).map(|(first, _)| first);
        let from = first.unwrap_or(range.start());
        // An empty range meets nothing, and a map does not take one.
        let to = range.end().max(from);
        let all = self.0.range((Bound::Included(from), Bound::Included(to)));
        let empty = range.is_empty();
        all.filter(move |_| !empty)
    }

    /// The first key of each extent that `range` takes a part of, and not the
    /// whole.
    pub(crate) fn parts(&self, range: &RangeInclusive<K>) -> Vec<K> {
        self.meeting(range)
            .filter(|(first, extent)| {
                *first < range.start() || Self::last(first, extent) > *range.end()
            })
            .map(|(first, _)| first.clone())
            .collect()
    }

    /// Add the live entries `entries` of one closed stretch, in the order of
    /// their keys: each key with its bytes. No extent holds one of them.
    /// Returns those that no extent can hold, because the keys of this type do
    /// not follow each other.
    pub(crate) fn close(
        &mut self,
        stretch: StretchId,
        entries: impl IntoIterator<Item = (K, u64)>,
    ) -> Vec<K> {
        let mut refused = Vec::new();
        let mut open: Option<(K, Extent)> = None;
        for (key, bytes) in entries {
            if key.since(&key).is_none() {
                refused.push(key);
                continue;
            }
            if let Some((first, extent)) = &mut open
                && key.since(first) == Some(extent.count)
            {
                extent.count += 1;
                extent.bytes += bytes;
                continue;
            }
            let next = Extent {
                stretch,
                count: 1,
                bytes,
            };
            if let Some((first, extent)) = open.replace((key, next)) {
                self.0.insert(first, extent);
            }
        }
        self.0.extend(open);
        refused
    }

    /// Take the keys of `range` away. Returns what each extent lost: its
    /// stretch, how many keys and their bytes.
    ///
    /// `bytes_of` gives the bytes of one key of a [part](Self::parts): the
    /// caller expanded its stretch.
    pub(crate) fn remove(
        &mut self,
        range: &RangeInclusive<K>,
        bytes_of: impl Fn(&K) -> u64,
    ) -> Vec<Extent> {
        let met: Vec<K> = self
            .meeting(range)
            .map(|(first, _)| first.clone())
            .collect();
        let mut lost = Vec::with_capacity(met.len());
        for first in met {
            let mut gone = self.0.remove(&first).expect("met just now");
            let count = |key: &K| key.since(&first).unwrap_or(0);
            let end = count(range.end()).saturating_add(1);
            for keep in [0..count(range.start()), end..gone.count] {
                if keep.is_empty() {
                    continue;
                }
                let at = |count: u64| first.after(count).expect("a key of the extent");
                let rest = Extent {
                    stretch: gone.stretch,
                    count: keep.end - keep.start,
                    bytes: keep.clone().map(|count| bytes_of(&at(count))).sum(),
                };
                gone.count -= rest.count;
                gone.bytes -= rest.bytes;
                self.0.insert(at(keep.start), rest);
            }
            lost.push(gone);
        }
        lost
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&K, &Extent)> {
        self.0.iter()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{Extent, Extents};

    fn draw(state: &mut u64, limit: u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (*state >> 11) % limit
    }

    /// Every extent against a map of each key: the stretch and the bytes.
    fn compare(extents: &Extents<u64>, model: &BTreeMap<u64, (usize, u64)>, base: u64) {
        let mut left = model.clone();
        for (first, extent) in extents.iter() {
            assert!(extent.count > 0);
            let mut bytes = 0;
            for at in 0..extent.count {
                let (stretch, size) = left.remove(&(first + at)).expect("a live key, once");
                assert_eq!(extent.stretch, (1, stretch));
                bytes += size;
            }
            assert_eq!(extent.bytes, bytes);
        }
        assert!(left.is_empty(), "no extent holds {left:?}");
        for key in (0..=70).filter_map(|at| base.checked_add(at)) {
            assert_eq!(extents.holding(&key).is_some(), model.contains_key(&key));
        }
    }

    #[test]
    fn extents_say_what_a_map_of_each_key_says() {
        let (mut parts, mut whole) = (0, 0);
        for (seed, base) in (1..400).zip([0, 1000, u64::MAX - 63].into_iter().cycle()) {
            let mut state = seed * 0x9E37_79B9 + 1;
            let mut extents = Extents::default();
            let mut model: BTreeMap<u64, (usize, u64)> = BTreeMap::new();
            for stretch in 0..25 {
                // A write takes the old copy of its key away.
                let mut puts = BTreeMap::new();
                let start = draw(&mut state, 64);
                for at in 0..draw(&mut state, 12) {
                    let skip = u64::from(draw(&mut state, 5) == 0);
                    let key = base + (start + at + skip).min(63);
                    puts.insert(key, 100 + draw(&mut state, 50));
                }
                let from = base + draw(&mut state, 64);
                let to = from.saturating_add(draw(&mut state, 9));
                let ranges = puts
                    .keys()
                    .map(|key| *key..=*key)
                    .chain(std::iter::once(from..=to));
                for range in ranges.collect::<Vec<_>>() {
                    let cut = extents.parts(&range);
                    let before = model.clone();
                    let bytes_of = |key: &u64| {
                        assert!(
                            cut.iter().any(|first| first <= key),
                            "only a part asks for bytes"
                        );
                        before[key].1
                    };
                    let lost = extents.remove(&range, bytes_of);
                    let gone: Vec<u64> = model.range(range.clone()).map(|(key, _)| *key).collect();
                    let size: u64 = gone
                        .iter()
                        .filter_map(|key| model.remove(key))
                        .map(|v| v.1)
                        .sum();
                    assert_eq!(lost.iter().map(|e| e.count).sum::<u64>(), gone.len() as u64);
                    assert_eq!(lost.iter().map(|e| e.bytes).sum::<u64>(), size);
                    parts += cut.len();
                    whole += lost.len() - cut.len();
                }
                puts.retain(|key, _| !(from..=to).contains(key));
                assert_eq!(extents.close((1, stretch), puts.clone()), Vec::<u64>::new());
                model.extend(puts.into_iter().map(|(key, bytes)| (key, (stretch, bytes))));
                compare(&extents, &model, base);
            }
        }
        assert!(parts > 1000 && whole > 1000, "{parts} parts, {whole} whole");
    }

    #[test]
    fn slots_out_of_order_give_the_extents_of_the_design() {
        let mut extents = Extents::default();
        extents.close((1, 0), [(5_u64, 10), (7, 10), (8, 10)]);
        extents.close((1, 1), [(6, 10), (9, 10), (10, 10)]);
        let extent = |stretch, count| Extent {
            stretch: (1, stretch),
            count,
            bytes: count * 10,
        };
        let found: Vec<(u64, Extent)> = extents.iter().map(|(key, e)| (*key, *e)).collect();
        let wanted = [
            (5, extent(0, 1)),
            (6, extent(1, 1)),
            (7, extent(0, 2)),
            (9, extent(1, 2)),
        ];
        assert_eq!(found, wanted);
    }

    #[test]
    fn byte_keys_have_no_extents() {
        let mut extents = Extents::default();
        let refused = extents.close((1, 0), [(vec![1_u8], 10), (vec![2], 10)]);
        assert_eq!(refused, [vec![1], vec![2]]);
        assert_eq!(extents.iter().count(), 0);
    }
}

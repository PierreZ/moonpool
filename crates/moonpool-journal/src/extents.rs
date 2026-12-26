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
use std::ops::{Bound, Range, RangeInclusive};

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
        Self::nth(first, extent.count - 1)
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
    /// their keys: each key with its bytes. No extent holds one of them, and
    /// the keys of this type [follow each other](Key::follows).
    pub(crate) fn close(
        &mut self,
        stretch: StretchId,
        entries: impl IntoIterator<Item = (K, u64)>,
    ) {
        let mut open: Option<(K, Extent)> = None;
        for (key, bytes) in entries {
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
    }

    /// The keys from the first to the last one that `range` can take: `None`
    /// when no extent is there.
    pub(crate) fn span(&self, range: (Bound<&K>, Bound<&K>)) -> Option<RangeInclusive<K>> {
        let (first, _) = self.0.first_key_value()?;
        let (last, extent) = self.0.last_key_value()?;
        let start = match range.0 {
            Bound::Included(key) => key.clone(),
            Bound::Excluded(key) => key.after(1)?,
            Bound::Unbounded => first.clone(),
        };
        let end = match range.1 {
            Bound::Included(key) => key.clone(),
            Bound::Excluded(key) => key.before()?,
            Bound::Unbounded => Self::last(last, extent),
        };
        (start <= end).then_some(start..=end)
    }

    /// Take the keys of `range` away. Returns what each extent lost: its
    /// stretch, how many keys and their bytes, and whether some bytes are a
    /// guess.
    ///
    /// `size_of` gives the bytes of one key of a [part](Self::parts): the
    /// caller expanded its stretch. Where it knows none, the bytes that are
    /// left over go to one of the parts, the one taken away first, so the sum
    /// of all parts stays right.
    pub(crate) fn remove(
        &mut self,
        range: &RangeInclusive<K>,
        size_of: impl Fn(&K) -> Option<u64>,
    ) -> Vec<(Extent, bool)> {
        let met: Vec<K> = self
            .meeting(range)
            .map(|(first, _)| first.clone())
            .collect();
        let mut lost = Vec::with_capacity(met.len());
        for first in met {
            let extent = self.0.remove(&first).expect("met just now");
            let from = range.start().since(&first).unwrap_or(0);
            let to = range.end().since(&first).unwrap_or(0).saturating_add(1);
            let to = to.min(extent.count);
            if to - from == extent.count {
                lost.push((extent, false));
                continue;
            }
            let mut left = extent.bytes;
            let mut parts = [from..to, 0..from, to..extent.count].map(|keys| {
                let sizes = keys.clone().map(|at| size_of(&Self::nth(&first, at)));
                let (mut bytes, mut whole) = (0, true);
                for size in sizes {
                    bytes += size.unwrap_or(0);
                    whole &= size.is_some();
                }
                let bytes = bytes.min(left);
                left -= bytes;
                (keys, bytes, whole)
            });
            let guess = parts.iter_mut().find(|(.., whole)| !whole);
            let guessed = guess.is_some();
            if let Some((_, bytes, _)) = guess {
                *bytes += left;
            }
            let part = |(keys, bytes, _): &(Range<u64>, u64, bool)| Extent {
                stretch: extent.stretch,
                count: keys.end - keys.start,
                bytes: *bytes,
            };
            for keep in parts[1..].iter().filter(|(keys, ..)| !keys.is_empty()) {
                self.0.insert(Self::nth(&first, keep.0.start), part(keep));
            }
            lost.push((part(&parts[0]), guessed));
        }
        lost
    }

    /// The key `at` keys after the first one of an extent.
    fn nth(first: &K, at: u64) -> K {
        first
            .after(at)
            .expect("an extent holds keys that follow each other")
    }

    /// The keys of an extent, in order.
    pub(crate) fn keys_of(first: &K, extent: &Extent) -> impl Iterator<Item = K> {
        let first = first.clone();
        (0..extent.count).map(move |at| Self::nth(&first, at))
    }

    /// The first key at or after `from`, with its stretch.
    pub(crate) fn next_from(&self, from: &K) -> Option<(K, StretchId)> {
        if let Some((_, extent)) = self.holding(from) {
            return Some((from.clone(), extent.stretch));
        }
        let (first, extent) = self.0.range(from..).next()?;
        Some((first.clone(), extent.stretch))
    }

    /// Give the extent at `first` its bytes. Returns what it had.
    pub(crate) fn set_bytes(&mut self, first: &K, bytes: u64) -> u64 {
        let extent = self.0.get_mut(first).expect("an extent starts there");
        std::mem::replace(&mut extent.bytes, bytes)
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
                        Some(before[key].1)
                    };
                    let lost = extents.remove(&range, bytes_of);
                    let gone: Vec<u64> = model.range(range.clone()).map(|(key, _)| *key).collect();
                    let size: u64 = gone
                        .iter()
                        .filter_map(|key| model.remove(key))
                        .map(|v| v.1)
                        .sum();
                    assert_eq!(
                        lost.iter().map(|(e, _)| e.count).sum::<u64>(),
                        gone.len() as u64
                    );
                    assert_eq!(lost.iter().map(|(e, _)| e.bytes).sum::<u64>(), size);
                    parts += cut.len();
                    whole += lost.len() - cut.len();
                }
                puts.retain(|key, _| !(from..=to).contains(key));
                extents.close((1, stretch), puts.clone());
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
}

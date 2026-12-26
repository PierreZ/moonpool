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

/// What [`Extents::remove`] did to one extent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Taken<K> {
    pub stretch: StretchId,
    /// How many keys it lost.
    pub count: u64,
    /// Its bytes before.
    pub before: u64,
    /// The bytes of what is left of it.
    pub after: u64,
    /// The first key of each part that is left with bytes that are a guess.
    pub guessed: Vec<K>,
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
    pub(crate) fn last(first: &K, extent: &Extent) -> K {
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

    /// Take the keys of `range` away. Returns what that does to each extent
    /// that it meets.
    ///
    /// `size_of` gives the bytes of one key of a [part](Self::parts): the
    /// caller expanded its stretch. Where it knows none, the bytes that are
    /// left over go to one of the parts, the one taken away first.
    pub(crate) fn remove(
        &mut self,
        range: &RangeInclusive<K>,
        size_of: impl Fn(&K) -> Option<u64>,
    ) -> Vec<Taken<K>> {
        let met: Vec<K> = self
            .meeting(range)
            .map(|(first, _)| first.clone())
            .collect();
        let mut all = Vec::with_capacity(met.len());
        for first in met {
            let extent = self.0.remove(&first).expect("met just now");
            let from = range.start().since(&first).unwrap_or(0);
            let to = range.end().since(&first).unwrap_or(0).saturating_add(1);
            let to = to.min(extent.count);
            let mut taken = Taken {
                stretch: extent.stretch,
                count: to - from,
                before: extent.bytes,
                after: 0,
                guessed: Vec::new(),
            };
            if taken.count == extent.count {
                all.push(taken);
                continue;
            }
            // The bytes that are known of each part, and whether all are.
            let mut parts = [from..to, 0..from, to..extent.count].map(|keys| {
                let sizes = keys.clone().map(|at| size_of(&Self::nth(&first, at)));
                let (bytes, whole) = sizes.fold((0, true), |(sum, whole), size| {
                    (sum + size.unwrap_or(0), whole && size.is_some())
                });
                (keys, bytes, whole)
            });
            let known: u64 = parts.iter().map(|(_, bytes, _)| bytes).sum();
            if let Some((_, bytes, _)) = parts.iter_mut().find(|(.., whole)| !whole) {
                *bytes += extent.bytes.saturating_sub(known);
            }
            let [_, below, above] = parts;
            for (keys, bytes, whole) in [below, above] {
                if keys.is_empty() {
                    continue;
                }
                taken.after += bytes;
                let keep = Extent {
                    stretch: extent.stretch,
                    count: keys.end - keys.start,
                    bytes,
                };
                let first = Self::nth(&first, keys.start);
                if !whole {
                    taken.guessed.push(first.clone());
                }
                self.0.insert(first, keep);
            }
            all.push(taken);
        }
        all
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

    /// The first key at or after `from`, and the extent that holds it.
    pub(crate) fn next_from(&self, from: &K) -> Option<(K, Extent)> {
        if let Some((_, extent)) = self.holding(from) {
            return Some((from.clone(), *extent));
        }
        let (first, extent) = self.0.range(from..).next()?;
        Some((first.clone(), *extent))
    }

    /// The extent of `stretch` that starts at `first`, if there is one.
    pub(crate) fn starting(&mut self, first: &K, stretch: StretchId) -> Option<&mut Extent> {
        let extent = self.0.get_mut(first)?;
        (extent.stretch == stretch).then_some(extent)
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
                        lost.iter().map(|taken| taken.count).sum::<u64>(),
                        gone.len() as u64
                    );
                    assert_eq!(
                        lost.iter()
                            .map(|taken| taken.before - taken.after)
                            .sum::<u64>(),
                        size
                    );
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

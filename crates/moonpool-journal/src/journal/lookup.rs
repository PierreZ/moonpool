//! Where a key lies: from memory, or from the hint file.
//!
//! The keydir names the stretch of a key in an extent, and no more. The
//! journal then [expands](crate::stretch::expand) that stretch. It keeps the
//! last few, because the next key asked for is mostly in the same one.

use std::collections::BTreeMap;
use std::ops::{Bound, RangeBounds, RangeInclusive};

use moonpool_assertions::reachable;
use moonpool_core::LocalStorageProvider;

use super::Journal;
use super::keydir::{Entries, Located, Sizes, Spot, entries_of, joined, key_of};
use crate::batch::{Batch, Write, holds_nothing};
use crate::extents::{Extents, StretchId};
use crate::format::{BLOCK_U64, Ident};
use crate::io::blocks_held;
use crate::key::Key;
use crate::recover::{Files, Place};
use crate::runs::{RUN_BYTES, RUN_GAP};
use crate::stretch::{Expanded, Named, expand};
use crate::{CommitError, OpenError, ReadError};

/// How many expanded stretches the journal keeps. With stretches of 32 KiB
/// and small entries, one takes some tens of KiB.
const KEPT: usize = 8;

/// What a batch takes out of the extents, read before the batch is written.
pub(super) struct Cuts<K> {
    /// What its writes take, without its floor.
    pub ranges: Vec<RangeInclusive<K>>,
    /// The bytes of each key in an extent that the batch or its floor cuts.
    /// A key whose hint record and entry are both lost has none.
    sizes: Sizes<K>,
}

impl<K: Key> Cuts<K> {
    pub(super) fn sizes(&self) -> impl Fn(&K) -> Option<u64> {
        |key| self.sizes.get(key).copied()
    }
}

/// Some keys, with the place of each: `None` for one that lost its hint record
/// and its entry.
type Places<K> = Vec<(K, Option<Located>)>;

impl<P: LocalStorageProvider, K: Key> Journal<P, K> {
    /// The stretch of the write `ident` of pair `file`.
    pub(super) fn stretch_of(&self, file: u64, ident: &Ident) -> StretchId {
        let pair = self.pairs.get(&file);
        (file, pair.map_or(0, |pair| pair.stretches.of(ident)))
    }

    /// Where the write after the last one of pair `number` would be: the next
    /// pair's header fences it, and the next batch goes there in the active
    /// one.
    pub(super) fn end_of(&self, number: u64) -> Place {
        let next = self.pairs.range(number + 1..).next();
        let (last_batch, hint_at, offset) = next.map_or(
            (self.last_batch, self.hint_end, self.data_end),
            |(_, next)| {
                let header = &next.header;
                debug_assert_eq!(header.prev, number, "pairs chain one to the next");
                (
                    header.prev_last_batch,
                    header.prev_hint_end,
                    header.prev_data_end,
                )
            },
        );
        Place {
            batch: last_batch + 1,
            index: 0,
            count: None,
            hint_at,
            offset,
            key_at: 0,
        }
    }

    /// The writes of `stretches` of pair `number`, each from its start to its end,
    /// whose data file holds `data_len` bytes.
    pub(super) async fn expand_stretches(
        &self,
        number: u64,
        stretches: &[(Place, Place)],
        data_len: u64,
    ) -> std::io::Result<Expanded> {
        let pair = &self.pairs[&number];
        let files = Files {
            data: &pair.data,
            data_len,
            hint: &pair.hint,
        };
        expand(files, stretches, self.tag).await
    }

    /// Keep the entries of `stretch`, and let the oldest ones go.
    pub(super) fn keep(&mut self, stretch: StretchId, entries: Entries<K>) {
        self.expanded.retain(|(known, _)| *known != stretch);
        self.expanded.truncate(KEPT - 1);
        self.expanded.push_front((stretch, entries));
    }

    /// Read the entries of the closed stretches `run` (not empty, in order, all
    /// of one pair): the ones of each, in the order of `run`.
    async fn read_stretches(
        &self,
        run: &[StretchId],
    ) -> std::io::Result<Vec<(StretchId, Entries<K>)>> {
        let number = run[0].0;
        let pair = &self.pairs[&number];
        let end = self.end_of(number);
        let bounds = run.iter().map(|(_, at)| pair.stretches.bounds(*at, end));
        let bounds: Vec<_> = bounds.collect();
        let data_len = blocks_held(&pair.data).await? * BLOCK_U64;
        let Expanded { writes, .. } = self.expand_stretches(number, &bounds, data_len).await?;
        let mut puts: BTreeMap<StretchId, Vec<(K, &Named)>> = BTreeMap::new();
        for named in &writes {
            if let Some(key) = key_of(named) {
                let of = self.stretch_of(number, &named.want.ident);
                puts.entry(of).or_default().push((key, named));
            }
        }
        let mut read = Vec::with_capacity(run.len());
        for stretch in run {
            let entries = entries_of(number, puts.remove(stretch).unwrap_or_default());
            read.push((*stretch, entries));
        }
        Ok(read)
    }

    /// How many of `wanted` (not empty, in order) to read with one call, from the
    /// first on: the ones that lie close behind each other in its pair and that
    /// memory does not keep. A stretch that nobody asks for can lie between two
    /// of them.
    fn run_of(&self, wanted: &[StretchId]) -> usize {
        let number = wanted[0].0;
        let stretches = &self.pairs[&number].stretches;
        let end = self.end_of(number);
        let (first, mut last) = stretches.bounds(wanted[0].1, end);
        let next = wanted[1..].iter().take_while(|&&stretch| {
            if stretch.0 != number || self.is_kept(stretch) {
                return false;
            }
            let (from, to) = stretches.bounds(stretch.1, end);
            let close =
                from.hint_at <= last.hint_at + RUN_GAP && to.hint_at - first.hint_at <= RUN_BYTES;
            last = to;
            close
        });
        1 + next.count()
    }

    /// Whether memory keeps the entries of `stretch`.
    fn is_kept(&self, stretch: StretchId) -> bool {
        self.expanded.iter().any(|(known, _)| *known == stretch)
    }

    /// The entries of the closed stretch `stretch`, with one for each of
    /// `wanted` that did not lose both its hint record and its entry.
    async fn entries(
        &mut self,
        stretch: StretchId,
        mut wanted: impl Iterator<Item = K>,
    ) -> std::io::Result<&Entries<K>> {
        // Memory may keep less: damage on the disk then shows at once.
        if moonpool_buggify::buggify!() {
            self.expanded.clear();
        }
        let known = self
            .expanded
            .iter()
            .position(|(known, _)| *known == stretch);
        // A key that was not there before gets one more try: bytes can read
        // wrong once and then right.
        let mut whole = false;
        if let Some(at) = known {
            reachable!("journal: a stretch that memory keeps answered again");
            let kept = self.expanded.remove(at).expect("found just now");
            whole = wanted.all(|key| kept.1.contains_key(&key));
            self.expanded.push_front(kept);
        }
        if !whole {
            for (stretch, entries) in self.read_stretches(&[stretch]).await? {
                self.keep(stretch, entries);
            }
        }
        let entries = &self.expanded[0].1;
        self.keydir.weigh(stretch, entries);
        Ok(entries)
    }

    /// Where the entry under `key` lies: `None` when nothing is live there.
    ///
    /// # Errors
    /// [`ReadError::DoubleFault`] when its hint record and its entry are both
    /// lost; [`ReadError::Io`] when the provider fails.
    pub(super) async fn locate(&mut self, key: &K) -> Result<Option<Located>, ReadError<K>> {
        let Some(spot) = self.keydir.spot(key) else {
            return Ok(None);
        };
        let at = self.locate_spot(key, spot).await?;
        let lost = || ReadError::DoubleFault { key: key.clone() };
        at.ok_or_else(lost).map(Some)
    }

    /// Where the entry under `key` lies, that the keydir found at `spot`:
    /// `None` when its hint record and its entry are both lost.
    async fn locate_spot(&mut self, key: &K, spot: Spot) -> std::io::Result<Option<Located>> {
        match spot {
            Spot::Exact(at) => Ok(Some(at)),
            Spot::In(stretch) => {
                let wanted = std::iter::once(key.clone());
                let entries = self.entries(stretch, wanted).await?;
                Ok(entries.get(key).copied())
            }
        }
    }

    /// The live keys of `range`, in order, until their entries take `limit`
    /// bytes, but at least the first one: where each lies, and the first key
    /// left out. A lost entry takes no bytes.
    pub(super) async fn locate_until(
        &mut self,
        range: &impl RangeBounds<K>,
        limit: u64,
    ) -> std::io::Result<(Places<K>, Option<K>)> {
        let mut located = Places::new();
        if holds_nothing(&(range.start_bound(), range.end_bound())) {
            return Ok((located, None));
        }
        let mut from = range.start_bound().cloned();
        let end = range.end_bound().cloned();
        let mut bytes = 0_u64;
        loop {
            // The keys that should fill the limit, and one more: it is the key
            // left out. Their sizes are not known yet, so another round may
            // have to follow.
            let mut round = Vec::new();
            let mut expected = bytes;
            while (round.is_empty() || expected <= limit)
                && let Some((key, spot, size)) = self.keydir.next_from(from.as_ref())
                && (Bound::Unbounded, end.as_ref()).contains(&key)
            {
                expected = expected.saturating_add(size);
                from = Bound::Excluded(key.clone());
                round.push((key, spot));
            }
            if round.is_empty() {
                return Ok((located, None));
            }
            for (key, at) in self.locate_all(round).await? {
                bytes = bytes.saturating_add(at.map_or(0, |at| at.ident.footprint()));
                if bytes > limit && !located.is_empty() {
                    return Ok((located, Some(key)));
                }
                located.push((key, at));
            }
        }
    }

    /// Where each key of `spots` lies. It expands each stretch once, whatever
    /// the order of the keys in the files, and stretches that lie close to each
    /// other together: a read of old keys that were written one by one goes
    /// through many of them.
    async fn locate_all(&mut self, spots: Vec<(K, Spot)>) -> std::io::Result<Places<K>> {
        let mut by_stretch: BTreeMap<StretchId, Vec<usize>> = BTreeMap::new();
        let mut places = Places::with_capacity(spots.len());
        for (index, (key, spot)) in spots.into_iter().enumerate() {
            let at = match spot {
                Spot::Exact(at) => Some(at),
                Spot::In(stretch) => {
                    by_stretch.entry(stretch).or_default().push(index);
                    None
                }
            };
            places.push((key, at));
        }
        let stretches: Vec<StretchId> = by_stretch.keys().copied().collect();
        let answer = |places: &mut Places<K>, stretch: StretchId, entries: &Entries<K>| {
            for index in &by_stretch[&stretch] {
                let (key, at) = &mut places[*index];
                *at = entries.get(key).copied();
            }
        };
        let mut left = &stretches[..];
        while let Some(&stretch) = left.first() {
            let mut run = 1;
            if self.is_kept(stretch) {
                let wanted = by_stretch[&stretch].iter();
                let keys: Vec<K> = wanted.map(|index| places[*index].0.clone()).collect();
                let entries = self.entries(stretch, keys.into_iter()).await?;
                answer(&mut places, stretch, entries);
            } else {
                // One read answers for all that it holds, also for the
                // stretches that memory has no room to keep.
                run = self.run_of(left);
                for (stretch, entries) in self.read_stretches(&left[..run]).await? {
                    answer(&mut places, stretch, &entries);
                    self.keydir.weigh(stretch, &entries);
                    self.keep(stretch, entries);
                }
            }
            left = &left[run..];
        }
        Ok(places)
    }

    /// The bytes of each key in an extent that `ranges` cut, and the keys
    /// there that lost their hint record and their entry.
    async fn sizes(&mut self, ranges: &[RangeInclusive<K>]) -> std::io::Result<(Sizes<K>, Vec<K>)> {
        let (mut sizes, mut lost) = (Sizes::new(), Vec::new());
        for (first, extent) in self.keydir.cut_by(ranges) {
            let keys = || Extents::keys_of(&first, &extent);
            let entries = self.entries(extent.stretch, keys()).await?;
            for key in keys() {
                match entries.get(&key) {
                    Some(at) => drop(sizes.insert(key, at.bytes())),
                    None => lost.push(key),
                }
            }
        }
        lost.sort_unstable();
        Ok((sizes, lost))
    }

    /// What `batch` and `floor` take out of the extents. This is the one part
    /// of a commit that reads, and it comes before every write: a lost key
    /// leaves the journal as it was. A failed read poisons it, as every failure
    /// of the storage in a commit does.
    ///
    /// # Errors
    /// [`CommitError::DoubleFault`] for a lost key that stays live beside one
    /// that the batch takes: a lost key that the batch writes again or clears
    /// is healed by it.
    pub(super) async fn cuts(
        &mut self,
        batch: &Batch<K>,
        floor: &K,
    ) -> Result<Cuts<K>, CommitError<K>> {
        if !self.keydir.is_sparse() {
            return Ok(Cuts {
                ranges: Vec::new(),
                sizes: Sizes::new(),
            });
        }
        let taken = batch.writes.iter().filter_map(|write| match write {
            Write::Put { key, .. } => Some(key.clone()..=key.clone()),
            Write::Clear { start, end, .. } => self.keydir.span((start.as_ref(), end.as_ref())),
        });
        let ranges = joined(taken.collect());
        let mut all = ranges.clone();
        all.extend(self.keydir.span((Bound::Unbounded, Bound::Excluded(floor))));
        let all = joined(all);
        let sizes = self.sizes(&all).await;
        let (sizes, lost) = sizes.map_err(|error| self.read_failed(error))?;
        let stays = |key: &K| !all.iter().any(|range| range.contains(key));
        match lost.into_iter().find(stays) {
            Some(key) => Err(CommitError::DoubleFault { key }),
            None => Ok(Cuts { ranges, sizes }),
        }
    }

    /// Mark the entry under `key`, found at `at`, as damaged. `None` when the
    /// keydir points at another write, else whether the damage is new.
    pub(super) async fn note_damaged(
        &mut self,
        key: &K,
        at: &Located,
    ) -> std::io::Result<Option<bool>> {
        let stretch = self.stretch_of(at.file, &at.ident);
        // A lost key beside it makes the bytes of the parts a guess, until an
        // expand finds that key again.
        let (mut sizes, _) = self.sizes(&[key.clone()..=key.clone()]).await?;
        sizes.insert(key.clone(), at.bytes());
        let size_of = |key: &K| sizes.get(key).copied();
        Ok(self.keydir.mark_damaged(key, (at, stretch), size_of))
    }

    /// Give each extent its bytes, at an open: its scan cut some, and knew
    /// only their sum.
    ///
    /// # Errors
    /// [`OpenError::DoubleFault`] when an entry that the scan just read is
    /// lost: it names the first write of its stretch.
    pub(super) async fn weigh(&mut self) -> Result<(), OpenError> {
        for stretch in self.keydir.guessed() {
            self.entries(stretch, std::iter::empty()).await?;
        }
        let Some((pair, at)) = self.keydir.guessed().first().copied() else {
            return Ok(());
        };
        let start = self.pairs[&pair].stretches.start(at);
        Err(OpenError::DoubleFault {
            batch: start.batch,
            index: start.index,
        })
    }
}

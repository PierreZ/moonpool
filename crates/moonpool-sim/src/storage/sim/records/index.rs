//! Where the records of one disk stand, kept from one read of the disk to
//! the next.
//!
//! A disk can hold many thousands of records, and the engine reads it after
//! each change of it. Nearly all of the records are *quiet*: whole, with no
//! damage, and nobody writes them. A quiet record takes part in a view only
//! through its shard, the files that it joins, and the older copies that it
//! replaces. [`DiskIndex`] keeps those facts for all of them, and names the
//! others, the *loud* ones. A view then looks at the loud records and at
//! those on the bytes that its fault changes
//! ([`RecordBook::view`](super::RecordBook::view)).
//!
//! The index follows the disk: it reads a file again when the version of the
//! file changed, and a record again when its places or its declaration did.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::{Declaration, Hits, Hypothesis, Joins, Place, RecordBook, SeenDeclarations};
use crate::storage::image::FileImage;
use crate::storage::keys::{KeyMap, split_key};
use crate::storage::sim::kept::Version;

/// One file of a disk, as a view reads it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DiskFile<'a> {
    pub(crate) path: &'a str,
    pub(crate) version: Version,
    pub(crate) image: &'a FileImage,
}

/// The records of one disk, with the keys as they are now and as of the last
/// sync.
#[derive(Debug, Default)]
pub(crate) struct DiskIndex {
    /// How far the index followed the changes of the declarations.
    followed: Followed,
    files: BTreeMap<Arc<str>, IndexedFile>,
    now: Side,
    synced: Side,
}

/// A point in the list of the changed declarations
/// ([`Declarations::log`](super::Declarations)).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Followed {
    /// The number of times the list started again.
    pub(super) epoch: u64,
    /// The entries of the list before this point.
    pub(super) entries: usize,
}

#[derive(Debug)]
struct IndexedFile {
    version: Version,
    now: Arc<Vec<Place>>,
    synced: Arc<Vec<Place>>,
}

/// The records that one reading of the keys shows.
#[derive(Debug, Default)]
pub(super) struct Side {
    records: BTreeMap<u64, Shown>,
    loud: BTreeSet<u64>,
    /// The declarations of each identifier.
    by_id: BTreeMap<u64, BTreeSet<u64>>,
    /// For each file, the shards of its quiet records, with their count.
    shards: BTreeMap<Arc<str>, BTreeMap<Arc<str>, usize>>,
    /// The files that quiet records join, two by two, with their count.
    pairs: BTreeMap<(Arc<str>, Arc<str>), usize>,
}

/// One declaration on a disk.
#[derive(Debug, Default)]
struct Shown {
    /// Its locations with a key there, each with the file that holds it.
    places: Vec<(Arc<str>, Place)>,
    quiet: bool,
}

/// The declarations that a view looks at, each with its places.
pub(super) type Looked<'a> = BTreeMap<u64, Vec<(&'a str, Place)>>;

/// The places of `map`, a map of the keys of `image`, in the order of the
/// declarations.
fn places_of(book: &RecordBook, image: &FileImage, map: &KeyMap) -> Vec<Place> {
    let places = map.runs().filter_map(|(bytes, key)| {
        book.place_of(&bytes, key, image.damage_overlaps(bytes.clone()))
    });
    let holes = map.open_holes().map(|(_, key)| Place::of_hole(key));
    SeenDeclarations::new(places.chain(holes).collect()).0
}

/// Count one more under `name`, or one less. A count of zero goes.
fn count<K: Ord + Clone>(counts: &mut BTreeMap<K, usize>, name: &K, more: bool) {
    let now = counts.get(name).copied().unwrap_or(0);
    match if more { now + 1 } else { now.saturating_sub(1) } {
        0 => counts.remove(name),
        now => counts.insert(name.clone(), now),
    };
}

/// The files of `places`, each once.
fn files_of(places: &[(Arc<str>, Place)]) -> impl Iterator<Item = &Arc<str>> {
    let is_first =
        |at: usize, path: &Arc<str>| places[..at].iter().all(|(before, _)| before != path);
    (places.iter().enumerate())
        .filter(move |(at, (path, _))| is_first(*at, path))
        .map(|(_, (path, _))| path)
}

impl Side {
    /// The file `path` shows `new` in place of `old`: both in order. Adds to
    /// `touched` the declarations that this changes.
    fn replace(
        &mut self,
        book: &RecordBook,
        path: &Arc<str>,
        (old, new): (&[Place], &[Place]),
        touched: &mut BTreeSet<u64>,
    ) {
        let (mut old, mut new) = (old.iter().peekable(), new.iter().peekable());
        let at = |place: Option<&&Place>| place.map(|place| (place.number, place.index));
        loop {
            // A place that is not there comes after each one that is.
            let (gone, come) = match (at(old.peek()), at(new.peek())) {
                (None, None) => break,
                (Some(a), Some(b)) if a == b => (old.next(), new.next()),
                (Some(a), Some(b)) if a > b => (None, new.next()),
                (Some(_), _) => (old.next(), None),
                (None, Some(_)) => (None, new.next()),
            };
            let Some(number) = gone.or(come).map(|place| place.number) else {
                break;
            };
            if gone == come {
                continue;
            }
            self.uncount(book, number);
            let shown = self.records.entry(number).or_default();
            if let Some(gone) = gone {
                shown
                    .places
                    .retain(|(at, place)| at != path || place.index != gone.index);
            }
            if let Some(come) = come {
                shown.places.push((Arc::clone(path), *come));
            }
            touched.insert(number);
        }
    }

    /// Read the declaration `number` again: is it quiet, or loud?
    fn settle(&mut self, book: &RecordBook, number: u64) {
        self.uncount(book, number);
        let Some(shown) = self.records.get_mut(&number) else {
            return;
        };
        let declaration = book.declarations.get(&number);
        let Some(declaration) = declaration.filter(|_| !shown.places.is_empty()) else {
            self.records.remove(&number);
            self.loud.remove(&number);
            if let Some(declaration) = declaration
                && let Some(numbers) = self.by_id.get_mut(&declaration.id)
            {
                numbers.remove(&number);
                if numbers.is_empty() {
                    self.by_id.remove(&declaration.id);
                }
            }
            return;
        };
        self.by_id.entry(declaration.id).or_default().insert(number);
        shown.quiet = book.is_quiet(number, declaration, &shown.places);
        if shown.quiet {
            self.loud.remove(&number);
            self.count(declaration, number, true);
        } else {
            self.loud.insert(number);
        }
    }

    /// Take the declaration `number` out of the counts of the quiet ones.
    fn uncount(&mut self, book: &RecordBook, number: u64) {
        let quiet = self.records.get_mut(&number);
        if quiet.is_some_and(|shown| std::mem::take(&mut shown.quiet))
            && let Some(declaration) = book.declarations.get(&number)
        {
            self.count(declaration, number, false);
        }
    }

    /// Count the quiet `declaration`, or no longer.
    fn count(&mut self, declaration: &Declaration, number: u64, more: bool) {
        let Some(shown) = self.records.get(&number) else {
            return;
        };
        for path in files_of(&shown.places) {
            let shards = self.shards.entry(Arc::clone(path)).or_default();
            count(shards, &declaration.shard, more);
            if shards.is_empty() {
                self.shards.remove(path);
            }
        }
        if let Joins::Two(first, other) = declaration.joins() {
            count(
                &mut self.pairs,
                &(Arc::clone(first), Arc::clone(other)),
                more,
            );
        }
    }

    /// The declarations that `fault` can show other than quiet, each with its
    /// places under the fault: the loud ones, those on the bytes that it
    /// changes, and the other copies of a record that one of them shows
    /// damaged.
    pub(super) fn looked<'a>(
        &'a self,
        book: &RecordBook,
        files: &[DiskFile<'a>],
        fault: &Hypothesis,
    ) -> Looked<'a> {
        let mut numbers = self.loud.clone();
        numbers.extend(fault.torn.iter().filter(|n| self.records.contains_key(n)));
        let mut hits: BTreeMap<&str, Hits> = BTreeMap::new();
        // The places in the file of the write that the fault rides on.
        let mut rewritten: Option<(&str, Looked<'a>)> = None;
        for file in files {
            let struck = Hits::on(file.path, &fault.damage);
            let held = fault.keys_of(file.image);
            for hit in &struck.0 {
                numbers.extend(held.touching(hit.clone()).map(|(_, key)| split_key(key).0));
            }
            if let Some(rekey) = fault.rekey.as_ref().filter(|by| by.path == file.path) {
                let mut changed: BTreeSet<u64> = held
                    .touching(rekey.bytes.clone())
                    .chain(rekey.keys.iter().cloned())
                    .chain(held.open_holes())
                    .map(|(_, key)| split_key(key).0)
                    .collect();
                changed.retain(|number| book.declarations.contains_key(number));
                let mut places: Looked<'a> = changed.iter().map(|n| (*n, Vec::new())).collect();
                for (bytes, key) in fault.runs_of(file.path, file.image) {
                    if let Some(places) = places.get_mut(&split_key(key).0) {
                        let damaged =
                            file.image.damage_overlaps(bytes.clone()) || struck.overlaps(&bytes);
                        places.extend(
                            book.place_of(&bytes, key, damaged)
                                .map(|place| (file.path, place)),
                        );
                    }
                }
                for (_, key) in fault.holes_of(file.path, file.image) {
                    if let Some(places) = places.get_mut(&split_key(key).0) {
                        places.push((file.path, Place::of_hole(key)));
                    }
                }
                numbers.extend(changed);
                rewritten = Some((file.path, places));
            }
            if !struck.0.is_empty() {
                hits.insert(file.path, struck);
            }
        }
        let images: BTreeMap<&str, &FileImage> =
            files.iter().map(|file| (file.path, file.image)).collect();
        let under_fault = |number: u64| {
            let changed = rewritten
                .as_ref()
                .and_then(|(path, places)| Some((*path, places.get(&number)?)));
            let shown = self.records.get(&number);
            let mut places: Vec<(&'a str, Place)> = shown
                .into_iter()
                .flat_map(|shown| &shown.places)
                .filter(|(path, _)| changed.is_none_or(|(rewritten, _)| rewritten != &**path))
                .map(|(path, place)| {
                    let mut place = *place;
                    if let Some(hits) = hits.get(&**path)
                        && let Some(image) = images.get(&**path)
                    {
                        place.damaged |= place.is_hit(fault.keys_of(image), hits);
                    }
                    (&**path, place)
                })
                .collect();
            places.extend(changed.into_iter().flat_map(|(_, places)| places));
            places
        };
        let mut looked: Looked<'a> = numbers.iter().map(|n| (*n, under_fault(*n))).collect();
        // The last copy of a record is the one that counts, so a damaged one
        // needs the others.
        let hurt: BTreeSet<u64> = looked
            .iter()
            .filter_map(|(number, places)| {
                let declaration = book.declarations.get(number)?;
                let damaged = places.iter().any(|(_, place)| place.damaged);
                (damaged || declaration.has_hole()).then_some(declaration.id)
            })
            .collect();
        for number in hurt.iter().filter_map(|id| self.by_id.get(id)).flatten() {
            looked
                .entry(*number)
                .or_insert_with(|| under_fault(*number));
        }
        looked
    }

    /// The quiet declarations in `looked`, which the counts hold too.
    fn quiet_among<'s>(
        &'s self,
        book: &'s RecordBook,
        looked: &'s Looked<'_>,
    ) -> impl Iterator<Item = (&'s Shown, &'s Declaration)> {
        looked.keys().filter_map(|number| {
            let shown = self.records.get(number).filter(|shown| shown.quiet)?;
            Some((shown, book.declarations.get(number)?))
        })
    }

    /// For each file, the shards of the quiet records there that are not in
    /// `looked`.
    pub(super) fn quiet_shards(
        &self,
        book: &RecordBook,
        looked: &Looked<'_>,
    ) -> Vec<(&str, BTreeSet<Arc<str>>)> {
        let mut seen: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        for (shown, declaration) in self.quiet_among(book, looked) {
            for path in files_of(&shown.places) {
                *seen.entry((path, &declaration.shard)).or_default() += 1;
            }
        }
        let is_left = |path: &str, shard: &str, count: usize| {
            count > seen.get(&(path, shard)).copied().unwrap_or(0)
        };
        self.shards
            .iter()
            .map(|(path, shards)| {
                let shards = shards
                    .iter()
                    .filter(|(shard, count)| is_left(path, shard, **count))
                    .map(|(shard, _)| Arc::clone(shard));
                (&**path, shards.collect())
            })
            .collect()
    }

    /// The files that the quiet records that are not in `looked` join, two by
    /// two.
    pub(super) fn quiet_pairs(
        &self,
        book: &RecordBook,
        looked: &Looked<'_>,
    ) -> impl Iterator<Item = (&str, &str)> {
        let mut seen: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        for (_, declaration) in self.quiet_among(book, looked) {
            if let Joins::Two(first, other) = declaration.joins() {
                *seen.entry((first, other)).or_default() += 1;
            }
        }
        let pairs = self.pairs.iter().filter(|((first, other), count)| {
            **count > seen.get(&(&**first, &**other)).copied().unwrap_or(0)
        });
        let pairs: Vec<(&str, &str)> = pairs.map(|((a, b), _)| (&**a, &**b)).collect();
        pairs.into_iter()
    }
}

/// Every declaration on the disk that `files` make up, each with its places
/// under `fault`. It reads every key of the disk and takes no index, so it is
/// what the answer of an index is checked against.
pub(super) fn look_at_all<'a>(
    book: &RecordBook,
    files: &[DiskFile<'a>],
    fault: &Hypothesis,
) -> Looked<'a> {
    let mut looked = Looked::new();
    for file in files {
        let struck = Hits::on(file.path, &fault.damage);
        for (bytes, key) in fault.runs_of(file.path, file.image) {
            let damaged = file.image.damage_overlaps(bytes.clone()) || struck.overlaps(&bytes);
            if let Some(place) = book.place_of(&bytes, key, damaged) {
                let places = looked.entry(place.number).or_default();
                places.push((file.path, place));
            }
        }
        for (_, key) in fault.holes_of(file.path, file.image) {
            let place = Place::of_hole(key);
            let places = looked.entry(place.number).or_default();
            places.push((file.path, place));
        }
    }
    looked
}

impl DiskIndex {
    /// Follow the disk to what `files`, all of its files, hold now.
    pub(crate) fn follow(&mut self, book: &RecordBook, files: &[DiskFile<'_>]) {
        let log = &book.declarations.log;
        let end = Followed {
            epoch: book.declarations.epoch,
            entries: log.len(),
        };
        if self.followed.epoch != end.epoch {
            *self = Self::default();
        }
        // An index with no file reads them all below.
        let changed: BTreeSet<u64> = if self.files.is_empty() {
            BTreeSet::new()
        } else {
            log[self.followed.entries..].iter().copied().collect()
        };
        self.followed = end;
        let mut touched = [BTreeSet::new(), BTreeSet::new()];
        let paths: BTreeSet<&str> = files.iter().map(|file| file.path).collect();
        let gone: Vec<Arc<str>> = (self.files.keys())
            .filter(|path| !paths.contains(&***path))
            .cloned()
            .collect();
        for path in gone {
            self.read(book, &path, None, &mut touched);
        }
        for file in files {
            let known = self.files.get_key_value(file.path);
            if known.is_some_and(|(_, known)| known.version == file.version) {
                continue;
            }
            let path = known.map_or_else(|| file.path.into(), |(path, _)| Arc::clone(path));
            self.read(book, &path, Some(file), &mut touched);
        }
        for (side, mut numbers) in [&mut self.now, &mut self.synced].into_iter().zip(touched) {
            numbers.extend(&changed);
            for number in numbers {
                side.settle(book, number);
            }
        }
    }

    /// Read `file`, now at `path`, or forget the one that was there.
    fn read(
        &mut self,
        book: &RecordBook,
        path: &Arc<str>,
        file: Option<&DiskFile<'_>>,
        touched: &mut [BTreeSet<u64>; 2],
    ) {
        let new = file.map(|DiskFile { version, image, .. }| {
            let now = Arc::new(places_of(book, image, image.keys()));
            let synced = if image.keys() == image.durable_keys() {
                Arc::clone(&now)
            } else {
                Arc::new(places_of(book, image, image.durable_keys()))
            };
            IndexedFile {
                version: *version,
                now,
                synced,
            }
        });
        let old = self.files.remove(path);
        let none: &[Place] = &[];
        let [in_now, in_synced] = touched;
        let of_now = |file: &Option<IndexedFile>| file.as_ref().map(|file| Arc::clone(&file.now));
        let of_synced =
            |file: &Option<IndexedFile>| file.as_ref().map(|file| Arc::clone(&file.synced));
        for (side, old, new, touched) in [
            (&mut self.now, of_now(&old), of_now(&new), in_now),
            (
                &mut self.synced,
                of_synced(&old),
                of_synced(&new),
                in_synced,
            ),
        ] {
            let old = old.as_ref().map_or(none, |places| places.as_slice());
            let new = new.as_ref().map_or(none, |places| places.as_slice());
            side.replace(book, path, (old, new), touched);
        }
        if let Some(new) = new {
            self.files.insert(Arc::clone(path), new);
        }
    }

    /// The records as `fault` reads the disk: with the keys of the last sync
    /// or with those of now.
    pub(super) fn side(&self, fault: &Hypothesis) -> &Side {
        if fault.durable {
            &self.synced
        } else {
            &self.now
        }
    }

    /// The shards of the records with a key in the file at `path`.
    pub(crate) fn shards_in(&self, book: &RecordBook, path: &str) -> BTreeSet<Arc<str>> {
        let quiet = self
            .now
            .shards
            .get(path)
            .into_iter()
            .flat_map(BTreeMap::keys);
        let loud = self.now.loud.iter().filter_map(|number| {
            let shown = self.now.records.get(number)?;
            let holds = shown.places.iter().any(|(at, _)| **at == *path);
            holds.then(|| Some(&book.declarations.get(number)?.shard))?
        });
        quiet.chain(loud).cloned().collect()
    }
}

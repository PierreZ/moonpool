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

use super::{
    Carried, Declaration, Hits, Hypothesis, Joins, Place, RecordBook, SeenDeclarations,
    directory_of,
};
use crate::storage::image::FileImage;
use crate::storage::keys::{Key, KeyMap, split_key};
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
    /// The sums of `shards` over the files of each directory. A disk has many
    /// files and few directories.
    in_directories: BTreeMap<Arc<str>, BTreeMap<Arc<str>, usize>>,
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

/// Count one more `shard` at `place`, or one less.
fn count_shard(
    shards: &mut BTreeMap<Arc<str>, BTreeMap<Arc<str>, usize>>,
    place: &str,
    shard: &Arc<str>,
    more: bool,
) {
    if !shards.contains_key(place) {
        shards.insert(place.into(), BTreeMap::new());
    }
    if let Some(counts) = shards.get_mut(place) {
        count(counts, shard, more);
        if counts.is_empty() {
            shards.remove(place);
        }
    }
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
            count_shard(&mut self.shards, path, &declaration.shard, more);
            let directory = directory_of(path);
            count_shard(
                &mut self.in_directories,
                directory,
                &declaration.shard,
                more,
            );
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
        let struck = Hits::by_file(&fault.damage);
        // The keys on the bytes that the fault damages, in each file.
        let mut hit: BTreeMap<&str, BTreeSet<Key>> = BTreeMap::new();
        // The places in the file of the write that the fault rides on.
        let mut rewritten: Option<(&str, Looked<'a>)> = None;
        for file in files {
            let held = fault.keys_of(file.image);
            let struck = struck.get(file.path);
            if let Some(struck) = struck {
                let ranges = struck.0.iter();
                let keys = ranges.flat_map(|bytes| held.touching(bytes.clone()));
                let keys: BTreeSet<Key> = keys.map(|(_, key)| key).collect();
                numbers.extend(keys.iter().map(|key| split_key(*key).0));
                hit.insert(file.path, keys);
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
                        let damaged = file.image.damage_overlaps(bytes.clone())
                            || struck.is_some_and(|struck| struck.overlaps(&bytes));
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
        }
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
                    // The key can stand on bytes outside the location too: a
                    // record that is written again shorter keeps its key on
                    // the old bytes.
                    let hit = hit.get(&**path);
                    place.damaged |= hit.is_some_and(|keys| keys.contains(&place.key()));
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
                let holed = declaration.has_hole() || declaration.repairs_hole;
                (damaged || holed).then_some(declaration.id)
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

    /// For each directory, the shards of the quiet records in its files that
    /// are not in `looked`.
    pub(super) fn quiet_shards(
        &self,
        book: &RecordBook,
        looked: &Looked<'_>,
    ) -> Vec<(&str, BTreeSet<Arc<str>>)> {
        let mut seen: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        for (shown, declaration) in self.quiet_among(book, looked) {
            for path in files_of(&shown.places) {
                *seen
                    .entry((directory_of(path), &declaration.shard))
                    .or_default() += 1;
            }
        }
        let is_left = |directory: &str, shard: &str, count: usize| {
            count > seen.get(&(directory, shard)).copied().unwrap_or(0)
        };
        self.in_directories
            .iter()
            .map(|(directory, shards)| {
                let shards = shards
                    .iter()
                    .filter(|(shard, count)| is_left(directory, shard, **count))
                    .map(|(shard, _)| Arc::clone(shard));
                (&**directory, shards.collect())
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
    let struck = Hits::by_file(&fault.damage);
    for file in files {
        let struck = struck.get(file.path);
        for (bytes, key) in fault.runs_of(file.path, file.image) {
            let damaged = file.image.damage_overlaps(bytes.clone())
                || struck.is_some_and(|struck| struck.overlaps(&bytes));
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
        for (path, file) in self.changed_files(files) {
            self.read(book, &path, file, &mut touched);
        }
        for (side, mut numbers) in [&mut self.now, &mut self.synced].into_iter().zip(touched) {
            numbers.extend(&changed);
            for number in numbers {
                side.settle(book, number);
            }
        }
    }

    /// The files to read again, and those that are gone. Both lists are in the
    /// order of the paths, so one walk over the two finds them.
    fn changed_files<'f, 'a>(
        &self,
        files: &'f [DiskFile<'a>],
    ) -> Vec<(Arc<str>, Option<&'f DiskFile<'a>>)> {
        let mut changed = Vec::new();
        let mut known = self.files.iter().peekable();
        for file in files {
            while let Some((gone, _)) = known.next_if(|(path, _)| &***path < file.path) {
                changed.push((Arc::clone(gone), None));
            }
            match known.next_if(|(path, _)| &***path == file.path) {
                Some((_, known)) if known.version == file.version => {}
                Some((path, _)) => changed.push((Arc::clone(path), Some(file))),
                None => changed.push((file.path.into(), Some(file))),
            }
        }
        changed.extend(known.map(|(gone, _)| (Arc::clone(gone), None)));
        changed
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

    /// How many bytes of each location of the declarations carry its key now.
    /// With `only`, of the records with one of its identifiers.
    pub(super) fn carried(&self, only: Option<&BTreeSet<u64>>) -> Carried {
        let numbers: Vec<u64> = match only {
            Some(ids) => (ids.iter().filter_map(|id| self.now.by_id.get(id)))
                .flatten()
                .copied()
                .collect(),
            None => self.now.records.keys().copied().collect(),
        };
        let mut carried = Carried::new();
        for number in numbers {
            let shown = self.now.records.get(&number);
            for (_, place) in shown.into_iter().flat_map(|shown| &shown.places) {
                let locations = carried.entry(number).or_default();
                *locations.entry(place.index).or_default() += place.carried;
            }
        }
        carried
    }

    /// The shards of the records with a key in a file that `counts`.
    pub(crate) fn shards_in(
        &self,
        book: &RecordBook,
        counts: impl Fn(&str) -> bool,
    ) -> BTreeSet<Arc<str>> {
        let mut shards = BTreeSet::new();
        for (path, quiet) in &self.now.shards {
            // Nearly every file adds nothing new.
            if quiet.keys().any(|shard| !shards.contains(shard)) && counts(path) {
                shards.extend(quiet.keys().cloned());
            }
        }
        for number in &self.now.loud {
            if let (Some(shown), Some(declaration)) =
                (self.now.records.get(number), book.declarations.get(number))
                && !shards.contains(&declaration.shard)
                && shown.places.iter().any(|(path, _)| counts(path))
            {
                shards.insert(Arc::clone(&declaration.shard));
            }
        }
        shards
    }
}

//! The storage side of the fault engine: what each disk shows for the
//! copies of each shard, and the judgement of every storage fault.
//!
//! The disk shows a machine's copies through the record book
//! ([`records`](super::records)): the records the code declared with
//! `record!`, whose keys live on the bytes. A damaged location costs its
//! record; damage on bytes with no key costs the whole copy of the shards
//! keyed in its directory, or of every shard on the machine when the
//! directory holds no key. A machine whose code declares no record has no
//! key at all, so its copy of each shard is its whole disk. A failed disk
//! costs every copy; a file that lost its directory entry in a crash is
//! damage with no key in its directory.
//!
//! A copy is **dirty** when a crash could tear it: the disk as it would be
//! if every sector not synced, and every file whose directory entry is not
//! synced, were lost.
//!
//! Every storage fault that can land on a disk is priced as the difference
//! it makes to that view ([`Hypothesis`]), and lands only when the rule
//! allows each copy it costs.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::ops::Range;
use std::sync::Arc;

use super::engine::parent_directory;
use super::records::{Holes, Hypothesis, RecordView, Rekey, directory_of, gaps_in, subtract};
use super::state::{FileId, FileState, HandleId, LostEntry, Name, StorageState, Unsaid, Wait};
use crate::engine::{Aim, Fault, Quorum, Refusal, Span};
use crate::runner::shard::CopyMarks;
use crate::storage::faults::{normalize_path, normalized};
use crate::storage::image::FileImage;
use crate::storage::keys::{Key, KeyMap, split_key};

impl StorageState {
    /// What `ip`'s disk shows now: the shards whose whole copy is damaged
    /// or could be torn by a crash, and for the others the records lost or
    /// at risk on their own.
    pub(crate) fn copy_marks(&self, ip: IpAddr) -> CopyMarks {
        let machine = self.machine_shards(ip);
        let mut marks = CopyMarks::default();
        if machine.is_empty() {
            return marks;
        }
        let keyed: BTreeSet<Arc<str>> = self.with_index(ip, |_, index| {
            index.shards_in(&self.records, |path| !self.is_given_up(ip, path))
        });
        if self.kept.is_checked() {
            let read: BTreeSet<Arc<str>> = self
                .images_of(ip)
                .filter(|(path, _, _)| !self.is_given_up(ip, path))
                .flat_map(|(_, _, image)| self.records.shards_keyed_in(image))
                .collect();
            assert_eq!(keyed, read, "the index of the disk of {ip} is old");
        }
        marks.keyed = keyed
            .into_iter()
            .chain(
                self.claimed_files(ip)
                    .into_iter()
                    .filter(|(path, _)| !self.is_given_up(ip, path))
                    .map(|(_, shard)| shard),
            )
            .map(|shard| shard.to_string())
            .filter(|shard| machine.contains(shard))
            .collect();
        let now = self.disk_now(ip);
        let (view, seen) = self.read_records(ip, &now);
        let (whole, records) = self.costs_on(ip, &view, &machine);
        marks.ruined = whole
            .iter()
            .filter(|shard| view.ruined.iter().any(|ruined| **ruined == ***shard))
            .cloned()
            .collect();
        if self.failed_disks.contains(&ip) {
            // No copy answers until the reboot that ends the failure. A copy
            // with nothing to rebuild it from is still ruined after it.
            marks.damaged = machine.iter().cloned().collect();
        } else {
            marks.damaged = whole;
            if self.records.may_hold_holes(ip) {
                marks.holed = self.lost_to_holes(ip, &now, &machine, (&marks.damaged, &records));
            }
            for (shard, lost) in records {
                let marks = marks.records.entry(shard).or_default();
                marks.damaged = lost.ids;
                marks.damaged_spans = lost.spans;
            }
        }
        // A sector the crash tears keeps the keys of the last sync when it
        // keeps its old bytes, and takes the keys of the write it held when
        // it loses its bytes, is shorn or keeps a latent fault
        // (`FileImage::crash`): the crash costs the worse of the two.
        let lost = now.lost.len();
        // A crash can also undo a shrink. The damage that the shrink cut
        // off comes back then, with the keys of the last sync.
        let cut_off = self.damage_cut_off(ip);
        // A name that is not durable may go or stay: both are priced.
        let fresh = self.has_fresh_name(ip);
        let kept: &[bool] = if fresh { &[false, true] } else { &[false] };
        let mut torn = RecordView::default();
        for names_kept in kept {
            let mut crash = self.disk_after_crash(ip, now.clone(), *names_kept);
            self.land_in_flight(ip, &mut crash);
            // A crash that changes nothing shows the same view again.
            if !fresh
                && crash.damage.is_empty()
                && crash.lost.len() == lost
                && cut_off.is_empty()
                && !self.records.crash_cuts_any(&seen)
                && self.exposed_by_units(ip, true, true).is_empty()
                && self
                    .cut_files_of(ip, &crash)
                    .is_subset(&self.cut_files_of(ip, &now))
                && self.is_as_synced(ip)
            {
                // Every test of the crate checks the rule. A campaign does
                // not pay for the reads that it saves.
                #[cfg(test)]
                for crash in [&crash, &self.with_new_keys(ip, &crash)] {
                    assert_eq!(self.record_view(ip, crash), view, "a quiet disk of {ip}");
                }
                return marks;
            }
            for after in &self.both_keys(ip, crash, &cut_off) {
                torn = torn.join(&self.record_view(ip, after).beyond(&view));
            }
        }
        let (whole, records) = self.costs_on(ip, &torn, &machine);
        marks.dirty = whole;
        for (shard, lost) in records {
            let marks = marks.records.entry(shard).or_default();
            marks.dirty = lost.ids;
            marks.dirty_spans = lost.spans;
        }
        marks
    }

    /// Whether the code of `ip` gave up the store that `path` is a file of
    /// (`record::give_up`).
    fn is_given_up(&self, ip: IpAddr, path: &str) -> bool {
        self.given_up
            .get(&ip)
            .filter(|directories| !directories.is_empty())
            .is_some_and(|directories| directories.contains(directory_of(&normalized(path))))
    }

    /// The directories of `ip` that hold records or claims only in what a
    /// store left behind when the code gave it up (the files `given_up`), when
    /// `fault` lands: a new file there belongs to no store yet.
    pub(super) fn left_directories(
        &self,
        ip: IpAddr,
        given_up: &BTreeSet<String>,
        fault: &Hypothesis,
    ) -> BTreeSet<String> {
        let mut left: BTreeSet<String> = given_up
            .iter()
            .map(|path| directory_of(path).to_string())
            .chain(self.given_up.get(&ip).into_iter().flatten().cloned())
            .collect();
        if left.is_empty() {
            return left;
        }
        let in_use = self
            .path_to_file
            .range((ip, String::new())..)
            .take_while(|((owner, _), _)| *owner == ip)
            .filter(|((_, path), _)| !given_up.contains(path) && !self.is_given_up(ip, path));
        for ((_, path), file_id) in in_use {
            let holds = self.files.get(file_id).is_some_and(|file| {
                let runs = fault.runs_of(path, &file.image);
                runs.iter().any(|(_, key)| self.records.names_shard(*key))
            });
            if holds || self.claims_of(ip, path).iter().any(|by| !by.is_empty()) {
                left.remove(directory_of(path));
            }
        }
        left
    }

    /// Whether the directory of `path` on `ip` is a store: it holds a record
    /// of a shard or a claim that no crash can take away. A claim for a family
    /// counts also while the machine is in no shard of it. The file at `path`
    /// counts with `keys`.
    ///
    /// The files that a store left behind when the code gave it up
    /// (`record::give_up`) make no store, also when the code opens one again:
    /// nobody reads around damage in a new file beside them, until the code
    /// declares a record or claims a file there.
    ///
    /// One name must show it before and after a crash: a crash decides each
    /// name alone, so a record on the disk under one name and in the cache
    /// under another can both go. The two files of the name can differ, as
    /// after a rename over the old file.
    fn is_in_store(&self, ip: IpAddr, path: &str, keys: Keys) -> bool {
        let path = normalize_path(path);
        let directory = directory_of(&path);
        if self.is_given_up(ip, &path) {
            return false;
        }
        let names_shard = |key: Key| self.records.names_shard(key);
        let is_left = |file_id: &FileId| self.files.get(file_id).is_none_or(|file| file.given_up);
        let is_synced = |file_id: &FileId| {
            self.files.get(file_id).is_some_and(|file| {
                let mut runs = file.image.durable_keys().runs();
                runs.any(|(_, key)| names_shard(key))
            })
        };
        let is_seen = |other: &str, file_id: &FileId| {
            let keys = if *other == path { keys } else { Keys::Now };
            self.files.get(file_id).is_some_and(|file| {
                let runs = keys_with(file, other, keys);
                runs.iter().any(|(_, key)| names_shard(*key))
            })
        };
        // The names below a directory stand together.
        let below = match directory {
            "" => String::new(),
            directory => format!("{directory}/"),
        };
        self.path_to_file
            .range((ip, below.clone())..)
            .take_while(|(name, _)| name.0 == ip && name.1.starts_with(&below))
            .filter(|(name, _)| directory_of(&name.1) == directory)
            .any(|(name, seen)| {
                let Some(on_disk) = self.durable_paths.get(name) else {
                    return false;
                };
                if is_left(seen) || is_left(on_disk) {
                    return false;
                }
                let mut claims = self.claims_of(ip, &name.1).into_iter();
                claims.any(|by| !by.is_empty())
                    || (is_seen(&name.1, seen) && is_synced(seen) && is_synced(on_disk))
            })
    }

    /// Whether the file at `path`, that the program sees there with `keys`,
    /// is in a store under each of its names. A crash that takes half of a
    /// rename back leaves a file with two names, and it can bring back a name
    /// that is only on the disk.
    fn is_all_in_store(&self, ip: IpAddr, path: &str, file_id: FileId, keys: Keys) -> bool {
        self.is_in_store(ip, path, keys)
            && [&self.path_to_file, &self.durable_paths]
                .into_iter()
                .all(|names| {
                    names
                        .range((ip, String::new())..)
                        .take_while(|((owner, _), _)| *owner == ip)
                        .filter(|((_, name), other)| **other == file_id && name != path)
                        .all(|((_, name), _)| self.is_in_store(ip, name, Keys::Now))
                })
    }

    /// The sectors of `ranges` that a fault strikes in a file of no store:
    /// they hold bytes with no key, in a directory that is no store, when the
    /// file has `keys`. None on a machine that no shard names: a fault there
    /// is free, and stays free.
    ///
    /// The price of a fault and the mark that it leaves
    /// ([`note_strike`](Self::note_strike)) both come from this answer, read
    /// before the fault changes the disk.
    pub(super) fn struck_by(
        &self,
        ip: IpAddr,
        path: &str,
        ranges: &[Range<u64>],
        keys: Keys,
    ) -> BTreeSet<u64> {
        let path = &normalize_path(path);
        let Some((file_id, file)) = self
            .path_to_file
            .get(&(ip, path.clone()))
            .and_then(|file_id| Some((*file_id, self.files.get(file_id)?)))
            .filter(|(_, file)| !file.given_up)
        else {
            return BTreeSet::new();
        };
        if self.machine_shards(ip).is_empty() || self.is_all_in_store(ip, path, file_id, keys) {
            return BTreeSet::new();
        }
        let size = crate::storage::SECTOR_SIZE as u64;
        let keyed = keys_with(file, path, keys);
        ranges
            .iter()
            .flat_map(|bytes| gaps_in(&keyed, bytes.clone()).collect::<Vec<_>>())
            .flat_map(|gap| gap.start / size..gap.end.div_ceil(size))
            .collect()
    }

    /// Whether `fault` strikes a file of no store: the keys are those that
    /// the fault leaves.
    fn strikes(&self, ip: IpAddr, fault: &Hypothesis) -> bool {
        let keys = match &fault.rekey {
            Some(rekey) => Keys::Written(rekey),
            None if fault.durable => Keys::Synced,
            None => Keys::Now,
        };
        fault.damage.iter().any(|(path, bytes)| {
            let bytes = std::slice::from_ref(bytes);
            !self.struck_by(ip, path, bytes, keys).is_empty()
        })
    }

    /// The sectors that a fault that lands now strikes
    /// ([`struck_by`](Self::struck_by)). What it damages is new, so the
    /// strikes that the code repaired since are forgotten first.
    pub(super) fn strike(
        &mut self,
        ip: IpAddr,
        path: &str,
        ranges: &[Range<u64>],
        keys: Keys,
    ) -> BTreeSet<u64> {
        self.settle_strikes(ip);
        self.struck_by(ip, path, ranges, keys)
    }

    /// The fault landed: mark the sectors it struck that are damaged now
    /// ([`FileState::struck`]).
    pub(super) fn note_strike(&mut self, file_id: FileId, sectors: BTreeSet<u64>) {
        if let Some(file) = self.files.get_mut(&file_id) {
            file.struck.extend(sectors);
            file.forget_repaired_strikes();
            self.struck_files.insert(file_id);
        }
    }

    /// [`note_strike`](Self::note_strike) for a fault that lasts some boots
    /// ([`FileState::wrong_for_boots`]).
    pub(super) fn note_strike_for_boots(&mut self, file_id: FileId, sectors: BTreeSet<u64>) {
        if let Some(file) = self.files.get_mut(&file_id) {
            file.wrong_for_boots.extend(sectors);
            file.forget_repaired_strikes();
            self.struck_files.insert(file_id);
        }
    }

    /// Whether a file of no store on `ip` is still damaged by a fault, or
    /// would be once a crash brings its name back.
    pub(super) fn is_struck(&self, ip: IpAddr) -> bool {
        let struck = |file_id: &FileId| self.files[file_id].is_struck();
        self.struck_names(ip).keys().any(struck)
    }

    /// The files of `ip` that a fault struck, with the name that the program
    /// sees, or the one on the disk for a file that has no other.
    fn struck_names(&self, ip: IpAddr) -> BTreeMap<FileId, &str> {
        let mut struck = BTreeMap::new();
        // Most disks have no strike, and each write and each sync asks. The
        // names of a machine can be many.
        let on_disk = |file: &FileState| file.owner_ip == ip && file.has_strikes();
        let mut files = self.struck_files.iter().filter_map(|id| self.files.get(id));
        if !files.any(|file| on_disk(file)) {
            if self.kept.is_checked() {
                let missed = self.files.values().any(|file| on_disk(file));
                assert!(!missed, "a struck file of {ip} is not in the set");
            }
            return struck;
        }
        for names in [&self.path_to_file, &self.durable_paths] {
            let of_machine = names
                .range((ip, String::new())..)
                .take_while(|((owner, _), _)| *owner == ip);
            for ((_, path), file_id) in of_machine {
                let file = self.files.get(file_id);
                if file.is_some_and(|file| file.has_strikes()) {
                    struck.entry(*file_id).or_insert(path.as_str());
                }
            }
        }
        struck
    }

    /// End the strikes of `ip` that are over: the code repaired the sector,
    /// or the file is in a store on the disk now. Damage in a file of a
    /// store is a loss of that store only, also when the fault came before
    /// the store: a journal writes its first files before its first record.
    /// An ended strike never comes back.
    pub(super) fn settle_strikes(&mut self, ip: IpAddr) {
        let in_store: Vec<(FileId, bool)> = self
            .struck_names(ip)
            .into_iter()
            .map(|(file_id, path)| {
                let in_store = self.is_all_in_store(ip, path, file_id, Keys::Now);
                (file_id, in_store)
            })
            .collect();
        for (file_id, in_store) in in_store {
            if let Some(file) = self.files.get_mut(&file_id) {
                if in_store {
                    file.clear_strikes();
                } else {
                    file.forget_repaired_strikes();
                }
            }
        }
        let files = &self.files;
        self.struck_files
            .retain(|file_id| files.get(file_id).is_some_and(|file| file.has_strikes()));
    }

    /// The code of `ip` renamed the file at `from` to `to`. A file with a
    /// record that comes from another directory brings a store: one the code
    /// gave up at `to` is one again.
    pub(crate) fn note_store_moved_in(&mut self, ip: IpAddr, from: &str, to: &str) {
        let brings_record = directory_of(from) != directory_of(to)
            && !self.is_given_up(ip, from)
            && self
                .path_to_file
                .get(&(ip, to.to_string()))
                .and_then(|file_id| self.files.get(file_id))
                .is_some_and(|file| !self.records.shards_alive_in(&file.image).is_empty());
        if brings_record {
            self.holds_store_again(ip, to);
        }
    }

    /// The code of `ip` puts a file of a store at `path`: a store it gave
    /// up there is one again. The other files left there stay a part of the
    /// old store.
    pub(crate) fn holds_store_again(&mut self, ip: IpAddr, path: &str) {
        let name = (ip, normalize_path(path));
        if let Some(file) = self
            .path_to_file
            .get(&name)
            .and_then(|file_id| self.files.get_mut(file_id))
        {
            file.given_up = false;
        }
        let path = normalize_path(path);
        if self.is_given_up(ip, &path)
            && let Some(directories) = self.given_up.get_mut(&ip)
        {
            directories.remove(directory_of(&path));
        }
    }

    /// Whether each file of `ip` has the length and the keys of its last
    /// sync.
    fn is_as_synced(&self, ip: IpAddr) -> bool {
        self.path_to_file
            .range((ip, String::new())..)
            .take_while(|((owner, _), _)| *owner == ip)
            .filter_map(|(_, file_id)| self.files.get(file_id))
            .all(|file| {
                file.image.size() == file.image.durable_size()
                    && file.image.keys() == file.image.durable_keys()
            })
    }

    /// The disk of `ip` as it is: the files that lost their directory entry
    /// in a crash, and have no file under their name since, and the writes
    /// a failed writeback stranded in the cache.
    pub(crate) fn disk_now(&self, ip: IpAddr) -> Hypothesis {
        let lost: Vec<(&Name, &LostEntry)> = self
            .lost_entries
            .iter()
            .filter(|(name, entry)| {
                // An older file under the name of a lost directory does not
                // bring back what the directory took, and the file of a
                // socket brings nothing back.
                name.0 == ip && (entry.directory.is_some() || !self.is_file(name))
            })
            .collect();
        let mut lost_keyed: BTreeMap<String, BTreeSet<std::sync::Arc<str>>> = BTreeMap::new();
        let mut unowned = Vec::new();
        let mut lost_owned: BTreeMap<String, BTreeSet<std::sync::Arc<str>>> = BTreeMap::new();
        let mut taken = Hypothesis::default();
        let mut lost_claims = BTreeSet::new();
        for (name, entry) in lost {
            let [shards, families] = entry.claims.clone();
            lost_claims.extend(self.expand_families(ip, shards, &families));
            if entry.directory.is_some() {
                self.cost_taken(name, entry, &mut taken);
                continue;
            }
            let owners = self.owners_of(ip, entry);
            if owners.is_empty() && entry.waits {
                continue;
            }
            if owners.is_empty() {
                // A record that names no shard may be of any copy.
                if entry.shards.contains("") {
                    taken.unsaid = Unsaid::Record;
                }
                unowned.push(name.1.clone());
            } else {
                lost_owned
                    .entry(directory_of(&name.1).to_string())
                    .or_default()
                    .extend(owners);
            }
            lost_keyed
                .entry(directory_of(&name.1).to_string())
                .or_default()
                .extend(entry.shards.iter().cloned());
        }
        // A sector a failed writeback stranded holds its write only in the
        // cache. The engine judged that failure as the loss of the write,
        // and the loss stands: the code drops the cache when it likes (an
        // open reads every file from the device), with no fault to judge,
        // and the sector then reads its durable bytes. Until the code
        // writes it again, the write it holds counts as lost.
        let size = crate::storage::SECTOR_SIZE as u64;
        let damage: Vec<(String, Range<u64>)> = self
            .path_to_file
            .range((ip, String::new())..)
            .take_while(|((owner, _), _)| *owner == ip)
            .filter_map(|((_, path), file_id)| Some((path, self.files.get(file_id)?)))
            .flat_map(|(path, file)| {
                file.image
                    .stranded_sectors()
                    .into_iter()
                    .map(move |sector| (path.clone(), sector * size..(sector + 1) * size))
            })
            .chain(self.half_written(ip, false))
            .collect();
        lost_keyed.extend(taken.lost_keyed);
        lost_owned.extend(taken.lost_owned);
        Hypothesis {
            tears: damage.clone(),
            damage,
            lost: unowned,
            lost_keyed,
            lost_owned,
            lost_claims,
            unsaid: taken.unsaid,
            ..Hypothesis::default()
        }
    }

    /// Add to `fault` the cost of the directory `name`, lost with the files
    /// that `entry` stands for. The cost stands under the directory itself:
    /// the store beside it misses no file of its own.
    pub(super) fn cost_taken(&self, name: &Name, entry: &LostEntry, fault: &mut Hypothesis) {
        let owners = self.owners_of(name.0, entry);
        fault.unsaid = fault.unsaid.max(entry.directory.unwrap_or_default());
        if owners.is_empty() && !entry.waits {
            // A family with no shard yet.
            fault.unsaid = fault.unsaid.max(Unsaid::Bytes);
        }
        fault.lost_owned.insert(name.1.clone(), owners);
        fault
            .lost_keyed
            .insert(name.1.clone(), entry.shards.clone());
    }

    /// Whether the code of `ip` says whose its files are: a file on the disk
    /// has a record or a claim. A copy is then what these files hold, and not
    /// the whole disk.
    pub(super) fn names_stores(&self, ip: IpAddr) -> bool {
        self.path_to_file
            .range((ip, String::new())..)
            .take_while(|((owner, _), _)| *owner == ip)
            .any(|((_, path), file_id)| {
                let [claims, families] = self.claims_of(ip, path);
                let keyed = |file: &super::state::FileState| {
                    !self.records.shards_alive_in(&file.image).is_empty()
                };
                !(claims.is_empty() && families.is_empty())
                    || self.files.get(file_id).is_some_and(|file| keyed(file))
            })
    }

    /// Whether a file beside `name` holds a record of a shard, or is claimed
    /// for one.
    pub(super) fn is_store_of_shard(&self, name: &Name) -> bool {
        let directory = directory_of(&name.1);
        self.images_of(name.0)
            .filter(|(path, _, _)| directory_of(path) == directory)
            .any(|(path, _, image)| {
                let mut keyed = self.records.shards_alive_in(image);
                keyed.remove("");
                !keyed.is_empty() || !self.claims_of(name.0, path)[0].is_empty()
            })
    }

    /// Whether a file of `ip` that has bytes to lose has a name that is not
    /// durable.
    fn has_fresh_name(&self, ip: IpAddr) -> bool {
        self.fresh_names(ip)
            .any(|(_, file_id)| !self.sockets.contains_key(file_id))
    }

    /// The disk after `crash` with the keys of the last sync, and with those of
    /// the writes that it loses ([`with_new_keys`](Self::with_new_keys)). The
    /// damage `cut_off` comes back when the crash undoes a shrink.
    fn both_keys(
        &self,
        ip: IpAddr,
        mut crash: Hypothesis,
        cut_off: &[(String, Range<u64>)],
    ) -> [Hypothesis; 2] {
        let with_new_keys = self.with_new_keys(ip, &crash);
        crash.damage.extend(cut_off.iter().cloned());
        [crash, with_new_keys]
    }

    /// `now` with everything a crash of `ip` could lose: every sector not
    /// synced, and, unless `names_kept`, every file whose directory entry is
    /// not synced.
    fn disk_after_crash(&self, ip: IpAddr, mut now: Hypothesis, names_kept: bool) -> Hypothesis {
        let size = crate::storage::SECTOR_SIZE as u64;
        let fresh_sectors = self.fresh_sectors(ip);
        let fresh_names: BTreeSet<&String> = if names_kept {
            BTreeSet::new()
        } else {
            self.fresh_names(ip).map(|(path, _)| path).collect()
        };
        for (path, file_id) in self.names_from(ip) {
            let Some(file) = self.files.get(file_id) else {
                continue;
            };
            if fresh_names.contains(path) {
                now.damage.push((path.clone(), 0..u64::MAX));
                now.lost.push(path.clone());
                continue;
            }
            // A fresh sector holds a write that was never durable: its tear
            // loses nothing (a member never received the record). Past the
            // durable end, the view reads the tear as a torn tail.
            let fresh = fresh_sectors.get(file_id);
            for sector in file.image.dirty_sectors() {
                if fresh.is_some_and(|fresh| fresh.contains(&sector)) {
                    continue;
                }
                let bytes = sector * size..(sector + 1) * size;
                if file.image.is_unreadable_below(sector) {
                    now.unreadable.push((path.clone(), bytes.clone()));
                }
                now.tears.push((path.clone(), bytes.clone()));
                now.damage.push((path.clone(), bytes));
            }
        }
        // A crash can keep the first part of a short write.
        let half_written = self.half_written(ip, true);
        now.tears.extend(half_written.iter().cloned());
        now.damage.extend(half_written);
        // Read with the keys of the last sync: a sector the crash keeps old
        // holds them (see `with_new_keys` for the sectors it loses).
        now.durable = true;
        now.crash = true;
        now
    }

    /// What the operations in flight of `ip` add to the loss of a crash that
    /// comes later.
    fn land_in_flight(&self, ip: IpAddr, now: &mut Hypothesis) {
        // An operation in flight may still land before the kill does, and
        // the crash then tears what it wrote: a write's bytes, a length
        // change's file, a name it adds or takes away. A parked one never
        // lands.
        let may_land = |owner: IpAddr, wait: Wait| owner == ip && wait != Wait::Parked;
        for op in self
            .pending_ops
            .values()
            .filter(|op| may_land(op.owner_ip, op.wait))
        {
            let Some(file) = self.files.get(&op.file_id) else {
                continue;
            };
            match op.op_type {
                super::state::PendingOpType::Write => {
                    let end = op.offset.saturating_add(op.len as u64);
                    now.tears.push((file.path.clone(), op.offset..end));
                    now.damage.push((file.path.clone(), op.offset..end));
                }
                super::state::PendingOpType::SetLen | super::state::PendingOpType::Allocate => {
                    now.damage.push((file.path.clone(), 0..u64::MAX));
                }
                super::state::PendingOpType::Read | super::state::PendingOpType::Sync => {}
            }
        }
        for op in self
            .namespace_ops
            .values()
            .filter(|op| may_land(op.owner_ip, op.wait))
        {
            let named = |path: &str| (ip, normalize_path(path));
            let paths: Vec<&String> = match &op.op {
                super::state::NamespaceOp::Open { path, options }
                    if options.is_create() || options.is_create_new() =>
                {
                    vec![path]
                }
                // The file of a socket has nothing to lose, and neither has
                // the name it moves to, unless it takes the place of a file.
                super::state::NamespaceOp::Delete { path } if self.is_socket(&named(path)) => {
                    Vec::new()
                }
                super::state::NamespaceOp::Rename { from, to } if self.is_socket(&named(from)) => {
                    let replaced = self.is_file(&named(to)).then_some(to);
                    replaced.into_iter().collect()
                }
                super::state::NamespaceOp::Delete { path } => vec![path],
                super::state::NamespaceOp::Rename { from, to } => vec![from, to],
                _ => Vec::new(),
            };
            for path in paths {
                let path = normalize_path(path);
                now.damage.push((path.clone(), 0..u64::MAX));
                now.lost.push(path);
            }
        }
    }

    /// The damage on `ip`'s disk past the end of a file that shrank with no
    /// sync since ([`FileImage::damage_past_end`]).
    ///
    /// [`FileImage::damage_past_end`]: crate::storage::image::FileImage::damage_past_end
    fn damage_cut_off(&self, ip: IpAddr) -> Vec<(String, Range<u64>)> {
        self.path_to_file
            .range((ip, String::new())..)
            .take_while(|((owner, _), _)| *owner == ip)
            .filter_map(|((_, path), file_id)| Some((path, self.files.get(file_id)?)))
            .flat_map(|(path, file)| {
                file.image
                    .damage_past_end()
                    .into_iter()
                    .map(move |bytes| (path.clone(), bytes))
            })
            .collect()
    }

    /// `crash` (see [`disk_after_crash`](Self::disk_after_crash)) with the
    /// sectors it tears read with the keys of the writes they hold: a
    /// sector the crash loses, shears or leaves with a latent fault takes
    /// the keys of its unsynced write, and only a sector below its file's
    /// durable end is marked damaged.
    fn with_new_keys(&self, ip: IpAddr, crash: &Hypothesis) -> Hypothesis {
        let size = crate::storage::SECTOR_SIZE as u64;
        let durable_end = |path: &str| {
            self.path_to_file
                .get(&(ip, path.to_string()))
                .and_then(|file_id| self.files.get(file_id))
                .map_or(0, |file| file.image.durable_size().div_ceil(size) * size)
        };
        let damage = crash
            .damage
            .iter()
            .filter_map(|(path, bytes)| {
                if crash.lost.contains(path) {
                    return Some((path.clone(), bytes.clone()));
                }
                let end = bytes.end.min(durable_end(path));
                (bytes.start < end).then(|| (path.clone(), bytes.start..end))
            })
            .collect();
        Hypothesis {
            damage,
            durable: false,
            ..crash.clone()
        }
    }

    /// The images of the files that have a name on `ip`'s disk.
    pub(super) fn images_of(&self, ip: IpAddr) -> impl Iterator<Item = (&str, FileId, &FileImage)> {
        self.path_to_file
            .range((ip, String::new())..)
            .take_while(move |((owner, _), _)| *owner == ip)
            .filter_map(|((_, path), file_id)| {
                let file = self.files.get(file_id)?;
                Some((path.as_str(), *file_id, &file.image))
            })
    }

    /// The files of `ip` where wrong bytes that hold no record stand beside
    /// a cut record, now or with `fault` ([`Hypothesis::cut`]). Empty when
    /// each shard of the machine repairs damage: the cut costs those
    /// nothing more.
    pub(super) fn cut_files_of(&self, ip: IpAddr, fault: &Hypothesis) -> BTreeSet<Arc<str>> {
        if self
            .machine_shards(ip)
            .iter()
            .all(|shard| self.repairs_of(shard))
        {
            return BTreeSet::new();
        }
        // Only damage makes the answer count, and the walk over the keys
        // is long.
        let damaged = || {
            !fault.damage.is_empty() || self.images_of(ip).any(|(_, _, image)| image.has_damage())
        };
        let mut would_cut = BTreeSet::new();
        if (fault.crash || fault.exit) && damaged() {
            let mut numbers = self.records.pending_of(ip);
            if fault.crash {
                // A file as it was at its last sync loses no key.
                let images = || {
                    let images = self.images_of(ip).map(|(_, _, image)| image);
                    images.filter(|image| image.keys() != image.durable_keys())
                };
                numbers.extend(self.records.taken(
                    images().map(FileImage::keys),
                    images().map(FileImage::durable_keys),
                ));
            }
            would_cut = self.records.files_beside(&numbers);
        }
        if would_cut.is_empty() && self.cut_files.is_empty() {
            return would_cut;
        }
        // By the name each file has on the disk. A file made after the cut
        // may have taken the name.
        self.images_of(ip)
            .filter(|(path, file_id, _)| {
                let name: Arc<str> = normalize_path(path).into();
                would_cut.contains(&name)
                    || self
                        .cut_files
                        .get(&(ip, name))
                        .is_some_and(|next| file_id < next)
            })
            .map(|(path, _, _)| path.into())
            .collect()
    }

    /// The records on `ip`'s disk, before the device takes some of their
    /// bytes back (see [`note_taken`](Self::note_taken)).
    pub(super) fn keys_on(&self, ip: IpAddr) -> Vec<KeyMap> {
        self.images_of(ip)
            .map(|(_, _, image)| image.keys().clone())
            .collect()
    }

    /// A crash took back bytes that `ip` had written: the records of
    /// `before` that lost some of their bytes are cut.
    pub(super) fn note_taken(&mut self, ip: IpAddr, before: &[KeyMap]) {
        let cut = self
            .records
            .taken(before, self.images_of(ip).map(|(_, _, image)| image.keys()));
        self.note_cut(ip, &cut);
    }

    /// The device took back bytes of one file of `ip` while its process
    /// runs (a failed writeback, the cache dropped after one), as in
    /// [`note_taken`](Self::note_taken): the process can open its store
    /// again and read the torn batch before any crash.
    pub(super) fn note_taken_from(&mut self, ip: IpAddr, file_id: FileId, before: &KeyMap) {
        let after = self.files.get(&file_id).map(|file| file.image.keys());
        let cut = self.records.taken([before], after);
        self.note_cut(ip, &cut);
    }

    /// The disk refused a write of `ip` that carried `keys`: the records
    /// there are cut, as in [`note_taken_from`](Self::note_taken_from).
    pub(super) fn note_refused(&mut self, (ip, keys): &(IpAddr, Vec<(Range<u64>, Key)>)) {
        let cut = keys.iter().map(|(_, key)| split_key(*key).0).collect();
        self.note_cut(*ip, &cut);
    }

    /// The program closed `handle_id`: a record it was still writing in the
    /// file is cut (a commit whose future was dropped halfway), as in
    /// [`note_taken_from`](Self::note_taken_from).
    pub(super) fn note_closed(&mut self, handle_id: HandleId) {
        let file = self
            .handles
            .get(&handle_id)
            .and_then(|handle| self.files.get(&handle.file_id));
        if let Some((ip, path)) = file.map(|file| (file.owner_ip, normalize_path(&file.path))) {
            let cut = self.records.pending_in(ip, &path);
            self.note_cut(ip, &cut);
        }
    }

    /// The boot of `ip` ends: the records it was still writing are cut.
    pub(super) fn note_pending_cut(&mut self, ip: IpAddr) {
        let cut = self.records.pending_of(ip);
        self.note_cut(ip, &cut);
    }

    /// Keep the files beside the declarations `numbers` of `ip`, which are
    /// cut ([`files_beside`](super::records::RecordBook::files_beside)),
    /// until [`end_fenced_cuts`](Self::end_fenced_cuts).
    pub(super) fn note_cut(&mut self, ip: IpAddr, numbers: &BTreeSet<u64>) {
        let next = FileId(self.next_file_id);
        for path in self.records.files_beside(numbers) {
            self.cut_files.insert((ip, path), next);
        }
    }

    /// Forget the cuts of `ip` that a later record fenced: one that is
    /// durable and whole in files made after the cut, in the same
    /// directory. A journal starts a new pair of files at each open, and
    /// never reads the torn batch again once the header of that pair (or a
    /// first batch in it) is there. A record in an older file proves
    /// nothing, nor does one that a crash can still take.
    pub(super) fn end_fenced_cuts(&mut self, ip: IpAddr) {
        if !self.cut_files.keys().any(|(owner, _)| *owner == ip) {
            return;
        }
        let fenced: Vec<(IpAddr, Arc<str>)> = self
            .cut_files
            .iter()
            .filter(|((owner, _), _)| *owner == ip)
            .filter(|((_, cut), next)| self.is_fenced(ip, directory_of(cut), **next))
            .map(|(name, _)| name.clone())
            .collect();
        for name in fenced {
            self.cut_files.remove(&name);
        }
    }

    /// Whether a file of `ip` in `directory`, made as number `next` or
    /// later, holds a record durable and whole.
    pub(super) fn is_fenced(&self, ip: IpAddr, directory: &str, next: FileId) -> bool {
        // Most cuts and units are newer than every file of the machine.
        let mut later = self.files.range(next..);
        if !later.any(|(_, file)| file.owner_ip == ip) {
            return false;
        }
        self.records.any_whole(
            self.images_of(ip)
                .filter(|(path, file_id, _)| {
                    *file_id >= next
                        && directory_of(&normalized(path)) == directory
                        && self.durable_paths.get(&(ip, (*path).to_string())) == Some(file_id)
                })
                .map(|(_, _, image)| image.durable_keys()),
        )
    }

    /// What `fault` costs on `ip`'s disk now, and what the disk shows now.
    fn price(&self, ip: IpAddr, fault: &Hypothesis) -> (RecordView, Arc<(Hypothesis, RecordView)>) {
        #[cfg(test)]
        self.prices
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let before = self.kept.get(
            self,
            ip,
            |kept| &mut kept.now,
            || {
                let mut now = self.disk_now(ip);
                // A crash decided and not landed yet will end the boot: the
                // price reads both sides with it, so a fault that lands
                // before the kill pays for what the crash makes of it (keys
                // of declarations still being written count as no key once
                // the crash abandons them).
                now.crash = self.shards.as_ref().is_some_and(|book| book.crashing(ip));
                let view = self.record_view(ip, &now);
                (now, view)
            },
        );
        let (now, view) = &*before;
        let mut after = now.clone();
        after.damage.extend(fault.damage.iter().cloned());
        after.lost.extend(fault.lost.iter().cloned());
        after.given_up.extend(fault.given_up.iter().cloned());
        after.unreadable.extend(fault.unreadable.iter().cloned());
        after.tears.extend(fault.tears.iter().cloned());
        for (directory, shards) in &fault.lost_keyed {
            after
                .lost_keyed
                .entry(directory.clone())
                .or_default()
                .extend(shards.iter().cloned());
        }
        for (directory, shards) in &fault.lost_owned {
            let owned = after.lost_owned.entry(directory.clone()).or_default();
            owned.extend(shards.iter().cloned());
        }
        after.lost_claims.extend(fault.lost_claims.iter().cloned());
        after.unsaid = after.unsaid.max(fault.unsaid);
        after.claimed.clone_from(&fault.claimed);
        after.rekey.clone_from(&fault.rekey);
        after.torn.extend(fault.torn.iter().copied());
        after.durable = fault.durable;
        after.crash |= fault.crash;
        after.exit = fault.exit;
        if !fault.crash {
            // The fault is there before a crash that is decided lands.
            after.strikes.clone_from(&fault.damage);
        }
        if fault.exit {
            after.damage.extend(self.half_written(ip, true));
        }
        if fault.crash && fault.durable {
            // What the crash itself takes is priced with the crash: this
            // pays only for what the fault adds to it.
            let synced = Hypothesis {
                durable: true,
                crash: true,
                ..now.clone()
            };
            let view = self.record_view(ip, &synced);
            return (self.record_view(ip, &after).beyond(&view), before);
        }
        let mut price = self.record_view(ip, &after).beyond(view);
        // A write that is not synced can take its keys along in the crash,
        // and then the keys of the last sync are left to say whose bytes
        // the fault damaged. So a fault under a decided crash, or a name
        // that a crash loses, pays the worse of the two. A latent fault
        // that the crash itself leaves (`fault.crash`) commits its write
        // with its keys.
        let ends_writes = (now.crash && !fault.crash) || fault.loses_names();
        if now.crash && !fault.crash {
            // The crash can also keep some of the sectors of a write that is
            // not synced and take others back. The record is then torn, and
            // the damage is on bytes with no key.
            let torn = self.declarations_torn(ip, |_, _| true);
            if !torn.is_empty() {
                let tear = |disk: &Hypothesis| {
                    let mut disk = disk.clone();
                    disk.torn.extend(torn.iter().copied());
                    self.record_view(ip, &disk)
                };
                price = price.join(&tear(&after).beyond(&tear(now)));
            }
        }
        if ends_writes && !fault.durable {
            let mut synced = now.clone();
            synced.durable = true;
            after.durable = true;
            let view = self.record_view(ip, &synced);
            price = price.join(&self.record_view(ip, &after).beyond(&view));
        }
        // What a crash takes costs these shards nothing: the code did not
        // sync it, so it counts on nothing there.
        price.struck =
            !view.struck && !fault.crash && !fault.loses_names() && self.strikes(ip, fault);
        (price, before)
    }

    /// Whether the rule allows the boot of `ip` to end with no crash
    /// physics: a kill that keeps the page cache, a graceful reboot, a
    /// restart in place. The disk keeps every byte, but the end abandons
    /// every declaration still being written (rule 6), and damage on the
    /// bytes one already holds then costs the whole copy. `count` counts
    /// the answer, as for [`fault_allowed`](Self::fault_allowed).
    pub(crate) fn exit_allowed(&self, ip: IpAddr, count: bool) -> bool {
        let names = self.machine_shards(ip);
        self.refresh_shards(Some(&names));
        self.fault_allowed(
            ip,
            &Hypothesis {
                exit: true,
                ..Hypothesis::default()
            },
            count,
        )
    }

    /// Whether the rule allows a disk error on `ip` that the program may
    /// answer with a crash of its own (a failed write, sync or directory
    /// sync): the error is judged at the price of that crash, a crash of
    /// the machine over unsynced writes in every copy it holds, each taken as
    /// whole (the code writes and repairs until its crash lands,
    /// [`Engine::check_crash_error`]), and counted. When allowed, the
    /// engine marks the crash paid ([`Engine::crash_paid`]), so the
    /// self-crash that follows excuses nothing. An immune machine takes no
    /// error.
    ///
    /// [`Engine::crash_paid`]: crate::engine::Engine::crash_paid
    /// [`Engine::check_crash_error`]: crate::engine::Engine::check_crash_error
    pub(crate) fn crash_error_allowed(&self, ip: IpAddr) -> bool {
        if self.immune(ip) {
            return false;
        }
        let Some(book) = &self.shards else {
            return true;
        };
        let names = book.shards_of(ip);
        self.refresh_shards(Some(&names));
        if book.judge_crash_error(ip).is_err() {
            crate::assert_reachable!("fault engine: a disk error is refused for its crash");
            return false;
        }
        book.crash_paid(ip);
        true
    }

    /// Whether the rule allows `fault` on `ip`'s disk. `count` counts the
    /// answer in the report: a judgement that decides a fault by itself
    /// counts; a check that only steers a draw does not.
    pub(crate) fn fault_allowed(&self, ip: IpAddr, fault: &Hypothesis, count: bool) -> bool {
        if self.immune(ip) {
            return false;
        }
        let machine = self.machine_shards(ip);
        if machine.is_empty() || fault.is_empty() {
            return true;
        }
        let (price, before) = self.price(ip, fault);
        self.price_allowed(ip, (&price, &before.1), &machine, count)
    }

    /// The disk of `ip` as it reads while a crash takes its names, and with
    /// `returned`, the files that come back damaged: with the keys as they are,
    /// with those of the last sync, and with each write torn that the crash can
    /// still tear.
    pub(super) fn views_in_crash(&self, ip: IpAddr, returned: &[String]) -> [RecordView; 4] {
        let mut now = self.disk_now(ip);
        now.crash = self.shards.as_ref().is_some_and(|book| book.crashing(ip));
        let whole_file = |path: &String| (path.clone(), 0..u64::MAX);
        now.damage.extend(returned.iter().map(whole_file));
        let synced = Hypothesis {
            durable: true,
            ..now.clone()
        };
        let crash = self.disk_after_crash(ip, now.clone(), true);
        let [old_keys, new_keys] = self.both_keys(ip, crash, &self.damage_cut_off(ip));
        [now, synced, old_keys, new_keys].map(|disk| {
            let mut view = self.record_view(ip, &disk);
            // A lost name is no strike.
            view.struck = false;
            view
        })
    }

    /// Whether the rule allows a loss on the disk of `ip` that costs the shards
    /// of `machine` the `price`, beyond what the disk shows `before` it.
    pub(super) fn price_allowed(
        &self,
        ip: IpAddr,
        (price, before): (&RecordView, &RecordView),
        machine: &[String],
        count: bool,
    ) -> bool {
        let (whole, records) = self.costs_on(ip, price, machine);
        // Nothing changes a disk between the faults of one price, so each
        // shard is read off the disks once, before its first fault, not
        // once for each record.
        let read = |shard: &String| {
            self.refresh_from((Some(std::slice::from_ref(shard)), None));
        };
        for shard in &whole {
            read(shard);
            if !self.fault_ok(&Fault::Damage(ip, shard.clone()), count) {
                return false;
            }
        }
        for (shard, lost) in records {
            read(&shard);
            // The records that a lost one holds too: the ones to judge
            // depend on what the other copies lost, which was read just now.
            let name = Arc::from(shard.as_str());
            // The engine does not know the records that a copy lost while it
            // is lost whole: the disk says where these begin and end.
            let turns = before.turns(&name);
            let held = lost.spans.iter().flat_map(|span| {
                let book = self.shards.as_ref();
                let mut ids = book.map_or_else(BTreeSet::new, |book| book.stakes_in(&shard, span));
                ids.extend(turns.iter().filter(|id| span.holds(**id)));
                ids
            });
            // A record that the disk had lost before costs nothing new.
            let held = held.filter(|id| !before.loses(&(Arc::clone(&name), *id)));
            let ids: BTreeSet<u64> = lost.ids.iter().copied().chain(held).collect();
            let allowed = if count {
                let mut faults = ids
                    .into_iter()
                    .map(|id| Fault::Record(ip, shard.clone(), id));
                faults.all(|fault| self.fault_ok(&fault, true))
            } else {
                (self.shards.as_ref()).is_none_or(|book| book.check_records(ip, &shard, &ids))
            };
            if !allowed {
                return false;
            }
        }
        // Damage on a copy that is damaged whole costs it nothing new, so
        // the price leaves it out. It can still leave the copy nothing to
        // heal from (rot on the twin of a torn header): the engine judges
        // it on the copies that can heal (not stopped, not wiped, not
        // ruined). Whether a copy is ruined is read off its disk, so a
        // judgement that decides the fault reads every copy of the shard
        // first; a check that only steers a draw reads this copy alone
        // when the engine does not know it damaged, and a copy the engine
        // has not yet read back after a wipe counts as one that cannot
        // heal, the stricter side.
        let (damaged, _) = self.costs_on(ip, before, machine);
        let piled: Vec<String> = damaged.difference(&whole).cloned().collect();
        let Some(book) = &self.shards else {
            return true;
        };
        if piled.is_empty() {
            return true;
        }
        if count {
            self.refresh_from((Some(&piled), None));
        } else if piled.iter().any(|shard| !book.knows_damaged(ip, shard)) {
            self.refresh_from((Some(&piled), Some(ip)));
        }
        piled.into_iter().all(|shard| {
            let fault = Fault::Damage(ip, shard);
            if count {
                book.judge(&fault).is_ok()
            } else {
                book.check(&fault).is_ok()
            }
        })
    }

    /// The sectors of `path` on `owner`'s disk, among `sectors`, that a
    /// fault may damage together under the rule: all of them when the rule
    /// allows that, else the ones taken in order while it still does. A
    /// fault that damages any part of them stays within the rule, since a
    /// fault never costs less than a fault it contains. `unit` widens each
    /// sector to the bytes its fault costs (a latent read error costs its
    /// whole 4 KiB page). Not counted: it only steers draws.
    pub(crate) fn allowed_sectors(
        &self,
        owner: IpAddr,
        path: &str,
        sectors: impl IntoIterator<Item = u64>,
        unit: &dyn Fn(u64) -> Range<u64>,
    ) -> BTreeSet<u64> {
        let sectors: Vec<u64> = sectors.into_iter().collect();
        if sectors.is_empty() || self.machine_shards(owner).is_empty() {
            return sectors.into_iter().collect();
        }
        let size = crate::storage::SECTOR_SIZE as u64;
        let bytes = |sector: u64| {
            let unit = unit(sector);
            unit.start * size..unit.end * size
        };
        let fault = |taken: &[u64]| Hypothesis {
            damage: taken
                .iter()
                .map(|sector| (path.to_string(), bytes(*sector)))
                .collect(),
            lost: Vec::new(),
            ..Hypothesis::default()
        };
        if self.fault_allowed(owner, &fault(&sectors), false) {
            return sectors.into_iter().collect();
        }
        // The walk takes the sectors in order. When the rule allows a whole
        // run of them beside the ones taken, it allows each in turn, so only
        // a refused run is halved, down to the sectors that cost too much.
        let mut taken: Vec<u64> = Vec::new();
        let halves = |run: &[u64]| {
            let (first, second) = run.split_at(run.len() / 2);
            [second.to_vec(), first.to_vec()]
        };
        let mut runs: Vec<Vec<u64>> = Vec::new();
        if sectors.len() > 1 {
            runs.extend(halves(&sectors));
        }
        while let Some(run) = runs.pop() {
            let before = taken.len();
            taken.extend(&run);
            if self.fault_allowed(owner, &fault(&taken), false) {
                continue;
            }
            taken.truncate(before);
            if run.len() > 1 {
                runs.extend(halves(&run));
            }
        }
        taken.into_iter().collect()
    }

    /// The shards whose claimed files (`record::claim`) `ip`'s disk holds.
    fn claimed_on(&self, ip: IpAddr) -> Vec<std::sync::Arc<str>> {
        self.claimed_files(ip)
            .into_iter()
            .map(|(_, shard)| shard)
            .collect()
    }

    /// Whether `fault` on `ip`'s disk costs the whole copy of a shard whose
    /// code repairs no damage (`shard!(.., repairs = false)`): that code
    /// refuses its copy for good on what it read.
    pub(crate) fn loses_unrepaired_copy(&self, ip: IpAddr, fault: &Hypothesis) -> bool {
        let machine = self.machine_shards(ip);
        if machine.is_empty() || fault.is_empty() {
            return false;
        }
        // A strike costs nothing more on a machine that is struck already,
        // and it is a loss of its own: the first one can be repaired alone.
        if self.strikes(ip, fault) && machine.iter().any(|shard| !self.repairs_of(shard)) {
            return true;
        }
        let (price, _) = self.price(ip, fault);
        let (whole, _) = self.costs_on(ip, &price, &machine);
        whole.iter().any(|shard| !self.repairs_of(shard))
    }

    /// The shards of `ip` whose code repairs nothing and that have lost their
    /// copy there now, to damage in their store: not to damage in a file of no
    /// store, which the program reads again at its next boot.
    pub(super) fn lost_unrepaired_copies(&self, ip: IpAddr) -> BTreeSet<String> {
        let mut machine = self.machine_shards(ip);
        machine.retain(|shard| !self.repairs_of(shard));
        if machine.is_empty() {
            return BTreeSet::new();
        }
        let mut view = self.record_view(ip, &self.disk_now(ip));
        view.struck = false;
        self.costs_on(ip, &view, &machine).0
    }

    /// What of `lost` (whole copies, and records) the disk of `ip` loses only
    /// to the holes in the records that its code keeps
    /// (`moonpool_buggify::record::Location::kept`): `None` is the whole copy.
    fn lost_to_holes(
        &self,
        ip: IpAddr,
        now: &Hypothesis,
        machine: &[String],
        (whole, records): (&BTreeSet<String>, &BTreeMap<String, Lost>),
    ) -> BTreeMap<String, BTreeSet<Option<u64>>> {
        let filled = Hypothesis {
            holes: Holes::Landed,
            ..now.clone()
        };
        let (still_whole, still) = self.costs_on(ip, &self.record_view(ip, &filled), machine);
        let mut holed: BTreeMap<String, BTreeSet<Option<u64>>> = BTreeMap::new();
        for shard in whole.difference(&still_whole) {
            holed.entry(shard.clone()).or_default().insert(None);
        }
        for (shard, lost) in records {
            let still = still.get(shard);
            let ids = lost
                .ids
                .iter()
                .filter(|id| still.is_none_or(|still| !still.ids.contains(id)));
            for id in ids {
                holed.entry(shard.clone()).or_default().insert(Some(*id));
            }
        }
        holed
    }

    /// What `view` costs the shards `machine` of the disk of `ip`
    /// ([`costs`]). While no declaration named the machine, its group's
    /// guard must keep its copy, and the guard's copy is the whole disk: the
    /// code may already have written records there for a shard that will
    /// name the machine later, so what they lose costs the guard its copy.
    fn costs_on(
        &self,
        ip: IpAddr,
        view: &RecordView,
        machine: &[String],
    ) -> (BTreeSet<String>, BTreeMap<String, Lost>) {
        let (mut whole, records) = costs(view, machine, &|shard| self.repairs_of(shard));
        if !view.is_clean()
            && let Some(guard) = self.shards.as_ref().and_then(|book| book.guard_of(ip))
        {
            crate::assert_reachable!("fault engine: a guard pays for damage on its machine");
            whole.insert(guard);
        }
        (whole, records)
    }

    /// The shards that `entry`, lost on `ip`, belongs to: those the engine
    /// noted, and each shard of the machine in a family it noted.
    pub(super) fn owners_of(&self, ip: IpAddr, entry: &LostEntry) -> BTreeSet<std::sync::Arc<str>> {
        self.expand_families(ip, entry.owners.clone(), &entry.families)
    }

    /// `shards`, with each shard of `ip` in one of the `families`.
    pub(crate) fn expand_families(
        &self,
        ip: IpAddr,
        mut shards: BTreeSet<std::sync::Arc<str>>,
        families: &BTreeSet<std::sync::Arc<str>>,
    ) -> BTreeSet<std::sync::Arc<str>> {
        if !families.is_empty() {
            shards.extend(
                self.machine_shards(ip)
                    .into_iter()
                    .filter(|shard| families.iter().any(|prefix| shard.starts_with(&**prefix)))
                    .map(std::sync::Arc::from),
            );
        }
        shards
    }

    /// The files that a family claims for `shard`, on the machines with a
    /// copy of it.
    pub(crate) fn family_files_of(&self, shard: &str) -> Vec<Name> {
        let mut found = Vec::new();
        for (ip, files) in self.families.iter() {
            let mut claimed = files
                .iter()
                .filter(|(_, prefixes)| prefixes.iter().any(|prefix| shard.starts_with(&**prefix)))
                .map(|(path, _)| (*ip, path.clone()))
                .peekable();
            if claimed.peek().is_some() && self.holds_copy_of(*ip, shard) {
                found.extend(claimed);
            }
        }
        found
    }

    fn holds_copy_of(&self, ip: IpAddr, shard: &str) -> bool {
        (self.shards.as_ref()).is_some_and(|book| book.holds(ip, shard))
    }

    /// A declaration of `shard` landed. Of the files `before`, which a family
    /// claimed for it until then, keep the shard as the owner of those whose
    /// family has no shard left on the machine, when their store shows damage
    /// or a loss.
    ///
    /// That damage was the cost of the shards that ended. With no owner left,
    /// the store would look like one of no shard, and its old damage would
    /// cost every other shard on the machine, with no fault to explain it. A
    /// store with no damage keeps no owner: a new fault there has the price
    /// of a store that waits for its first shard, or a later shard of the
    /// family could start with copies that nobody paid for.
    pub(crate) fn keep_owners(&mut self, shard: &str, before: &[Name]) {
        if !self.kept_owners.is_empty() {
            // A shard that lives owns its stores through the family again.
            for name in self.family_files_of(shard) {
                self.forget_kept_owners(&name);
            }
        }
        let shard: std::sync::Arc<str> = std::sync::Arc::from(shard);
        for name in before {
            if self.holds_copy_of(name.0, &shard) {
                continue;
            }
            let [_, families] = self.claims_of(name.0, &name.1);
            let alive = self.expand_families(name.0, BTreeSet::new(), &families);
            if alive.is_empty() {
                self.keep_owner(name, &shard);
            }
        }
    }

    fn forget_kept_owners(&mut self, name: &Name) {
        let claims = self.claims.get_mut(&name.0);
        if let Some(shards) = claims.and_then(|files| files.get_mut(&name.1)) {
            let kept = &self.kept_owners;
            shards.retain(|shard| !kept.contains(&(name.clone(), std::sync::Arc::clone(shard))));
        }
        self.kept_owners.retain(|(kept, _)| kept != name);
    }

    /// `shard`, which ended, pays for what the store of `name` lost: for the
    /// names of its family that a crash took, and for its damage.
    fn keep_owner(&mut self, name: &Name, shard: &std::sync::Arc<str>) {
        for ((owner, _), entry) in self.lost_entries.iter_mut() {
            let of_family = |prefix: &std::sync::Arc<str>| shard.starts_with(&**prefix);
            if *owner == name.0 && entry.owners.is_empty() && entry.families.iter().any(of_family) {
                entry.owners.insert(std::sync::Arc::clone(shard));
            }
        }
        if self.costs_others(name.0, directory_of(&name.1)) {
            let files = self.claims.entry(name.0).or_default();
            let shards = files.entry(name.1.clone()).or_default();
            if shards.insert(std::sync::Arc::clone(shard)) {
                self.kept_owners
                    .insert((name.clone(), std::sync::Arc::clone(shard)));
            }
        }
    }

    /// The claims on the file `path` of `ip`: the shards, and the prefixes
    /// of the families.
    pub(crate) fn claims_of(&self, ip: IpAddr, path: &str) -> [BTreeSet<std::sync::Arc<str>>; 2] {
        let path = normalize_path(path);
        [&self.claims, &self.families]
            .map(|book| book.get(&ip).and_then(|files| files.get(&path)).cloned())
            .map(Option::unwrap_or_default)
    }

    /// The crash of `ip` is resolved: note whose store each entry it lost
    /// belongs to, from the records and the claims that the directory holds
    /// now, and from the other entries lost there. On a machine that no
    /// shard names, an entry with no owner and no family is forgotten: nobody
    /// can say whose it was, and it would cost every shard that comes there
    /// later. One with a family waits for a shard of it.
    pub(crate) fn note_owners_of_lost_entries(&mut self, ip: IpAddr) {
        self.note_owners_in_crash(ip, true);
        self.forget_unowned_entries(ip);
    }

    /// [`note_owners_of_lost_entries`](Self::note_owners_of_lost_entries) while
    /// the crash runs, or once it `is_done`: only then are the files known that
    /// it left in each store.
    pub(super) fn note_owners_in_crash(&mut self, ip: IpAddr, is_done: bool) {
        let directories: BTreeSet<String> = self
            .lost_entries
            .iter()
            .filter(|((owner, _), entry)| *owner == ip && entry.directory.is_none())
            .map(|((_, path), _)| directory_of(path).to_string())
            .collect();
        for directory in directories {
            let here = |(owner, path): &Name| *owner == ip && directory_of(path) == directory;
            let beside =
                |(name, entry): &(&Name, &LostEntry)| here(name) && entry.directory.is_none();
            let mut keyed = BTreeSet::new();
            let mut claimed = BTreeSet::new();
            let mut families = BTreeSet::new();
            let mut files = BTreeSet::new();
            let mut noted = BTreeSet::new();
            // What the crash cut there, by its abandoned keys.
            let mut cut = (BTreeSet::new(), BTreeSet::new());
            for (name, file_id) in self.path_to_file.iter().filter(|(name, _)| here(name)) {
                let [claims, prefixes] = self.claims_of(ip, &name.1);
                let image = self.files.get(file_id).map(|file| &file.image);
                let keys =
                    image.map_or_else(BTreeSet::new, |image| self.records.shards_alive_in(image));
                let every =
                    image.map_or_else(BTreeSet::new, |image| self.records.shards_keyed_in(image));
                if !every.is_empty() {
                    cut.0.extend(every);
                    cut.1.insert(*file_id);
                }
                if !(claims.is_empty() && prefixes.is_empty() && keys.is_empty()) {
                    files.insert(*file_id);
                }
                claimed.extend(claims);
                families.extend(prefixes);
                keyed.extend(keys);
            }
            for (_, entry) in self.lost_entries.iter().filter(beside) {
                noted.extend(entry.shards.iter().chain(&entry.owners).cloned());
            }
            // Nothing else says whose store it is: the records that the
            // crash cut do, as for damage there (`cost_bare`).
            if files.is_empty() {
                files = cut.1;
                if noted.is_empty() {
                    keyed = cut.0;
                }
            }
            // The claims on the files that the crash left.
            let claimed = self.expand_families(ip, claimed, &families);
            for (_, entry) in self.lost_entries.iter().filter(beside) {
                families.extend(entry.families.iter().cloned());
            }
            // A record with no shard names the shards claimed beside it.
            keyed.remove("");
            noted.remove("");
            for (_, entry) in self
                .lost_entries
                .iter_mut()
                .filter(|(name, entry)| here(name) && entry.directory.is_none())
            {
                entry
                    .owners
                    .extend(keyed.iter().chain(&claimed).chain(&noted).cloned());
                entry.families.extend(families.iter().cloned());
                if entry.files.is_none() {
                    entry.files = is_done.then(|| files.clone());
                    // The store misses a file of its keys: each shard
                    // claimed there has nothing to rebuild its copy from
                    // either. A shard that only has records beside it
                    // keeps them.
                    if !entry.shards.is_empty() {
                        entry.shards.extend(claimed.iter().cloned());
                    }
                }
            }
        }
    }

    /// On a machine that no shard names, an entry lost with no owner costs
    /// nobody, now or later, but for a later shard of its family
    /// ([`LostEntry::waits`]).
    fn forget_unowned_entries(&mut self, ip: IpAddr) {
        if !self.holds_copies(ip) {
            let unowned: Vec<Name> = self
                .lost_entries
                .iter()
                .filter(|((owner, _), entry)| {
                    *owner == ip && entry.owners.is_empty() && entry.families.is_empty()
                })
                .map(|(name, _)| name.clone())
                .collect();
            for name in unowned {
                self.lost_entries.remove(&name);
            }
            for ((owner, _), entry) in self.lost_entries.iter_mut() {
                if *owner == ip {
                    entry.waits = entry.owners.is_empty();
                    // The same for the part of a lost directory with no owner.
                    entry.directory = entry.directory.map(|_| Unsaid::Nothing);
                }
            }
        }
    }

    /// The code added `path` on `ip`, or gave it a claim: its shards own the
    /// entries lost in its directory from now on, also once the code
    /// deletes it.
    pub(crate) fn note_owners_from(&mut self, ip: IpAddr, path: &str) {
        if !self.lost_entries.keys().any(|(owner, _)| *owner == ip) {
            return;
        }
        let Some(file_id) = self.path_to_file.get(&(ip, path.to_string())) else {
            return;
        };
        let [mut owners, families] = self.claims_of(ip, path);
        if let Some(file) = self.files.get(file_id) {
            owners.extend(self.records.shards_alive_in(&file.image));
        }
        self.add_owners(ip, path, &owners, &families);
    }

    /// Add `owners` and `families` to each entry lost beside `path`.
    pub(crate) fn add_owners(
        &mut self,
        ip: IpAddr,
        path: &str,
        owners: &BTreeSet<std::sync::Arc<str>>,
        families: &BTreeSet<std::sync::Arc<str>>,
    ) {
        if !(owners.is_empty() && families.is_empty()) {
            self.forget_empty_entries(ip);
        }
        for ((owner, lost), entry) in self.lost_entries.iter_mut() {
            let beside = *owner == ip && directory_of(lost) == directory_of(path);
            if beside && entry.directory.is_none() {
                entry
                    .owners
                    .extend(owners.iter().filter(|shard| !shard.is_empty()).cloned());
                entry.families.extend(families.iter().cloned());
            }
        }
    }

    /// The code of `ip` names a store: a name that a crash took back and that
    /// held nothing was none, and never costs a copy again.
    fn forget_empty_entries(&mut self, ip: IpAddr) {
        self.lost_entries
            .retain(|(owner, _), entry| *owner != ip || !entry.empty);
    }

    /// The code synced `directory` of `ip`. A lost entry there ends when
    /// its store is gone by the code's own act: the code deleted every file
    /// with a record or a claim that the crash left, the directory holds no
    /// file but those of sockets, and the disk holds no other record or claim
    /// of the store's shards. Those copies then read empty
    /// ([`Engine::unkeyed`]), so they stay lost. A crash that left no such
    /// file left nothing to delete: that loss stays.
    ///
    /// [`Engine::unkeyed`]: crate::engine::Engine::unkeyed
    pub(crate) fn forget_deleted_store(&mut self, ip: IpAddr, directory: &str) {
        let here = |(owner, path): &Name| *owner == ip && parent_directory(path) == directory;
        let holds_a_file = |names: &BTreeMap<Name, FileId>| {
            names
                .iter()
                .any(|(name, file_id)| here(name) && !self.sockets.contains_key(file_id))
        };
        if !self.lost_entries.keys().any(here)
            || holds_a_file(&self.path_to_file)
            || holds_a_file(&self.durable_paths)
        {
            return;
        }
        let mut held: BTreeSet<std::sync::Arc<str>> = self.claimed_on(ip).into_iter().collect();
        for (_, file_id) in self
            .path_to_file
            .range((ip, String::new())..)
            .take_while(|((owner, _), _)| *owner == ip)
        {
            if let Some(file) = self.files.get(file_id) {
                held.extend(self.records.shards_keyed_in(&file.image));
            }
        }
        let deleted: Vec<Name> = self
            .lost_entries
            .iter()
            .filter(|(name, entry)| {
                here(name)
                    && entry.files.as_ref().is_some_and(|files| {
                        !files.is_empty()
                            && !self
                                .path_to_file
                                .values()
                                .chain(self.durable_paths.values())
                                .any(|file_id| files.contains(file_id))
                    })
                    && {
                        // With no owner the whole machine paid for the
                        // entry, and no delete shows a store gone.
                        let owners = self.owners_of(ip, entry);
                        !owners.is_empty() && owners.is_disjoint(&held)
                    }
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in deleted {
            crate::assert_reachable!("disk: a deleted store takes its lost entries with it");
            self.lost_entries.remove(&name);
        }
    }

    /// Whether the code of `shard` repairs damage in its copies
    /// (`shard!(.., repairs = false)` says it does not).
    pub(super) fn repairs_of(&self, shard: &str) -> bool {
        self.shards.as_ref().is_none_or(|book| book.repairs(shard))
    }

    /// The shards with a copy on `ip`: each one is the whole disk.
    pub(crate) fn machine_shards(&self, ip: IpAddr) -> Vec<String> {
        self.shards
            .as_ref()
            .map_or_else(Vec::new, |book| book.shards_of(ip))
    }

    /// Whether `ip`'s disk holds a copy of some shard.
    pub(crate) fn holds_copies(&self, ip: IpAddr) -> bool {
        !self.machine_shards(ip).is_empty()
    }

    /// Read every copy of the shards `names` (every shard for `None`) off
    /// the disks into the engine.
    pub(crate) fn refresh_shards(&self, names: Option<&[String]>) {
        self.refresh_from((names, None));
    }

    /// [`refresh_shards`](Self::refresh_shards), on every machine or on
    /// `only`.
    fn refresh_from(&self, (names, only): (Option<&[String]>, Option<IpAddr>)) {
        if let Some(book) = &self.shards {
            book.refresh((names, only), &|ip| {
                let read = || self.copy_marks(ip);
                let marks = self.kept.get(self, ip, |disk| &mut disk.marks, read);
                CopyMarks::clone(&marks)
            });
        }
    }

    /// What `fault` would strike on the disks as they are now, when the
    /// rule allows it; counts nothing. With no shard book every fault is
    /// allowed and strikes nothing the engine protects.
    pub(crate) fn aim_fault(&self, fault: &Fault) -> Result<Aim, Refusal> {
        let Some(book) = &self.shards else {
            return Ok(Aim::default());
        };
        let names = book.shards_of(fault.machine());
        self.refresh_shards(Some(&names));
        book.aim(fault)
    }

    /// The sets a group of reboots can take below their rule for a while
    /// (none with no shard book).
    pub(crate) fn fault_quorums(&self) -> Vec<Quorum> {
        self.shards
            .as_ref()
            .map_or_else(Vec::new, crate::runner::shard::ShardBook::quorums)
    }

    /// Judge `fault` on the disks as they are now, and apply it to the
    /// engine when the rule allows it.
    pub(crate) fn admit_fault(&self, fault: &Fault) -> Result<(), Refusal> {
        let Some(book) = &self.shards else {
            return Ok(());
        };
        let names = book.shards_of(fault.machine());
        self.refresh_shards(Some(&names));
        book.admit(fault)
    }

    /// Whether the rule allows `fault`, a damage, as the shards were last
    /// read off the disks. `count` counts the answer in the report: a
    /// judgement that decides a fault by itself counts; a check that only
    /// steers a draw does not.
    fn fault_ok(&self, fault: &Fault, count: bool) -> bool {
        let Some(book) = &self.shards else {
            return true;
        };
        if count {
            book.judge(fault).is_ok()
        } else {
            book.check(fault).is_ok()
        }
    }

    /// Whether the rule allows failing `ip`'s disk: every copy it holds
    /// takes a damage.
    /// A machine whose group takes no reboot never gets the reboot that
    /// replaces a failed disk, so its disk never fails.
    pub(crate) fn disk_failure_allowed(&self, ip: IpAddr) -> bool {
        let Some(book) = &self.shards else {
            return true;
        };
        if !book.allows_kind(ip, crate::engine::Kind::Reboot) {
            return false;
        }
        book.shards_of(ip).into_iter().all(|shard| {
            self.refresh_shards(Some(std::slice::from_ref(&shard)));
            self.fault_ok(&Fault::Damage(ip, shard), true)
        })
    }

    /// The dirty sectors of `ip`'s files, below each file's durable end,
    /// whose tear loses only a write that was never durable: the sector
    /// holds nothing durable ([`FileImage::holds_durable`]: durable zeros
    /// with no key and no fault mark, the space a journal grows before it
    /// writes), no sector of its run of dirty sectors holds something
    /// durable, and no declaration keyed on it has bytes on a dirty sector
    /// that does. A write that also overwrites durable bytes in place can
    /// tear into a record that is neither version: its fresh sectors count
    /// with the rest of the write.
    ///
    /// [`FileImage::holds_durable`]: crate::storage::image::FileImage::holds_durable
    pub(crate) fn fresh_sectors(&self, ip: IpAddr) -> BTreeMap<FileId, BTreeSet<u64>> {
        let size = crate::storage::SECTOR_SIZE as u64;
        let declarations = |image: &crate::storage::image::FileImage, sector: u64| {
            declarations_on(image, sector).collect::<Vec<u64>>()
        };
        let mut candidates: BTreeMap<FileId, BTreeSet<u64>> = BTreeMap::new();
        let mut at_risk: BTreeSet<u64> = BTreeSet::new();
        let files = self
            .path_to_file
            .range((ip, String::new())..)
            .take_while(|((owner, _), _)| *owner == ip)
            .filter_map(|(_, file_id)| Some((*file_id, self.files.get(file_id)?)));
        for (file_id, file) in files {
            let end = file.image.durable_size();
            let dirty = file.image.dirty_sectors();
            let mut run: Vec<u64> = Vec::new();
            let mut flush = |run: &mut Vec<u64>| {
                let held: Vec<u64> = run
                    .iter()
                    .copied()
                    .filter(|sector| sector * size < end && file.image.holds_durable(*sector))
                    .collect();
                if held.is_empty() {
                    candidates
                        .entry(file_id)
                        .or_default()
                        .extend(run.iter().copied().filter(|sector| sector * size < end));
                } else {
                    for sector in held {
                        at_risk.extend(declarations(&file.image, sector));
                    }
                }
                run.clear();
            };
            for sector in dirty {
                if run.last().is_some_and(|last| last + 1 != sector) {
                    flush(&mut run);
                }
                run.push(sector);
            }
            flush(&mut run);
        }
        for (file_id, sectors) in &mut candidates {
            let Some(file) = self.files.get(file_id) else {
                continue;
            };
            sectors.retain(|sector| {
                declarations(&file.image, *sector)
                    .iter()
                    .all(|number| !at_risk.contains(number))
            });
        }
        candidates.retain(|_, sectors| !sectors.is_empty());
        candidates
    }

    /// Whether a crash of `ip` may leave a latent fault on a fresh sector
    /// ([`fresh_sectors`](Self::fresh_sectors)). The crash's price leaves
    /// those sectors out: a tear loses only a write that was never durable.
    /// A latent fault commits the write with its keys and corrupts it, so
    /// a store reads a record that landed and is corrupt: it is judged
    /// here, once for every fresh sector of the machine, with the crash
    /// that strikes them. A write over several fresh sectors can lose some
    /// and keep a latent fault on another: its declaration tears, so the
    /// corrupt bytes it kept hold no key, which costs a store that repairs
    /// its whole copy. The
    /// judgement reads each declaration keyed on two fresh sectors or more
    /// as torn, and as landed whole too. The check is not counted: the crash draws the latent fault,
    /// which most crashes never do.
    pub(crate) fn fresh_latent_allowed(
        &self,
        ip: IpAddr,
        config: &crate::storage::StorageConfiguration,
        fresh: &BTreeMap<FileId, BTreeSet<u64>>,
    ) -> bool {
        if config.crash_latent_fault_probability <= 0.0 || fresh.is_empty() {
            return true;
        }
        let size = crate::storage::SECTOR_SIZE as u64;
        let damage: Vec<(String, Range<u64>)> = fresh
            .iter()
            .filter_map(|(file_id, sectors)| Some((&self.files.get(file_id)?.path, sectors)))
            .flat_map(|(path, sectors)| {
                sectors
                    .iter()
                    .map(move |sector| (path.clone(), sector * size..(sector + 1) * size))
            })
            .collect();
        let torn = self.declarations_torn(ip, |file_id, sector| {
            (fresh.get(&file_id)).is_some_and(|fresh| fresh.contains(&sector))
        });
        // The crash can lose the keys that say whose the other bytes of the
        // directory are, and keep a write that has none, or one it tears:
        // its corrupt bytes are then judged with the keys of the last sync
        // alone.
        let without_key: Vec<(String, Range<u64>)> = fresh
            .iter()
            .filter_map(|(file_id, sectors)| Some((self.files.get(file_id)?, sectors)))
            .flat_map(|(file, sectors)| {
                sectors
                    .iter()
                    .map(|sector| sector * size..(sector + 1) * size)
                    .filter(|bytes| {
                        let mut keys = file.image.keys().overlapping(bytes.clone());
                        keys.all(|(_, key)| torn.contains(&split_key(key).0))
                    })
                    .map(|bytes| (file.path.clone(), bytes))
            })
            .collect();
        // Beside a part of a unit that an earlier crash tore, the corrupt
        // bytes are a second fault: each hypothesis says that it tears them.
        let unkeyed = Hypothesis {
            tears: without_key.clone(),
            damage: without_key,
            crash: true,
            durable: true,
            ..Hypothesis::default()
        };
        let fault = Hypothesis {
            tears: damage.clone(),
            damage,
            crash: true,
            torn,
            ..Hypothesis::default()
        };
        // The crash can also keep every sector of such a write. The record
        // then landed whole and is corrupt, and a store that repairs nothing
        // loses its copy. The same when the crash loses a later write of that
        // record past the durable end: the corrupt one is the copy again.
        let mut faults = vec![fault, unkeyed];
        for torn in [BTreeSet::new(), self.declarations_past_end(ip)] {
            if torn != faults[0].torn {
                let landed = Hypothesis {
                    torn,
                    ..faults[0].clone()
                };
                faults.push(landed);
            }
        }
        if (faults.iter()).all(|fault| self.fault_allowed(ip, fault, false)) {
            return true;
        }
        crate::assert_reachable!("fault engine: a latent fault on a fresh write is refused");
        false
    }

    /// The declarations with bytes past the durable end of a file of `ip`: a
    /// crash can lose them.
    fn declarations_past_end(&self, ip: IpAddr) -> BTreeSet<u64> {
        self.images_of(ip)
            .flat_map(|(_, _, image)| {
                let end = image.durable_size();
                image.keys().overlapping(end..image.size().max(end))
            })
            .map(|(_, key)| split_key(key).0)
            .collect()
    }

    /// The declarations keyed on two sectors of `ip` that are not synced, one
    /// of which `counts`: a crash can lose one of the two and keep the other.
    fn declarations_torn(&self, ip: IpAddr, counts: impl Fn(FileId, u64) -> bool) -> BTreeSet<u64> {
        // Per declaration: its sectors that are not synced, and whether one
        // of them counts.
        let mut unsynced: BTreeMap<u64, (usize, bool)> = BTreeMap::new();
        for (_, file_id, image) in self.images_of(ip) {
            for sector in image.dirty_sectors() {
                let numbers: BTreeSet<u64> = declarations_on(image, sector).collect();
                for number in numbers {
                    let entry = unsynced.entry(number).or_default();
                    entry.0 += 1;
                    entry.1 |= counts(file_id, sector);
                }
            }
        }
        unsynced
            .into_iter()
            .filter(|(_, (count, counted))| *count >= 2 && *counted)
            .map(|(number, _)| number)
            .collect()
    }

    /// After a crash of `owner`: mark damaged what the crash rolled back in
    /// the sectors of the file that held something durable
    /// ([`SectorResolution::held`](crate::storage::faults::SectorResolution::held)),
    /// when the machine holds a copy of some shard. The copy stays damaged
    /// until the store rewrites, truncates or deletes those bytes. The marks
    /// are on the bytes that changed
    /// ([`FileCrashReport::rolled_back`](crate::storage::faults::FileCrashReport::rolled_back)):
    /// a write of the record beside them does not repair them, and that
    /// record is not damaged. A sector where these bytes do not tell the loss
    /// ([`FileCrashReport::rolled_back_whole`](crate::storage::faults::FileCrashReport::rolled_back_whole))
    /// gets a mark on the whole of it. The other outcomes of a crash mark
    /// their own bytes on the image.
    pub(crate) fn mark_torn_copies(
        &mut self,
        owner: IpAddr,
        file_id: FileId,
        report: &crate::storage::faults::FileCrashReport,
    ) {
        if self.machine_shards(owner).is_empty() {
            return;
        }
        if report.rolled_back.is_empty() && report.rolled_back_whole.is_empty() {
            return;
        }
        let Some(file) = self.files.get_mut(&file_id) else {
            return;
        };
        for sector in &report.rolled_back_whole {
            file.image.mark_damaged(*sector..*sector + 1);
        }
        for bytes in &report.rolled_back {
            file.image.mark_damaged_bytes(bytes.clone());
        }
        crate::assert_reachable!("fault engine: a crash tore a copy");
    }
}

/// The numbers of the declarations keyed on `sector` of `image`.
fn declarations_on(
    image: &crate::storage::image::FileImage,
    sector: u64,
) -> impl Iterator<Item = u64> + '_ {
    let size = crate::storage::SECTOR_SIZE as u64;
    image
        .keys()
        .overlapping(sector * size..(sector + 1) * size)
        .map(|(_, key)| split_key(key).0)
}

/// The keys that a file has while a fault on it is judged.
#[derive(Debug, Clone, Copy)]
pub(super) enum Keys<'a> {
    /// Those that the program sees now.
    Now,
    /// Those of the last sync: a failed writeback takes the others back.
    Synced,
    /// Those that this write leaves: the fault rides on it.
    Written(&'a Rekey),
}

/// The keys on `file`, at `path`, in the order of the bytes.
fn keys_with(file: &FileState, path: &str, keys: Keys) -> Vec<(Range<u64>, Key)> {
    let runs = file.image.keys().runs();
    let rekey = match keys {
        Keys::Synced => return file.image.durable_keys().runs().collect(),
        Keys::Written(rekey) if rekey.path == path => rekey,
        Keys::Now | Keys::Written(_) => return runs.collect(),
    };
    let mut keys: Vec<(Range<u64>, Key)> = runs
        .flat_map(|(run, key)| {
            subtract(&run, &rekey.bytes)
                .into_iter()
                .map(move |part| (part, key))
        })
        .chain(rekey.keys.iter().cloned())
        .collect();
    keys.sort_by_key(|(run, _)| run.start);
    keys
}

/// The records of one shard that a disk loses on their own: `ids`, and what
/// each of them holds too.
#[derive(Debug, Clone, Default)]
struct Lost {
    ids: BTreeSet<u64>,
    spans: BTreeSet<Span>,
}

/// What `view` costs the shards among `machine` (those with a copy on the
/// disk): the shards whose whole copy it loses, and for the others the
/// records it loses.
///
/// A shard whose code repairs no damage (`shard!(.., repairs = false)`)
/// loses its whole copy only when the copy is ruined or one of its records
/// is damaged in every location: the store reads around a damaged twin and
/// around bytes no record names (but see `cost_bare`), and serves; it
/// refuses at its next load when a record has nothing left to read. Its
/// other damage costs nothing. A record that does not read and that no
/// shard owns yet ([`RecordView::unowned`]), and a fault on a file of no
/// store ([`RecordView::struck`]), cost each of them its copy.
/// `repairs` answers whether the code of a shard repairs damage.
fn costs(
    view: &RecordView,
    machine: &[String],
    repairs: &dyn Fn(&str) -> bool,
) -> (BTreeSet<String>, BTreeMap<String, Lost>) {
    let named =
        |set: &BTreeSet<std::sync::Arc<str>>, shard: &str| set.iter().any(|name| &**name == shard);
    let whole: BTreeSet<String> = machine
        .iter()
        .filter(|shard| {
            if repairs(shard) {
                view.machine || view.unowned || named(&view.whole, shard)
            } else {
                // A store that repairs nothing reads around bytes that hold
                // no record and around a damaged twin, and refuses its copy
                // once a record does not read.
                view.unowned
                    || view.struck
                    || named(&view.ruined, shard)
                    || named(&view.unreadable, shard)
            }
        })
        .cloned()
        .collect();
    // A record of a store that repairs nothing costs its whole copy when it
    // does not read, and nothing while a twin reads.
    let counts = |shard: &std::sync::Arc<str>| {
        let shard = shard.to_string();
        (machine.contains(&shard) && !whole.contains(&shard) && repairs(&shard)).then_some(shard)
    };
    let mut records: BTreeMap<String, Lost> = BTreeMap::new();
    for (shard, id) in &view.damaged {
        if let Some(shard) = counts(shard) {
            records.entry(shard).or_default().ids.insert(*id);
        }
    }
    for (shard, span) in &view.spans {
        if let Some(shard) = counts(shard) {
            records.entry(shard).or_default().spans.insert(span.clone());
        }
    }
    (whole, records)
}

#[cfg(test)]
mod tests {
    mod low_prices;

    use std::{collections::BTreeSet, net::IpAddr, ops::Range, time::Duration};

    use moonpool_buggify::shard::{Declaration, Keep, Replica, replicas};
    use moonpool_core::{OpenOptions, StorageFile, StorageProvider};

    use std::sync::Arc;

    use super::Hypothesis;
    use super::Keys;
    use super::parent_directory;
    use crate::engine::{Fault, Refusal};
    use crate::runner::shard::{GroupConfig, GroupFaults, ShardBook};
    use crate::storage::{SECTOR_SIZE, StorageFaultKind, sim::FileId};
    use crate::{SimWorld, StorageConfiguration};

    const A: &str = "10.0.1.1";
    const B: &str = "10.0.1.2";
    const C: &str = "10.0.1.3";

    fn ip(s: &str) -> IpAddr {
        s.parse().expect("test IP")
    }

    /// A world whose crashes lose every unsynced sector, and a book with one
    /// shard `s` on A, B and C that must keep a majority.
    fn world() -> (SimWorld, ShardBook) {
        let mut sim = SimWorld::new();
        sim.set_storage_config(StorageConfiguration {
            clean_crash_probability: 0.0,
            correlated_rollback_probability: 0.0,
            crash_lost_probability: 1.0,
            length_survives_crash_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        let book = ShardBook::new();
        book.add_group(
            "nodes",
            &[ip(A), ip(B), ip(C)],
            &GroupConfig {
                faults: GroupFaults::Dynamic,
                only: None,
            },
        );
        sim.set_shard_book(Some(book.clone()));
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: "s".to_string(),
                keep: Some(Keep::Majority),
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "test:1",
                repairs: None,
            },
        );
        (sim, book)
    }

    /// On `owner`: a synced file `path` of its copy of shard `s` (the
    /// whole disk), then an unsynced write into it.
    fn dirty_copy(sim: &mut SimWorld, owner: &str, path: &'static str) {
        write_unsynced(sim, owner, path);
    }

    fn write_unsynced(sim: &mut SimWorld, owner: &str, path: &'static str) {
        let provider = sim.storage_provider(ip(owner));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let file = provider
                .open(path, OpenOptions::create_write())
                .await
                .expect("open");
            file.write_at(0, &[1; 4096]).await.expect("write");
            file.sync_all().await.expect("sync");
            provider.sync_dir(".").await.expect("sync dir");
            file.write_at(0, &[2; 512]).await.expect("unsynced write");
        }));
    }

    fn sync(sim: &mut SimWorld, owner: &str, path: &'static str) {
        let provider = sim.storage_provider(ip(owner));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let file = provider
                .open(path, OpenOptions::read_write())
                .await
                .expect("open");
            file.sync_all().await.expect("sync");
        }));
    }

    fn is_rule(verdict: &Result<(), Refusal>) -> bool {
        matches!(verdict, Err(Refusal::Rule { .. }))
    }

    /// B lost a snapshot that holds records 2 to 4. A fault on the snapshot of
    /// A takes A's copy of each of them, also when A lost record 2 before and
    /// is lost whole for now: records 3 and 4 come back with the copy.
    #[test]
    fn a_snapshot_costs_what_its_copy_had_not_lost_before() {
        use moonpool_buggify::record::Stands;
        for (record, whole) in [(false, false), (true, false), (false, true), (true, true)] {
            let (mut sim, _book) = world();
            for (at, by) in [(A, 9), (B, 20), (C, 9)] {
                let provider = sim.storage_provider(ip(at));
                owned(&mut sim, at, async move {
                    provider.create_dir_all("d").await.expect("mkdir");
                    let file = provider
                        .open("d/f", OpenOptions::create_write())
                        .await
                        .expect("open");
                    let snapshot = [("d/f", 0..512)];
                    moonpool_buggify::record!("s", by, snapshot, stands = Stands::For(2..5));
                    file.write_at(0, &[7; 512]).await.expect("write");
                    moonpool_buggify::record!("s", 2, [("d/f", 512..1024)]);
                    file.write_at(512, &[7; 512]).await.expect("write");
                    file.write_at(1024, &[7; 512]).await.expect("no key");
                    file.sync_all().await.expect("sync");
                    provider.sync_dir("d").await.expect("sync dir");
                });
            }
            let rots = [(B, 0, true), (A, 512, record), (A, 1024, whole)];
            for (at, byte, _) in rots.into_iter().filter(|(.., rots)| *rots) {
                sim.corrupt_process_file_bytes(ip(at), "d/f", byte..byte + 1)
                    .expect("rot");
            }
            sim.refresh_shard_copies(None);
            let state = &sim.inner.read().storage.state;
            let rot = Hypothesis::damage("d/f", 0..512);
            let allowed = state.fault_allowed(ip(A), &rot, false);
            assert!(!allowed, "record 2 lost: {record}, copy lost: {whole}");
        }
    }

    #[test]
    fn a_decided_crash_counts_before_it_lands() {
        let (mut sim, book) = world();
        dirty_copy(&mut sim, A, "copy");
        dirty_copy(&mut sim, B, "copy");
        dirty_copy(&mut sim, C, "copy");
        assert!(
            sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(),
            "one torn copy leaves two"
        );
        assert!(
            is_rule(&sim.admit_fault(&Fault::Reboot(ip(B)))),
            "B's crash, judged with A's decided, would leave one copy"
        );
        sim.simulate_crash_for_process(ip(A), true);
        book.crash_landed(ip(A));
        book.restarted(ip(A));
        assert!(
            is_rule(&sim.admit_fault(&Fault::Reboot(ip(B)))),
            "A's crash tore its copy: the disk shows the damage"
        );
    }

    /// The code crashes two machines whose copies hold unsynced writes:
    /// the set goes below its rule by the code's own doing. Each crash
    /// tears its copy when it lands, and that damage is the same loss, so
    /// it stays the code's own: no step between a landing and the next
    /// read of the disks counts the copy whole again.
    #[test]
    fn the_damage_of_a_crash_the_code_caused_stays_its_own() {
        let (mut sim, book) = world();
        dirty_copy(&mut sim, A, "copy");
        dirty_copy(&mut sim, B, "copy");
        sim.record_fault(&Fault::Reboot(ip(A)));
        sim.record_fault(&Fault::Reboot(ip(B)));
        assert!(
            book.tick(Duration::from_millis(1)).is_empty(),
            "two torn copies of three: the code's own breach"
        );
        for machine in [A, B] {
            sim.simulate_crash_for_process(ip(machine), true);
            sim.crash_landed_in_shards(ip(machine));
        }
        assert!(
            book.tick(Duration::from_millis(2)).is_empty(),
            "the crashes landed: still the code's own breach"
        );
        sim.refresh_shard_copies(None);
        assert!(
            book.tick(Duration::from_millis(3)).is_empty(),
            "the damage the crashes left is the loss the code caused"
        );
    }

    /// On `owner`: `len` bytes at 0 of `path`, declared as record `id` of
    /// shard `s` when `record` is set, synced when `synced` is.
    fn write_record(
        sim: &mut SimWorld,
        owner: &str,
        path: &'static str,
        record: Option<u64>,
        synced: bool,
    ) {
        let provider = sim.storage_provider(ip(owner));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            provider.create_dir_all("d").await.expect("mkdir");
            let file = provider
                .open(path, OpenOptions::create_write())
                .await
                .expect("open");
            if let Some(id) = record {
                moonpool_buggify::record!("s", id, [(path, 0..512)]);
            }
            file.write_at(0, &[7; 512]).await.expect("write");
            if synced {
                file.sync_all().await.expect("sync");
                provider.sync_dir("d").await.expect("sync dir");
            }
        }));
    }

    #[test]
    fn a_crash_prices_a_lost_sector_with_the_keys_of_its_write() {
        // Record 1 of `s` in `d/old`, then again in `d/new`: the bytes of
        // `d/old` are dead. The code writes them again with no key and does
        // not sync. A crash that loses that sector leaves it with the keys
        // of the write (none), in a directory where `s` has keys: the whole
        // copy. The price of the crash must see it before the crash.
        let (mut sim, _book) = world();
        write_record(&mut sim, A, "d/old", Some(1), true);
        write_record(&mut sim, A, "d/new", Some(1), true);
        write_record(&mut sim, A, "d/old", None, false);
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        assert!(
            marks.dirty.contains("s"),
            "a crash may cost the copy: {marks:?}"
        );
        sim.simulate_crash_for_process(ip(A), true);
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        assert!(
            marks.damaged.contains("s"),
            "the crash lost the sector: the copy is damaged, as priced: {marks:?}"
        );
    }

    /// A crash abandons a declaration that misses a part of its bytes, also
    /// on a disk where every byte is synced. Damage on the bytes it holds
    /// then has no key, and costs each shard with a record in the directory.
    #[test]
    fn a_synced_disk_with_a_torn_declaration_is_dirty() {
        let (mut sim, book) = world();
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: "t".to_string(),
                keep: Some(Keep::Majority),
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "test:1",
                repairs: None,
            },
        );
        let provider = sim.storage_provider(ip(A));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            provider.create_dir_all("d").await.expect("create d");
            let mut files = Vec::new();
            for path in ["d/a", "d/b", "d/t"] {
                let options = OpenOptions::create_write();
                files.push(provider.open(path, options).await.expect("open"));
            }
            let other = files.pop().expect("three files");
            moonpool_buggify::record!("t", 1, [("d/t", 0..512)]);
            other.write_at(0, &[1; 512]).await.expect("write");
            other.sync_all().await.expect("sync");
            for value in [1, 2] {
                moonpool_buggify::record!("s", 1, [("d/a", 0..512), ("d/b", 0..512)]);
                for file in &files {
                    file.write_at(0, &[value; 512]).await.expect("write");
                    if value == 1 {
                        file.sync_all().await.expect("sync");
                    }
                }
            }
            files[0].sync_all().await.expect("sync the first location");
            provider.sync_dir("d").await.expect("sync d");
            provider.sync_dir(".").await.expect("sync the root");
        }));
        // The writeback of the second location fails and drops the cache:
        // the disk holds the old record there, synced.
        for file in sim.inner.write().storage.state.files.values_mut() {
            if file.path.ends_with("d/b") {
                file.image.fail_writeback(true, &|_| 1.0);
            }
        }
        sim.corrupt_process_file_bytes(ip(A), "d/a", 0..1)
            .expect("corrupt");
        let inner = sim.inner.read();
        let state = &inner.storage.state;
        assert!(state.is_as_synced(ip(A)), "nothing is left to sync");
        let marks = state.copy_marks(ip(A));
        assert!(
            marks.dirty.contains("t"),
            "a crash leaves the damaged bytes with no key: {marks:?}"
        );
    }

    /// On `owner`: `d/j` grown with synced zeros (a journal grows its
    /// file so), then record 1 of `s` declared and written over the zeros,
    /// not synced.
    fn record_over_zeros(sim: &mut SimWorld, owner: &str) {
        let provider = sim.storage_provider(ip(owner));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            provider.create_dir_all("d").await.expect("mkdir");
            let file = provider
                .open("d/j", OpenOptions::create_write())
                .await
                .expect("open");
            file.write_at(0, &[0; 4096]).await.expect("zeros");
            file.sync_all().await.expect("sync");
            provider.sync_dir("d").await.expect("sync dir");
            moonpool_buggify::record!("s", 1, [("d/j", 0..512)]);
            file.write_at(0, &[7; 512]).await.expect("unsynced record");
        }));
    }

    /// A crash that tears a record written over durable zeros loses only a
    /// write that was never durable: the copy never held the record, and a
    /// member that never received a record counts as kept. With B wiped,
    /// the crash of A still leaves the rule.
    #[test]
    fn a_crash_over_durable_zeros_costs_nothing() {
        let (mut sim, book) = world();
        record_over_zeros(&mut sim, A);
        write_record(&mut sim, C, "d/old", Some(1), true);
        assert!(sim.admit_fault(&Fault::Wipe(ip(B))).is_ok());
        sim.simulate_crash_for_process(ip(B), false);
        sim.wipe_storage_for_process(ip(B));
        book.crash_landed(ip(B));
        book.restarted(ip(B));
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        assert!(
            !marks.dirty.contains("s"),
            "a tear over zeros costs no copy: {marks:?}"
        );
        assert!(
            sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(),
            "A's crash loses nothing durable"
        );
        sim.simulate_crash_for_process(ip(A), true);
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        assert!(
            marks.damaged.is_empty() && marks.records.values().all(|r| r.damaged.is_empty()),
            "the crash lost the never durable write, as priced: {marks:?}"
        );
    }

    /// A latent fault on a sector that held nothing leaves it unreadable,
    /// which costs the copy: the engine judges it when the crash lands. It
    /// strikes while the rule affords it; with B wiped, the sector loses
    /// its bytes instead.
    #[test]
    fn a_latent_fault_on_a_fresh_write_is_judged() {
        for wiped in [false, true] {
            let (mut sim, book) = world();
            sim.set_storage_config(StorageConfiguration {
                clean_crash_probability: 0.0,
                correlated_rollback_probability: 0.0,
                crash_lost_probability: 0.0,
                crash_latent_fault_probability: 1.0,
                length_survives_crash_probability: 1.0,
                ..StorageConfiguration::fast_local()
            });
            record_over_zeros(&mut sim, A);
            write_record(&mut sim, B, "d/old", Some(1), true);
            write_record(&mut sim, C, "d/old", Some(1), true);
            if wiped {
                assert!(sim.admit_fault(&Fault::Wipe(ip(B))).is_ok());
                sim.simulate_crash_for_process(ip(B), false);
                sim.wipe_storage_for_process(ip(B));
                book.crash_landed(ip(B));
                book.restarted(ip(B));
            }
            assert!(sim.admit_fault(&Fault::Reboot(ip(A))).is_ok());
            sim.simulate_crash_for_process(ip(A), true);
            let outcomes: Vec<crate::CrashOutcome> = sim
                .take_storage_crash_reports()
                .iter()
                .filter(|report| report.path == "d/j")
                .flat_map(|report| report.resolutions.iter().map(|at| at.outcome))
                .collect();
            let expected = if wiped {
                crate::CrashOutcome::Lost
            } else {
                crate::CrashOutcome::LatentFault
            };
            assert_eq!(outcomes, vec![expected], "wiped {wiped}");
            let marks = sim.inner.read().storage.state.copy_marks(ip(A));
            let lost = marks.damaged.contains("s")
                || marks.records.values().any(|r| !r.damaged.is_empty());
            assert_eq!(
                lost, !wiped,
                "wiped {wiped}: the latent fault strikes only where the rule affords it: {marks:?}"
            );
        }
    }

    /// Record 1 of `s` on A is written over two sectors of durable zeros
    /// (or over one, and past the end) and not synced; B lost record 2. A crash that loses one sector and
    /// keeps a latent fault on the other tears the declaration: the corrupt
    /// bytes it kept hold no key, which costs A's whole copy and would
    /// leave record 2 on C alone. The latent fault is refused there, and
    /// strikes once B is whole.
    #[test]
    fn a_latent_fault_on_a_torn_fresh_write_is_judged_as_the_whole_copy() {
        for (b_lost, zeros) in [(true, 4096), (false, 4096), (true, 512), (false, 512)] {
            let mut latent = 0;
            for seed in 0..32 {
                let (mut sim, _book) = world();
                sim.set_storage_config(StorageConfiguration {
                    clean_crash_probability: 0.0,
                    correlated_rollback_probability: 0.0,
                    crash_lost_probability: 0.5,
                    crash_latent_fault_probability: 0.5,
                    length_survives_crash_probability: 1.0,
                    ..StorageConfiguration::fast_local()
                });
                let provider = sim.storage_provider(ip(A));
                crate::executor::Executor::new(0).block_on(sim.drive(async move {
                    provider.create_dir_all("d").await.expect("mkdir");
                    let file = provider
                        .open("d/j", OpenOptions::create_write())
                        .await
                        .expect("open");
                    file.write_at(0, &vec![0; zeros]).await.expect("zeros");
                    file.sync_all().await.expect("sync");
                    provider.sync_dir("d").await.expect("sync dir");
                    moonpool_buggify::record!("s", 1, [("d/j", 0..1024)]);
                    file.write_at(0, &[7; 1024]).await.expect("unsynced record");
                }));
                write_record(&mut sim, B, "d/old", Some(1), true);
                write_record(&mut sim, C, "d/old", Some(1), true);
                write_record(&mut sim, B, "d/two", Some(2), true);
                if b_lost {
                    sim.corrupt_process_file_bytes(ip(B), "d/two", 0..512)
                        .expect("corrupt");
                }
                assert!(sim.admit_fault(&Fault::Reboot(ip(A))).is_ok());
                crate::sim::rng::set_sim_seed(seed);
                sim.simulate_crash_for_process(ip(A), true);
                latent += sim
                    .take_storage_crash_reports()
                    .iter()
                    .filter(|report| report.path == "d/j")
                    .flat_map(|report| &report.resolutions)
                    .filter(|at| at.sector == 0 && at.outcome == crate::CrashOutcome::LatentFault)
                    .count();
                let marks = sim.inner.read().storage.state.copy_marks(ip(A));
                if b_lost {
                    assert!(
                        !marks.damaged.contains("s"),
                        "seed {seed}: A's whole copy is lost with record 2 lost on B: {marks:?}"
                    );
                }
            }
            assert_eq!(
                latent > 0,
                !b_lost,
                "b_lost {b_lost}, {zeros} zeros: the latent fault strikes only where the rule affords the copy"
            );
        }
    }

    /// As above, with a program that repairs nothing. Such a store reads
    /// around corrupt bytes with no key, so a torn record costs it nothing.
    /// But the crash can keep both sectors of the record and corrupt one:
    /// nothing of the record reads, and A refuses its copy. With B wiped, A
    /// has to keep it, so the latent fault is refused. The same with a later
    /// write of the record past the synced end, which the crash can lose
    /// (`again`).
    #[test]
    fn a_latent_fault_on_a_fresh_write_that_lands_whole_costs_a_copy_without_repair() {
        for (wiped, again) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut lost = 0;
            for seed in 0..32 {
                let (mut sim, book) = world();
                declare_no_repairs(&book);
                sim.set_storage_config(StorageConfiguration {
                    clean_crash_probability: 0.0,
                    correlated_rollback_probability: 0.0,
                    crash_lost_probability: 0.0,
                    crash_latent_fault_probability: 0.5,
                    length_survives_crash_probability: 1.0,
                    ..StorageConfiguration::fast_local()
                });
                let provider = sim.storage_provider(ip(A));
                crate::executor::Executor::new(0).block_on(sim.drive(async move {
                    provider.create_dir_all("d").await.expect("mkdir");
                    let file = provider
                        .open("d/j", OpenOptions::create_write())
                        .await
                        .expect("open");
                    file.write_at(0, &[0; 4096]).await.expect("zeros");
                    file.sync_all().await.expect("sync");
                    provider.sync_dir("d").await.expect("sync dir");
                    moonpool_buggify::record!("s", 2, [("d/j", 0..1024)]);
                    file.write_at(0, &[7; 1024]).await.expect("unsynced record");
                    if again {
                        moonpool_buggify::record!("s", 2, [("d/j", 4096..4608)]);
                        file.write_at(4096, &[8; 512]).await.expect("again");
                    }
                }));
                for machine in [A, B, C] {
                    write_record(&mut sim, machine, "d/old", Some(1), true);
                }
                if wiped {
                    assert!(sim.admit_fault(&Fault::Wipe(ip(B))).is_ok());
                    sim.simulate_crash_for_process(ip(B), false);
                    sim.wipe_storage_for_process(ip(B));
                    book.crash_landed(ip(B));
                    book.restarted(ip(B));
                }
                assert!(sim.admit_fault(&Fault::Reboot(ip(A))).is_ok());
                crate::sim::rng::set_sim_seed(seed);
                sim.simulate_crash_for_process(ip(A), true);
                let marks = sim.inner.read().storage.state.copy_marks(ip(A));
                lost += usize::from(marks.damaged.contains("s"));
            }
            assert_eq!(
                lost > 0,
                !wiped,
                "wiped {wiped}, again {again}: {lost} of 32 crashes cost A its copy"
            );
        }
    }

    /// On A, `u/a` gets bytes with no key over synced zeros, and `u/b` the
    /// first record of `t` in that directory; nothing is synced. A crash
    /// that loses `u/b` and leaves a latent fault on `u/a` leaves nothing
    /// that says whose bytes these are, so every copy of A is lost. B has no
    /// copy of `s`: no crash may do that then.
    #[test]
    fn a_latent_fault_beside_a_lost_key_is_judged_as_every_copy() {
        for b_lost in [true, false] {
            let mut every = 0;
            for seed in 0..32 {
                let (mut sim, book) = world();
                sim.set_storage_config(StorageConfiguration {
                    clean_crash_probability: 0.0,
                    correlated_rollback_probability: 0.0,
                    crash_lost_probability: 0.5,
                    crash_latent_fault_probability: 0.5,
                    length_survives_crash_probability: 1.0,
                    ..StorageConfiguration::fast_local()
                });
                declare_on_all(&book, "t", Keep::AtLeast(1), None);
                for machine in [A, B, C] {
                    write_record(&mut sim, machine, "d/old", Some(1), true);
                }
                for machine in [B, C] {
                    write_on(&mut sim, machine, &[("e/t", Said::OtherRecord(1))], true);
                }
                let provider = sim.storage_provider(ip(A));
                crate::executor::Executor::new(0).block_on(sim.drive(async move {
                    provider.create_dir_all("u").await.expect("mkdir");
                    let options = OpenOptions::create_write();
                    let a = provider.open("u/a", options.clone()).await.expect("open");
                    let b = provider.open("u/b", options).await.expect("open");
                    for file in [&a, &b] {
                        file.write_at(0, &[0; 512]).await.expect("zeros");
                        file.sync_all().await.expect("sync");
                    }
                    provider.sync_dir("u").await.expect("sync dir");
                    provider.sync_dir(".").await.expect("sync dir");
                    a.write_at(0, &[7; 512]).await.expect("no key");
                    moonpool_buggify::record!("t", 1, [("u/b", 0..512)]);
                    b.write_at(0, &[7; 512]).await.expect("record of t");
                }));
                if b_lost {
                    sim.corrupt_process_file_bytes(ip(B), "d/old", 0..512)
                        .expect("corrupt");
                }
                assert!(sim.admit_fault(&Fault::Reboot(ip(A))).is_ok());
                crate::sim::rng::set_sim_seed(seed);
                sim.simulate_crash_for_process(ip(A), true);
                let marks = sim.inner.read().storage.state.copy_marks(ip(A));
                let lost = marks.damaged.contains("s");
                every += usize::from(lost);
                assert!(!(b_lost && lost), "seed {seed}: {marks:?}");
            }
            assert_eq!(every > 0, !b_lost, "b_lost {b_lost}");
        }
    }

    /// No shard names A yet, and a crash takes the entry of a file there.
    /// The store that it belongs to shows the loss, by the record of the
    /// file or by the one beside it. With no record there, nothing stays.
    #[test]
    fn a_machine_of_no_shard_shows_its_lost_entry() {
        for (unsynced, durable, shown) in [
            (&[("d/f", Said::Record(1))][..], &[][..], true),
            (LATE, &[("d/f", Said::Record(1))][..], true),
            (LATE, &[][..], false),
        ] {
            let mut sim = SimWorld::new();
            sim.set_storage_config(StorageConfiguration {
                unsynced_dir_entry_loss_probability: 1.0,
                ..StorageConfiguration::fast_local()
            });
            let _book = sim.install_shard_book(&[ip(A)]);
            write_on_a(&mut sim, durable, true);
            write_on_a(&mut sim, unsynced, false);
            sim.simulate_crash_for_process(ip(A), true);
            let state = &sim.inner.read().storage.state;
            let seen = state.record_view(ip(A), &state.disk_now(ip(A)));
            assert_eq!(seen.whole.contains("s"), shown, "{seen:?}");
            assert_eq!(state.lost_entries.is_empty(), !shown);
            assert!(!seen.machine, "{seen:?}");
        }
    }

    /// Append `value` at `at` of `log` on `machine`, a record with no key
    /// shorter than a sector, durable.
    fn append(sim: &mut SimWorld, machine: &str, at: u64, value: u8) {
        let provider = sim.storage_provider(ip(machine));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let options = OpenOptions::read_write().create(true);
            let file = provider.open("log", options).await.expect("open");
            file.write_at(at, &[value; 100]).await.expect("append");
            file.sync_all().await.expect("sync");
            provider.sync_dir(".").await.expect("sync dir");
        }));
    }

    /// The disk of A loses the append of a record. The next record goes to
    /// the same sector: the lost one stays damage, so the engine refuses to
    /// damage a second copy of three.
    #[test]
    fn an_append_beside_a_lost_write_does_not_hide_it() {
        let (mut sim, _book) = world();
        let honest = StorageConfiguration::fast_local();
        sim.set_storage_config(honest.clone());
        for machine in [A, B, C] {
            append(&mut sim, machine, 0, 1);
        }
        sim.set_storage_config(StorageConfiguration {
            phantom_write_probability: 1.0,
            ..honest.clone()
        });
        append(&mut sim, A, 100, 2);
        sim.set_storage_config(honest);
        for machine in [B, C] {
            append(&mut sim, machine, 100, 2);
        }
        for machine in [A, B, C] {
            append(&mut sim, machine, 200, 3);
        }
        sim.refresh_shard_copies(None);
        let held = sim
            .process_file_durable_bytes(ip(A), "log")
            .expect("the log of A");
        assert_ne!(held[100..200], [2; 100], "the disk lost record 2 of A");
        let damaged = sim
            .corrupt_process_file_bytes_gated(ip(B), "log", 0..1)
            .expect("the log of B");
        assert!(!damaged, "a second damaged copy of three");
    }

    /// The disk of A loses a rewrite, then A cuts the file and crashes
    /// before a sync: the crash brings the old bytes back, with their damage
    /// and the space they use.
    #[test]
    fn a_truncation_that_a_crash_undoes_keeps_the_damage() {
        let (mut sim, book) = world();
        let honest = StorageConfiguration {
            clean_crash_probability: 0.0,
            length_survives_crash_probability: 0.0,
            ..StorageConfiguration::fast_local()
        };
        sim.set_storage_config(honest.clone());
        for machine in [A, B, C] {
            append(&mut sim, machine, 0, 1);
        }
        sim.set_storage_config(StorageConfiguration {
            phantom_write_probability: 1.0,
            ..honest.clone()
        });
        append(&mut sim, A, 0, 2);
        sim.set_storage_config(honest);
        sim.refresh_shard_copies(None);
        assert!(book.lost("s").contains(&ip(A)), "the disk lost the rewrite");
        let used = sim
            .process_file_durable_bytes(ip(A), "log")
            .expect("the log of A")
            .len() as u64;
        let provider = sim.storage_provider(ip(A));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let file = provider
                .open("log", OpenOptions::read_write())
                .await
                .expect("open");
            file.set_len(0).await.expect("truncate");
        }));
        sim.simulate_crash_for_process(ip(A), true);
        sim.refresh_shard_copies(None);
        let held = sim
            .process_file_durable_bytes(ip(A), "log")
            .expect("the log of A");
        assert_eq!(held, [1; 100], "the crash undid the truncation");
        assert!(book.lost("s").contains(&ip(A)), "the bytes are still wrong");
        sim.inner
            .read()
            .storage
            .state
            .files
            .values()
            .for_each(|file| {
                if file.owner_ip == ip(A) {
                    assert_eq!(file.image.allocated_bytes(), used);
                }
            });
    }

    /// A cuts damaged bytes off its log and does not sync: its copy is whole
    /// as long as it runs, but a crash can bring the length back, with the
    /// damage. The engine refuses that crash while B has no copy.
    #[test]
    fn a_crash_pays_for_the_damage_past_an_unsynced_truncation() {
        let (mut sim, _book) = world();
        sim.set_storage_config(StorageConfiguration::fast_local());
        for machine in [A, B, C] {
            append(&mut sim, machine, 0, 1);
            append(&mut sim, machine, 1024, 2);
        }
        let damaged = sim
            .corrupt_process_file_bytes_gated(ip(A), "log", 1030..1031)
            .expect("the log of A");
        assert!(damaged, "the first damaged copy of three");
        let provider = sim.storage_provider(ip(A));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let file = provider
                .open("log", OpenOptions::read_write())
                .await
                .expect("open");
            file.set_len(512).await.expect("truncate");
        }));
        assert!(
            sim.admit_fault(&Fault::Wipe(ip(B))).is_ok(),
            "A runs with a whole copy"
        );
        assert!(
            is_rule(&sim.admit_fault(&Fault::Reboot(ip(A)))),
            "the crash can bring the damaged bytes back"
        );
    }

    /// The same with records: the crash of A can bring back the damage of
    /// record 1 alone. It is refused while B has record 1 damaged, and
    /// allowed while B has record 2 damaged.
    #[test]
    fn a_truncation_that_a_crash_undoes_costs_the_record_it_cut() {
        for (on_b, allowed) in [(1024, false), (0, true)] {
            let (mut sim, _book) = world();
            sim.set_storage_config(StorageConfiguration::fast_local());
            for machine in [A, B, C] {
                let provider = sim.storage_provider(ip(machine));
                crate::executor::Executor::new(0).block_on(sim.drive(async move {
                    provider.create_dir_all("d").await.expect("mkdir");
                    let options = OpenOptions::create_write();
                    let file = provider.open("d/j", options).await.expect("open");
                    moonpool_buggify::record!("s", 2, [("d/j", 0..512)]);
                    moonpool_buggify::record!("s", 1, [("d/j", 1024..1536)]);
                    file.write_at(0, &[2; 512]).await.expect("record 2");
                    file.write_at(1024, &[1; 512]).await.expect("record 1");
                    file.sync_all().await.expect("sync");
                    provider.sync_dir("d").await.expect("sync dir");
                }));
            }
            let rot = |sim: &mut SimWorld, machine: &str, at: u64| {
                sim.corrupt_process_file_bytes_gated(ip(machine), "d/j", at..at + 1)
                    .expect("the file")
            };
            assert!(rot(&mut sim, A, 1024), "record 1 of A");
            let provider = sim.storage_provider(ip(A));
            crate::executor::Executor::new(0).block_on(sim.drive(async move {
                let options = OpenOptions::read_write();
                let file = provider.open("d/j", options).await.expect("open");
                file.set_len(512).await.expect("truncate");
            }));
            assert!(rot(&mut sim, B, on_b), "byte {on_b} of B");
            assert_eq!(
                sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(),
                allowed,
                "byte {on_b} of B is damaged"
            );
        }
    }

    /// On `A`: `d/j` holds `zeros` synced zero bytes, then record 1 of `s`
    /// over `0..first` synced, then record 1 declared again over `0..1024`
    /// and written in place, not synced. B and C hold record 1. A crash
    /// that keeps one sector new and the other old leaves neither version:
    /// the engine must see record 1 damaged on A whenever the bytes mix.
    /// Where the rewrite grows the file, its length survives the crash with
    /// probability `length_survives`.
    fn torn_mix(zeros: usize, first: usize, length_survives: f64) {
        for seed in 0..200 {
            let (mut sim, _book) = world();
            sim.set_storage_config(StorageConfiguration {
                clean_crash_probability: 0.0,
                correlated_rollback_probability: 0.0,
                crash_lost_probability: 0.0,
                crash_latent_fault_probability: 0.0,
                length_survives_crash_probability: length_survives,
                ..StorageConfiguration::fast_local()
            });
            for machine in [B, C] {
                write_record(&mut sim, machine, "d/old", Some(1), true);
            }
            let provider = sim.storage_provider(ip(A));
            crate::executor::Executor::new(0).block_on(sim.drive(async move {
                provider.create_dir_all("d").await.expect("mkdir");
                let file = provider
                    .open("d/j", OpenOptions::create_write())
                    .await
                    .expect("open");
                file.write_at(0, &vec![0; zeros]).await.expect("zeros");
                let bytes = 0..u64::try_from(first).expect("small");
                moonpool_buggify::record!("s", 1, [("d/j", bytes)]);
                file.write_at(0, &vec![7; first]).await.expect("record");
                file.sync_all().await.expect("sync");
                provider.sync_dir("d").await.expect("sync dir");
                moonpool_buggify::record!("s", 1, [("d/j", 0..1024)]);
                file.write_at(0, &[9; 1024])
                    .await
                    .expect("unsynced rewrite");
            }));
            crate::sim::rng::set_sim_seed(seed);
            sim.simulate_crash_for_process(ip(A), true);
            let state = &sim.inner.read().storage.state;
            let file = state
                .path_to_file
                .get(&(ip(A), "d/j".to_string()))
                .and_then(|id| state.files.get(id))
                .expect("d/j");
            let bytes = file.image.durable_bytes();
            let new = bytes.len() == 1024 && bytes.iter().all(|byte| *byte == 9);
            let old = bytes[..first].iter().all(|byte| *byte == 7)
                && bytes[first..].iter().all(|byte| *byte == 0);
            let marks = state.copy_marks(ip(A));
            let lost = marks.damaged.contains("s")
                || marks
                    .records
                    .get("s")
                    .is_some_and(|records| records.damaged.contains(&1));
            assert!(
                new || old || lost,
                "seed {seed}: record 1 tore into neither version and the engine counts it kept: {marks:?}"
            );
        }
    }

    /// A rewrite in place that grows over durable zeros: its fresh sector
    /// tears with the rest of the write.
    #[test]
    fn a_record_torn_across_durable_and_fresh_sectors_costs_it() {
        torn_mix(1024, 512, 1.0);
    }

    /// A rewrite in place that grows past the durable end: the sector past
    /// the end goes back to nothing, so only the sector that kept the write
    /// can show that the old record is gone.
    #[test]
    fn a_record_torn_across_the_durable_end_costs_it() {
        for length_survives in [0.0, 0.5, 1.0] {
            torn_mix(512, 512, length_survives);
        }
    }

    /// A rewrite in place over durable bytes: the sector kept old is what
    /// shows the record torn.
    #[test]
    fn a_record_torn_across_kept_old_and_kept_new_costs_it() {
        torn_mix(1024, 1024, 1.0);
    }

    /// The control: the same write over a durable record of the shard
    /// can lose it, so the crash with B wiped is refused.
    #[test]
    fn a_crash_over_a_durable_record_still_costs_it() {
        let (mut sim, book) = world();
        write_record(&mut sim, A, "d/j", Some(1), true);
        write_record(&mut sim, A, "d/j", Some(1), false);
        write_record(&mut sim, C, "d/old", Some(1), true);
        assert!(sim.admit_fault(&Fault::Wipe(ip(B))).is_ok());
        sim.simulate_crash_for_process(ip(B), false);
        sim.wipe_storage_for_process(ip(B));
        book.crash_landed(ip(B));
        book.restarted(ip(B));
        assert!(
            is_rule(&sim.admit_fault(&Fault::Reboot(ip(A)))),
            "A's crash can tear its durable record 1: C alone would keep it"
        );
    }

    #[test]
    fn storage_damage_sees_a_decided_crash() {
        let (mut sim, _book) = world();
        dirty_copy(&mut sim, A, "copy");
        dirty_copy(&mut sim, C, "copy");
        sync(&mut sim, C, "copy");
        assert!(sim.admit_fault(&Fault::Reboot(ip(A))).is_ok());
        assert!(
            is_rule(&sim.admit_fault(&Fault::Damage(ip(C), "s".to_string()))),
            "damage on C with A's dirty crash decided would leave one copy"
        );
    }

    #[test]
    fn a_crash_sees_damage_on_another_copy() {
        let (mut sim, _book) = world();
        dirty_copy(&mut sim, A, "copy");
        dirty_copy(&mut sim, B, "copy");
        sync(&mut sim, B, "copy");
        sim.corrupt_process_file_bytes(ip(B), "copy", 0..512)
            .expect("corrupt");
        assert!(
            is_rule(&sim.admit_fault(&Fault::Reboot(ip(A)))),
            "B is damaged: a dirty crash of A would leave one copy"
        );
        sync(&mut sim, A, "copy");
        assert!(
            sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(),
            "a synced copy survives the crash"
        );
    }

    /// Damage on a copy that is damaged already costs it nothing new, and
    /// still the engine judges it: the copy heals from its other bytes
    /// (the twin of a torn header), and rot there would leave it nothing
    /// to heal from.
    #[test]
    fn damage_on_a_damaged_copy_keeps_the_copies_that_can_heal() {
        let (mut sim, _book) = world();
        for machine in [A, B, C] {
            dirty_copy(&mut sim, machine, "copy");
            sync(&mut sim, machine, "copy");
        }
        sim.corrupt_process_file_bytes(ip(A), "copy", 0..512)
            .expect("corrupt");
        sim.corrupt_process_file_bytes(ip(B), "copy", 0..512)
            .expect("corrupt");
        let more = super::super::records::Hypothesis::damage("copy", 1024..1536);
        let allowed = |sim: &SimWorld| {
            sim.inner
                .read()
                .storage
                .state
                .fault_allowed(ip(A), &more, false)
        };
        assert!(allowed(&sim), "A, B and C can heal: damage piles on A");
        assert!(
            sim.admit_fault(&Fault::Wipe(ip(B))).is_ok(),
            "A and C can heal, and the rule needs two"
        );
        assert!(
            !allowed(&sim),
            "more damage on A would leave only C to heal from"
        );
    }

    #[test]
    fn a_wiped_copy_keeps_until_a_declaration_adds_it_back() {
        let (mut sim, book) = world();
        dirty_copy(&mut sim, A, "copy");
        assert!(sim.admit_fault(&Fault::Wipe(ip(B))).is_ok());
        sim.simulate_crash_for_process(ip(B), false);
        book.crash_landed(ip(B));
        book.restarted(ip(B));
        write_unsynced(&mut sim, A, "unrelated");
        assert!(
            is_rule(&sim.admit_fault(&Fault::Reboot(ip(A)))),
            "B holds no copy: a dirty crash of A would leave one"
        );
        // Restating the set refills nothing: B's copy is still empty.
        book.declare(
            Some(ip(A)),
            Duration::from_secs(1),
            Declaration {
                name: "s".to_string(),
                keep: None,
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "test:2",
                repairs: None,
            },
        );
        assert!(
            is_rule(&sim.admit_fault(&Fault::Reboot(ip(A)))),
            "a restated set keeps B empty"
        );
        // The code drops B, then adds it back once it rebuilt its copy.
        book.declare(
            Some(ip(A)),
            Duration::from_secs(1),
            Declaration {
                name: "s".to_string(),
                keep: None,
                sets: Some(vec![replicas([A, C])]),
                epoch: None,
                site: "test:3",
                repairs: None,
            },
        );
        book.declare(
            Some(ip(A)),
            Duration::from_secs(1),
            Declaration {
                name: "s".to_string(),
                keep: None,
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "test:4",
                repairs: None,
            },
        );
        assert!(
            sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(),
            "the code adds B's rebuilt copy back"
        );
        sim.simulate_crash_for_process(ip(A), true);
        let reports = sim.take_storage_crash_reports();
        let unrelated = reports
            .iter()
            .find(|report| report.path == "unrelated")
            .expect("a report for the unrelated file");
        assert!(
            unrelated
                .resolutions
                .iter()
                .any(|resolution| resolution.outcome == crate::CrashOutcome::Lost),
            "the unrelated file's unsynced sector rolled back: {unrelated:?}"
        );
    }

    /// A shard with no record yet still has copies: a file its code claims
    /// holds one. A wiped machine that a declaration adds back holds
    /// nothing until its code claims a file again.
    #[test]
    fn a_wiped_copy_of_a_claimed_shard_is_empty_until_its_code_claims_again() {
        let (mut sim, book) = world();
        let claim = |sim: &SimWorld, owner: &str| {
            sim.inner.write().storage.claim_file(ip(owner), "s", "meta");
        };
        for machine in [A, B, C] {
            write_unsynced(&mut sim, machine, "meta");
            sync(&mut sim, machine, "meta");
            claim(&sim, machine);
        }
        assert!(sim.admit_fault(&Fault::Wipe(ip(B))).is_ok());
        sim.simulate_crash_for_process(ip(B), false);
        sim.wipe_storage_for_process(ip(B));
        book.crash_landed(ip(B));
        book.restarted(ip(B));
        let declare = |members: [&str; 3], n: u32| {
            book.declare(
                Some(ip(A)),
                Duration::from_secs(u64::from(n)),
                Declaration {
                    name: "s".to_string(),
                    keep: None,
                    sets: Some(vec![replicas(members)]),
                    epoch: None,
                    site: "test:claim",
                    repairs: None,
                },
            );
        };
        // The disks are read before a declaration is judged.
        sim.inner.read().storage.state.refresh_shards(None);
        declare([A, C, C], 1);
        declare([A, B, C], 2);
        write_unsynced(&mut sim, A, "unrelated");
        assert!(
            is_rule(&sim.admit_fault(&Fault::Reboot(ip(A)))),
            "B's code claimed nothing since its wipe: a dirty crash of A leaves C alone"
        );
        write_unsynced(&mut sim, B, "meta");
        sync(&mut sim, B, "meta");
        claim(&sim, B);
        assert!(
            sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(),
            "B's store is there again: B and C keep the rule"
        );
    }

    /// Damage with no key in a directory whose file a shard claims costs
    /// that shard alone, also while the directory holds no record (a store
    /// that compacted into new files, or one that holds nothing yet): never
    /// every shard on the machine.
    #[test]
    fn damage_in_a_claimed_directory_costs_only_the_claiming_shard() {
        let (mut sim, book) = world();
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: "t".to_string(),
                keep: Some(Keep::Majority),
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "test:unkeyed",
                repairs: None,
            },
        );
        for machine in [A, B, C] {
            let provider = sim.storage_provider(ip(machine));
            crate::executor::Executor::new(0).block_on(sim.drive(async move {
                provider.create_dir_all("store").await.expect("create dir");
                provider.sync_dir(".").await.expect("sync dir");
            }));
            write_unsynced(&mut sim, machine, "store/meta");
            sync(&mut sim, machine, "store/meta");
            sim.inner
                .write()
                .storage
                .claim_file(ip(machine), "s", "store/meta");
        }
        sim.corrupt_process_file_bytes(ip(A), "store/meta", 0..512)
            .expect("corrupt");
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        assert!(
            marks.damaged.contains("s"),
            "the damage is in the store of s: {marks:?}"
        );
        assert!(
            !marks.damaged.contains("t"),
            "t claims nothing in the store: {marks:?}"
        );
    }

    /// One file may hold the copies of two shards (a store that two shards
    /// count, such as a member of a set and of a pool): damage with no key
    /// there costs both, and nothing else on the machine.
    #[test]
    fn a_file_claimed_for_two_shards_costs_both_when_damaged() {
        let (mut sim, book) = world();
        for name in ["p", "u"] {
            book.declare(
                Some(ip(A)),
                Duration::ZERO,
                Declaration {
                    name: name.to_string(),
                    keep: Some(Keep::Majority),
                    sets: Some(vec![replicas([A, B, C])]),
                    epoch: None,
                    site: "test:two",
                    repairs: None,
                },
            );
        }
        let provider = sim.storage_provider(ip(A));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            provider.create_dir_all("store").await.expect("create dir");
            provider.create_dir_all("other").await.expect("create dir");
            provider.sync_dir(".").await.expect("sync dir");
        }));
        write_unsynced(&mut sim, A, "store/meta");
        sync(&mut sim, A, "store/meta");
        write_unsynced(&mut sim, A, "other/meta");
        sync(&mut sim, A, "other/meta");
        {
            let mut inner = sim.inner.write();
            inner.storage.claim_file(ip(A), "s", "store/meta");
            inner.storage.claim_file(ip(A), "p", "store/meta");
            inner.storage.claim_file(ip(A), "u", "other/meta");
        }
        sim.corrupt_process_file_bytes(ip(A), "store/meta", 0..512)
            .expect("corrupt");
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        assert!(
            marks.damaged.contains("s") && marks.damaged.contains("p"),
            "the damage is in the store of s and p: {marks:?}"
        );
        assert!(
            !marks.damaged.contains("u"),
            "u claims nothing in the store: {marks:?}"
        );
    }

    /// A file claimed for a family of shards counts for every shard whose
    /// name starts with the prefix, also one declared after the claim, and
    /// only on the machines that the shard names; a wipe forgets the claim.
    #[test]
    fn a_file_claimed_for_a_family_costs_each_shard_of_it() {
        let (mut sim, book) = world();
        let declare = |name: &str, members: Vec<Replica>| {
            book.declare(
                Some(ip(A)),
                Duration::ZERO,
                Declaration {
                    name: name.to_string(),
                    keep: Some(Keep::Majority),
                    sets: Some(vec![members]),
                    epoch: None,
                    site: "test:family",
                    repairs: None,
                },
            );
        };
        declare("mm set", replicas([A, B, C]));
        declare("other", replicas([A, B, C]));
        let provider = sim.storage_provider(ip(A));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            provider.create_dir_all("store").await.expect("create dir");
            provider.sync_dir(".").await.expect("sync dir");
        }));
        write_unsynced(&mut sim, A, "store/meta");
        sync(&mut sim, A, "store/meta");
        sim.inner
            .write()
            .storage
            .claim_family(ip(A), "mm ", "store/meta");
        // Declared after the claim, under the prefix: it counts too.
        declare("mm booking by x", replicas([A, B]));
        // Under the prefix, but A is not a member: no copy on A.
        declare("mm booking by y", replicas([B, C]));
        let claimed: BTreeSet<String> = sim
            .inner
            .read()
            .storage
            .state
            .claimed_on(ip(A))
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            claimed,
            BTreeSet::from(["mm booking by x".to_string(), "mm set".to_string()])
        );
        sim.corrupt_process_file_bytes(ip(A), "store/meta", 0..512)
            .expect("corrupt");
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        assert!(
            marks.damaged.contains("mm set") && marks.damaged.contains("mm booking by x"),
            "the damage is in the store of the family: {marks:?}"
        );
        assert!(
            !marks.damaged.contains("other"),
            "other claims nothing in the store: {marks:?}"
        );
        sim.inner.write().storage.wipe_process(ip(A));
        assert!(
            sim.inner.read().storage.state.claimed_on(ip(A)).is_empty(),
            "a wipe forgets the claim"
        );
    }

    /// Each shard whose copy on A counts as damaged, whole or in a record.
    fn damaged_on_a(sim: &SimWorld) -> BTreeSet<String> {
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        marks
            .damaged
            .into_iter()
            .chain(marks.records.into_keys())
            .collect()
    }

    /// The code of A says, through `shard!`, that `name` lives on A, B and C.
    fn declare_live(sim: &mut SimWorld, name: &'static str) {
        owned(sim, A, async move {
            let members = [A, B, C].map(str::to_string);
            moonpool_buggify::shard!(name, keep = Keep::Majority, members = members);
        });
    }

    /// A store of a family, with a record of no shard in it: its last shard
    /// `fam 1` ends, and the store stays on the disk with its damage, on a
    /// record or on bytes with no record. That damage was the cost of the
    /// shard that ended, so it costs no other shard of the machine. (paros
    /// journal-sim, two journals on the same machines, level top: journal 1
    /// ended its last matchmaker shard, and an old record of that store that
    /// did not read then cost every shard of journal 2.)
    #[test]
    fn damage_in_a_store_of_a_family_ends_with_its_last_shard() {
        for bare in [false, true] {
            let mut sim = family_store(bare);
            declare_live(&mut sim, "fam 1");
            declare_live(&mut sim, "fam 2");
            strike(&mut sim, "d/meta");
            assert_eq!(damaged_on_a(&sim), names(&["fam 1", "fam 2"]), "{bare}");
            end_shard(&mut sim, "fam 1");
            assert_eq!(damaged_on_a(&sim), names(&["fam 2"]), "{bare}");
            end_shard(&mut sim, "fam 2");
            assert_eq!(damaged_on_a(&sim), names(&[]), "{bare}");
            // The store is a copy of a later shard of the family.
            declare_live(&mut sim, "fam 3");
            assert_eq!(damaged_on_a(&sim), names(&["fam 3"]), "{bare}");
        }
    }

    /// The shards of a family ended while its store had no damage: it may
    /// still be the copy of a later shard, so a fault there is not free. The
    /// same holds before the first shard, and once a later shard lived there
    /// and the damage of an earlier one is repaired.
    #[test]
    fn a_whole_store_of_a_family_with_no_shard_costs_the_machine() {
        for bare in [false, true] {
            for lives in 0..3 {
                let mut sim = family_store(bare);
                for life in 0..lives {
                    declare_live(&mut sim, "fam 1");
                    if life == 0 && lives == 2 {
                        strike(&mut sim, "d/meta");
                        end_shard(&mut sim, "fam 1");
                        declare_live(&mut sim, "fam 1");
                        write_store(&mut sim, "d/meta", bare);
                    }
                    end_shard(&mut sim, "fam 1");
                }
                assert_eq!(damaged_on_a(&sim), names(&[]), "bare {bare}, {lives}");
                strike(&mut sim, "d/meta");
                assert_eq!(damaged_on_a(&sim), names(&["s"]), "bare {bare}, {lives}");
            }
        }
    }

    /// The same when a crash takes the name of the store.
    #[test]
    fn a_lost_store_of_a_family_ends_with_its_last_shard() {
        for bare in [false, true] {
            let mut sim = family_store(bare);
            let name = (ip(A), "d/meta".to_string());
            sim.inner.write().storage.state.durable_paths.remove(&name);
            let book = sim.inner.read().storage.shard_book().cloned();
            crash_a(&mut sim, &book.expect("the book"));
            assert!(!sim.inner.read().storage.state.lost_entries.is_empty());
            declare_live(&mut sim, "fam 1");
            assert_eq!(damaged_on_a(&sim), names(&["fam 1"]), "bare {bare}");
            end_shard(&mut sim, "fam 1");
            assert_eq!(damaged_on_a(&sim), names(&[]), "bare {bare}");
        }
    }

    /// Each store of the family is judged alone: the damage of one hides
    /// none of the other, and a loss in one gives no owner to a whole one.
    #[test]
    fn each_store_of_a_family_ends_alone() {
        for [bad, other] in [["d/meta", "g/meta"], ["g/meta", "d/meta"]] {
            for lost in [false, true] {
                for both in [false, true] {
                    let case = format!("{bad} lost {lost}, both {both}");
                    let mut sim = family_store(true);
                    write_store(&mut sim, "g/meta", true);
                    declare_live(&mut sim, "fam 1");
                    if lost {
                        let name = (ip(A), bad.to_string());
                        sim.inner.write().storage.state.durable_paths.remove(&name);
                        let book = sim.inner.read().storage.shard_book().cloned();
                        crash_a(&mut sim, &book.expect("the book"));
                    } else {
                        strike(&mut sim, bad);
                    }
                    if both {
                        strike(&mut sim, other);
                    }
                    end_shard(&mut sim, "fam 1");
                    assert_eq!(damaged_on_a(&sim), names(&[]), "{case}");
                    if !both {
                        strike(&mut sim, other);
                        assert_eq!(damaged_on_a(&sim), names(&["s"]), "{case}");
                    }
                }
            }
        }
    }

    /// A store in `d/meta` on A that the family `fam` claims, with a record
    /// that names no shard unless `bare`. The shard `s` is on A too, with a
    /// store of its own in `e/f`. Declarations go through `shard!`.
    fn family_store(bare: bool) -> SimWorld {
        let (mut sim, book) = world();
        sim.set_storage_config(StorageConfiguration {
            unsynced_dir_entry_loss_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        let sink = crate::runner::shard::ShardSink::new(book, sim.downgrade());
        moonpool_buggify::shard::set_sink(Box::new(sink));
        write_on(&mut sim, A, &[("e/f", Said::Record(1))], true);
        write_store(&mut sim, "d/meta", bare);
        sim
    }

    fn write_store(sim: &mut SimWorld, path: &'static str, bare: bool) {
        let provider = sim.storage_provider(ip(A));
        owned(sim, A, async move {
            let directory = parent_directory(path);
            provider.create_dir_all(directory).await.expect("mkdir");
            provider.sync_dir(".").await.expect("sync dir");
            let file = provider
                .open(path, OpenOptions::create_write())
                .await
                .expect("open");
            if !bare {
                moonpool_buggify::record!("", 1, [(path, 0..512)]);
            }
            file.write_at(0, &[7; 512]).await.expect("write");
            file.sync_all().await.expect("sync");
            provider.sync_dir(directory).await.expect("sync dir");
            moonpool_buggify::record::claim_family("fam", path);
        });
    }

    fn strike(sim: &mut SimWorld, path: &str) {
        sim.corrupt_process_file_bytes(ip(A), path, 0..512)
            .expect("corrupt");
    }

    /// The code of A ends the shard `name`.
    fn end_shard(sim: &mut SimWorld, name: &'static str) {
        owned(sim, A, async move {
            moonpool_buggify::shard!(name, gone);
        });
    }

    fn names(shards: &[&str]) -> BTreeSet<String> {
        shards.iter().map(ToString::to_string).collect()
    }

    /// A `shard!` call that repeats the terms of its shard reads no disk: the
    /// engine still sees what its last read showed. A call that changes a
    /// term reads the disks, and so does the read before a judgement.
    #[test]
    fn only_a_declaration_that_changes_a_term_reads_the_disks() {
        let calls: [(&str, bool, fn()); 8] = [
            ("the sets again", false, || {
                moonpool_buggify::shard!("s", members = [A, B, C]);
            }),
            ("the rule again", false, || {
                moonpool_buggify::shard!("s", keep = Keep::Majority, members = [C, B, A]);
            }),
            ("it repairs, again", false, || {
                moonpool_buggify::shard!("s", members = [A, B, C], repairs = true);
            }),
            ("gone and back", true, || {
                moonpool_buggify::shard!("s", gone);
                moonpool_buggify::shard!("s", keep = Keep::Majority, members = [A, B, C]);
            }),
            ("another rule", true, || {
                moonpool_buggify::shard!("s", keep = Keep::AtLeast(1), members = [A, B, C]);
            }),
            ("another set", true, || {
                moonpool_buggify::shard!("s", members = [A, B]);
            }),
            ("a move", true, || {
                moonpool_buggify::shard!("s", members = [A, B, C], next = [A, B]);
            }),
            ("no repair", true, || {
                moonpool_buggify::shard!("s", members = [A, B, C], repairs = false);
            }),
        ];
        for (case, reads, call) in calls {
            let (mut sim, book) = world();
            sink_of(&sim, &book);
            write_record(&mut sim, A, "d/f", None, true);
            sim.refresh_shard_copies(None);
            // Damage that no read showed yet.
            let hit = (sim.inner.write().storage).corrupt_bytes(ip(A), "d/f", 0..512);
            hit.expect("corrupt");
            assert!(!book.knows_damaged(ip(A), "s"), "{case}: no read yet");
            call();
            assert_eq!(book.knows_damaged(ip(A), "s"), reads, "{case}");
            sim.refresh_shard_copies(None);
            assert!(book.knows_damaged(ip(A), "s"), "{case}: a read shows it");
        }
        moonpool_buggify::shard::clear_sink();
    }

    /// The calls of `shard!` land in `book`.
    fn sink_of(sim: &SimWorld, book: &ShardBook) {
        let sink = crate::runner::shard::ShardSink::new(book.clone(), sim.downgrade());
        moonpool_buggify::shard::set_sink(Box::new(sink));
    }

    /// The code says the terms of its shard again.
    fn restate() {
        moonpool_buggify::shard!("s", members = [A, B, C]);
    }

    /// The workload retires a machine just after a fault that no read showed
    /// yet. The fault took the last copy that the rule allows, so the loss of
    /// the retired copy is the workload's, not the engine's.
    #[test]
    fn a_retired_machine_counts_after_the_fault_before_it() {
        let (mut sim, book) = world();
        sink_of(&sim, &book);
        for at in [A, B, C] {
            write_record(&mut sim, at, "d/f", Some(1), true);
        }
        sim.refresh_shard_copies(None);
        let placed = sim.corrupt_process_file_bytes_gated(ip(A), "d/f", 0..512);
        assert!(placed.expect("file"));
        restate();
        sim.retired_in_shards(ip(C));
        sim.refresh_shard_copies(None);
        assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
        assert_eq!(book.below_rule().len(), 1, "one copy is left of three");
        moonpool_buggify::shard::clear_sink();
    }

    /// The rule has room for damage on B and C. Then the code asks for one
    /// copy more: no new fault lands, and the shard is short of a copy until
    /// the code writes one of the two again. No read of the disks comes from
    /// the test: the view reads them itself.
    #[test]
    fn a_call_that_asks_for_more_copies_shows_the_shard_below_its_rule() {
        let (mut sim, book) = world();
        sink_of(&sim, &book);
        book.set_world(sim.downgrade());
        let shards = crate::runner::shard::Shards::new(book);
        let call = |keep| moonpool_buggify::shard!("s", keep = keep, members = [A, B, C]);
        call(Keep::AtLeast(1));
        for at in [A, B, C] {
            write_record(&mut sim, at, "d/f", Some(1), true);
        }
        for at in [B, C] {
            let placed = sim.corrupt_process_file_bytes_gated(ip(at), "d/f", 0..512);
            assert!(placed.expect("file"), "the rule has room for {at}");
        }
        assert_eq!(shards.below_rule(), Vec::new(), "A holds the one copy");
        call(Keep::Majority);
        let below = shards.below_rule();
        assert_eq!(
            below.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["shard `s` keeps 1 clean copies of 3 and needs 2"]
        );
        write_record(&mut sim, B, "d/f", Some(1), true);
        assert_eq!(shards.below_rule(), Vec::new(), "the code wrote B again");
        moonpool_buggify::shard::clear_sink();
    }

    /// One read shows a fault on C, and a record that the code of A holds
    /// with a part that never landed. The fault came first, whatever the
    /// order of the machines.
    #[test]
    fn a_hole_of_the_code_counts_after_the_fault_before_it() {
        let (mut sim, book) = cut_record();
        sink_of(&sim, &book);
        sim.refresh_shard_copies(None);
        assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
        let placed = sim.corrupt_process_file_bytes_gated(ip(C), "d/data", 0..1);
        assert!(placed.expect("file"));
        restate();
        say_again_on(&mut sim, A, true, None);
        sim.refresh_shard_copies(None);
        assert_eq!(book.tick(Duration::from_millis(2)), Vec::new());
        assert_eq!(book.below_rule().len(), 1, "B holds the one good record");
        moonpool_buggify::shard::clear_sink();
    }

    /// A call that repeats the terms cancels a decided wipe that the shard
    /// cannot take any more, also for a loss that no read showed yet.
    #[test]
    fn the_same_terms_again_cancel_a_wipe_that_the_shard_needs() {
        // The code of A holds a record with a part that never landed.
        let (mut sim, book) = cut_record();
        sink_of(&sim, &book);
        let wipe = Fault::Wipe(ip(C));
        sim.admit_fault(&wipe).expect("A and B stay");
        say_again_on(&mut sim, A, true, None);
        restate();
        assert!(book.cancelled_wipe(ip(C)).is_some(), "a hole on A");

        // The first record of the shard lands on A, so B and C hold none.
        let (mut sim, book) = world();
        sink_of(&sim, &book);
        restate();
        sim.admit_fault(&wipe).expect("A and B stay");
        write_record(&mut sim, A, "d/f", Some(1), true);
        restate();
        assert!(book.cancelled_wipe(ip(C)).is_some(), "the first record");
        moonpool_buggify::shard::clear_sink();
    }

    /// A crash that loses an unsynced directory costs the copy until a
    /// directory is there again, as a lost file does until a file is.
    #[test]
    fn a_lost_directory_costs_the_copy_until_it_is_there_again() {
        let (mut sim, _book) = world();
        sim.set_storage_config(StorageConfiguration {
            unsynced_dir_entry_loss_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        let make_dir = |sim: &mut SimWorld| {
            let provider = sim.storage_provider(ip(A));
            crate::executor::Executor::new(0).block_on(sim.drive(async move {
                provider.create_dir_all("store").await.expect("create dir");
            }));
        };
        let damaged = |sim: &SimWorld| sim.inner.read().storage.state.copy_marks(ip(A)).damaged;
        make_dir(&mut sim);
        sim.simulate_crash_for_process(ip(A), false);
        assert!(
            damaged(&sim).contains("s"),
            "the crash lost the unsynced directory, and the copy with it"
        );
        make_dir(&mut sim);
        assert!(
            damaged(&sim).is_empty(),
            "the directory is there again: {:?}",
            damaged(&sim)
        );
    }

    /// A world where a crash loses each new name with this probability. `t`
    /// must keep its one copy, on A, and has a record there in `e/t`; `s`
    /// has its copies on B and C too.
    fn losing_names(probability: f64) -> (SimWorld, ShardBook) {
        let (mut sim, book) = world();
        sim.set_storage_config(StorageConfiguration {
            unsynced_dir_entry_loss_probability: probability,
            ..StorageConfiguration::fast_local()
        });
        write_on_a(&mut sim, &[("e/t", Said::OtherRecord(1))], true);
        for machine in [B, C] {
            write_record(&mut sim, machine, "d/old", Some(1), true);
        }
        (sim, book)
    }

    /// A loses power, and the engine judges each name it loses with every
    /// copy still counted as whole.
    fn crash_judged(sim: &mut SimWorld) {
        sim.simulate_crash_for_process(ip(A), true);
        sim.refresh_shard_copies(None);
    }

    /// `owner` writes record 1 or 2 of `s` with every byte `value`, in the one
    /// sector of `d/two` that they share, and syncs it when `synced`.
    fn write_beside(sim: &mut SimWorld, owner: &str, id: u64, (value, synced): (u8, bool)) {
        let provider = sim.storage_provider(ip(owner));
        let bytes = (id - 1) * 200..id * 200;
        owned(sim, owner, async move {
            provider.create_dir_all("d").await.expect("mkdir");
            let options = OpenOptions::new().read(true).write(true).create(true);
            let file = provider.open("d/two", options).await.expect("open");
            moonpool_buggify::record!("s", id, [("d/two", bytes.clone())]);
            file.write_at(bytes.start, &[value; 200])
                .await
                .expect("write");
            if synced {
                file.sync_all().await.expect("sync");
                provider.sync_dir("d").await.expect("sync dir");
            }
        });
    }

    /// The records of `s` that the engine counts as damaged on A.
    fn records_damaged_on_a(sim: &SimWorld) -> BTreeSet<u64> {
        let world = sim.inner.read();
        let view = world
            .storage
            .state
            .record_view(ip(A), &Hypothesis::default());
        view.damaged.iter().map(|(_, id)| *id).collect()
    }

    /// Two records share a sector. A crash, or a writeback that fails, gives
    /// one of them its old bytes back, and the code then writes the other
    /// again: that repairs no byte of the first, which stays damaged until the
    /// code writes it again. (Seed 15121764477364851725 of `sim-shards`.) The
    /// other record never lost a byte, so nothing marks it, not even before
    /// that write: a store that repairs nothing never writes it for that.
    /// (Seed 136196905261404835 of `sim-shards`.)
    #[test]
    fn a_write_beside_a_rolled_back_record_does_not_repair_it() {
        for crash in [true, false] {
            let (mut sim, book) = world();
            let quiet = StorageConfiguration {
                clean_crash_probability: 0.0,
                // Every dirty sector keeps its old bytes.
                correlated_rollback_probability: 1.0,
                length_survives_crash_probability: 1.0,
                ..StorageConfiguration::fast_local()
            };
            sim.set_storage_config(quiet.clone());
            declare_on_all(&book, "s", Keep::Majority, None);
            for machine in [A, B, C] {
                write_beside(&mut sim, machine, 1, (1, true));
                write_beside(&mut sim, machine, 2, (2, true));
            }
            sim.refresh_shard_copies(None);
            if !crash {
                sim.set_storage_config(StorageConfiguration {
                    writeback_error_probability: 1.0,
                    writeback_error_revert_probability: 1.0,
                    ..quiet.clone()
                });
            }
            write_beside(&mut sim, A, 2, (3, false));
            if crash {
                crash_judged(&mut sim);
            }
            sim.set_storage_config(quiet);
            let two = BTreeSet::from([2]);
            assert_eq!(
                records_damaged_on_a(&sim),
                two,
                "crash {crash}: only the record that lost its bytes"
            );
            write_beside(&mut sim, A, 1, (4, false));
            assert_eq!(
                records_damaged_on_a(&sim),
                two,
                "crash {crash}: not repaired"
            );
            write_beside(&mut sim, A, 2, (5, false));
            assert_eq!(
                records_damaged_on_a(&sim),
                BTreeSet::new(),
                "crash {crash}: whole"
            );
        }
    }

    /// The records of `d/two` on A with a byte that is not `value`.
    fn records_read_wrong_on_a(sim: &SimWorld, value: u8) -> BTreeSet<u64> {
        let world = sim.inner.read();
        let state = &world.storage.state;
        let image = &state.files[&state.path_to_file[&(ip(A), "d/two".to_string())]].image;
        let mut bytes = [0; 400];
        image.read(0, &mut bytes).expect("read");
        (0..400)
            .filter(|at| bytes[*at] != value)
            .map(|at| at as u64 / 200 + 1)
            .collect()
    }

    /// Two records share a sector. A latent fault makes one byte of it read
    /// wrong, so it damages the record that holds this byte and not the other
    /// one. (Seed 3305625495427139026 of `sim-shards`.) The wrong byte stays
    /// where it is when rot or a new length changes the sector around it: the
    /// engine judged no fault on the other record. A write to the sector ends
    /// the fault.
    #[test]
    fn a_latent_fault_damages_the_one_record_that_reads_wrong() {
        let mut struck = BTreeSet::new();
        for value in 1..20 {
            for change in ["none", "rot", "grow", "shrink"] {
                let (mut sim, book) = world();
                declare_on_all(&book, "s", Keep::Majority, None);
                for id in [1, 2] {
                    write_beside(&mut sim, A, id, (value, true));
                }
                let provider = sim.storage_provider(ip(A));
                let resize = move |sim: &mut SimWorld, size: u64| {
                    let provider = provider.clone();
                    owned(sim, A, async move {
                        let options = OpenOptions::read_write();
                        let file = provider.open("d/two", options).await.expect("open");
                        file.set_len(size).await.expect("set_len");
                    });
                };
                resize(&mut sim, 500);
                {
                    let mut world = sim.inner.write();
                    let name = (ip(A), "d/two".to_string());
                    let file_id = world.storage.state.path_to_file[&name];
                    world.storage.plant_latent(file_id, 0);
                }
                let wrong = records_read_wrong_on_a(&sim, value);
                match (change, wrong.first()) {
                    ("rot", Some(id)) => {
                        let mut world = sim.inner.write();
                        let state = &mut world.storage.state;
                        let file_id = state.path_to_file[&(ip(A), "d/two".to_string())];
                        let image = &mut state.files.get_mut(&file_id).expect("file").image;
                        let at = (id - 1) * 200;
                        assert!(image.corrupt_bytes(at..at + 1), "rot lands");
                    }
                    ("grow", _) => resize(&mut sim, 1024),
                    ("shrink", _) => resize(&mut sim, 450),
                    _ => {}
                }
                assert_eq!(
                    records_read_wrong_on_a(&sim, value),
                    wrong,
                    "{change}: the wrong byte stays, value {value}"
                );
                assert_eq!(records_damaged_on_a(&sim), wrong, "{change}: value {value}");
                struck.extend(wrong);
                for id in [1, 2] {
                    write_beside(&mut sim, A, id, (value, true));
                }
                assert_eq!(records_damaged_on_a(&sim), BTreeSet::new(), "whole");
            }
        }
        assert_eq!(struck, BTreeSet::from([1, 2]), "both records get a turn");
    }

    /// A record is durable, and the rest of its sector holds zeros. The
    /// writeback of a second record on these zeros fails, and a later sync
    /// reports success. When the bytes are gone (the cache dropped them, or a
    /// crash did), the engine still counts the loss: with no key left on the
    /// zeros, it is on the whole sector, until a write there.
    #[test]
    fn a_failed_write_over_zeros_beside_a_record_is_a_loss() {
        for revert in [true, false] {
            let (mut sim, book) = world();
            let quiet = StorageConfiguration {
                clean_crash_probability: 0.0,
                correlated_rollback_probability: 1.0,
                length_survives_crash_probability: 1.0,
                ..StorageConfiguration::fast_local()
            };
            sim.set_storage_config(quiet.clone());
            declare_on_all(&book, "s", Keep::Majority, None);
            for machine in [A, B, C] {
                write_beside(&mut sim, machine, 1, (1, true));
                let provider = sim.storage_provider(ip(machine));
                owned(&mut sim, machine, async move {
                    let options = OpenOptions::read_write();
                    let file = provider.open("d/two", options).await.expect("open");
                    file.set_len(512).await.expect("set_len");
                    file.sync_all().await.expect("sync");
                });
            }
            sim.refresh_shard_copies(None);
            sim.set_storage_config(StorageConfiguration {
                writeback_error_probability: 1.0,
                writeback_error_revert_probability: f64::from(u8::from(revert)),
                ..quiet.clone()
            });
            write_beside(&mut sim, A, 2, (2, false));
            sim.set_storage_config(quiet);
            if !revert {
                crash_judged(&mut sim);
            }
            assert_eq!(
                records_read_wrong_on_a(&sim, 1),
                BTreeSet::from([2]),
                "revert {revert}: the write is gone"
            );
            assert!(
                !records_damaged_on_a(&sim).is_empty(),
                "revert {revert}: the loss counts"
            );
            write_beside(&mut sim, A, 2, (3, false));
            assert_eq!(
                records_damaged_on_a(&sim),
                BTreeSet::new(),
                "revert {revert}: whole"
            );
        }
    }

    /// A crash keeps the length of an unsynced append, and garbage where the
    /// append was. Those bytes were never durable, so a shorter append over
    /// them leaves no damage behind.
    #[test]
    fn garbage_past_the_durable_end_is_no_rolled_back_record() {
        let (mut sim, book) = world();
        sim.set_storage_config(StorageConfiguration {
            clean_crash_probability: 0.0,
            correlated_rollback_probability: 1.0,
            length_survives_crash_probability: 1.0,
            garbage_fill_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        declare_on_all(&book, "s", Keep::Majority, None);
        write_beside(&mut sim, A, 1, (1, true));
        write_beside(&mut sim, A, 2, (2, false));
        crash_judged(&mut sim);
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let options = OpenOptions::read_write();
            let file = provider.open("d/two", options).await.expect("open");
            assert_eq!(file.size().await.expect("size"), 400, "the length stays");
            moonpool_buggify::record!("s", 3, [("d/two", 200..300)]);
            file.write_at(200, &[3; 100]).await.expect("write");
            file.sync_all().await.expect("sync");
        });
        let world = sim.inner.read();
        let state = &world.storage.state;
        let view = state.record_view(ip(A), &Hypothesis::default());
        assert!(view.is_clean(), "no damage is left: {view:?}");
    }

    /// The program deletes a file, keeps it open, and makes a new one of the
    /// same name. A crash takes a write to the deleted file: the new file
    /// loses nothing.
    #[test]
    fn a_crash_of_a_deleted_file_marks_no_file_of_its_name() {
        let (mut sim, book) = world();
        sim.set_storage_config(StorageConfiguration {
            clean_crash_probability: 0.0,
            correlated_rollback_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        declare_on_all(&book, "s", Keep::Majority, None);
        write_beside(&mut sim, A, 1, (1, true));
        let provider = sim.storage_provider(ip(A));
        let (keep, kept) = futures::channel::oneshot::channel();
        owned(&mut sim, A, async move {
            let options = OpenOptions::read_write();
            let old = provider.open("d/two", options).await.expect("open");
            provider.delete("d/two").await.expect("delete");
            provider.sync_dir("d").await.expect("sync dir");
            assert!(keep.send(old).is_ok(), "the test holds the file");
        });
        write_beside(&mut sim, A, 1, (2, true));
        let old = futures::executor::block_on(kept).expect("the old file");
        crate::executor::Executor::new(0).block_on(sim.drive(async {
            old.write_at(0, &[9; 200]).await.expect("write");
        }));
        crash_judged(&mut sim);
        assert_eq!(records_damaged_on_a(&sim), BTreeSet::new());
    }

    /// The directories and the files that A made, whether the store of `t`
    /// repairs its damage, and whether a crash may take the directory.
    type LostDirectory = (
        &'static [&'static str],
        &'static [TestFile],
        Option<bool>,
        bool,
    );

    fn has_directory(sim: &SimWorld, directory: &str) -> bool {
        let name = (ip(A), directory.to_string());
        let world = sim.inner.read();
        world.storage.state.directories.contains(&name)
    }

    /// A crash takes the entry of a directory, and the files in it. They
    /// say whose store it was: the loss costs that shard, and no other one
    /// on the machine. (Seed 8611415725427078190 of `sim-shards`.) What
    /// says nothing about its store costs every shard. `t` has no room, so
    /// a loss that costs `t` is refused.
    #[test]
    fn a_lost_directory_costs_the_shards_of_its_files() {
        const NEW: &[&str] = &["new"];
        const NESTED: &[&str] = &["new/x", "new/y"];
        let cases: &[LostDirectory] = &[
            (NEW, &[("new/f", Said::Record(1))], None, true),
            (NEW, &[("new/f", Said::Claim)], None, true),
            (NEW, &[("new/f", Said::OtherRecord(1))], None, false),
            (NEW, &[("new/f", Said::OtherClaim)], None, false),
            (NEW, &[("new/f", Said::Nothing)], None, false),
            (
                NEW,
                &[("new/f", Said::Record(1)), ("new/g", Said::Nothing)],
                None,
                true,
            ),
            (
                NEW,
                &[("new/f", Said::Claim), ("new/g", Said::Nameless)],
                None,
                true,
            ),
            (NEW, &[("new/f", Said::Nameless)], None, false),
            (NESTED, &[("new/x/f", Said::Record(1))], None, true),
            (NESTED, &[("new/x/f", Said::OtherRecord(1))], None, false),
            (
                NESTED,
                &[("new/x/f", Said::Record(1)), ("new/y/g", Said::Nothing)],
                None,
                false,
            ),
            (
                NESTED,
                &[("new/x/f", Said::Record(1)), ("new/y/g", Said::Nameless)],
                None,
                false,
            ),
            // A store that repairs nothing pays for a record it lost.
            (NEW, &[("new/f", Said::OtherRecord(1))], Some(false), false),
            (NEW, &[("new/f", Said::Nameless)], Some(false), false),
            (
                NEW,
                &[("new/f", Said::OtherClaim), ("new/g", Said::Nameless)],
                Some(false),
                false,
            ),
            (
                NESTED,
                &[("new/x/f", Said::Record(1)), ("new/y/g", Said::Nothing)],
                Some(false),
                true,
            ),
        ];
        for (number, (dirs, files, repairs, lost)) in cases.iter().enumerate() {
            let (mut sim, book) = losing_names(1.0);
            write_in_new(&mut sim, dirs, files);
            declare_on_a(&book, "t", *repairs);
            crash_judged(&mut sim);
            assert_eq!(!has_directory(&sim, "new"), *lost, "case {number}: lost");
            assert!(!book.knows_damaged(ip(A), "t"), "case {number}: `t`");
            assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
        }
    }

    /// A crash takes back a directory with no file in it. The code wrote
    /// nothing there, so the copy of `t` in another directory is whole, also
    /// when its first record comes after the crash, and also once the code
    /// drops that store. A directory with a file that says nothing about its
    /// store still costs every shard.
    #[test]
    fn an_empty_directory_that_a_crash_takes_back_costs_no_store() {
        const META: &[TestFile] = &[("meta", Said::OtherRecord(1))];
        const FILE: &[TestFile] = &[("new/f", Said::Nothing)];
        for (dirs, files, named_before, costs) in [
            (&["new"][..], &[][..], true, false),
            (&["new"], &[], false, false),
            (&["new/x", "new/y"], &[], false, false),
            (&["new"], FILE, false, true),
        ] {
            let (mut sim, book) = world();
            sim.set_storage_config(StorageConfiguration {
                unsynced_dir_entry_loss_probability: 1.0,
                ..StorageConfiguration::fast_local()
            });
            if named_before {
                write_on_a(&mut sim, META, true);
            }
            write_in_new(&mut sim, dirs, files);
            crash_judged(&mut sim);
            assert!(!has_directory(&sim, "new"), "{dirs:?}: nothing is at stake");
            if !named_before {
                write_on_a(&mut sim, META, true);
            }
            declare_on_a(&book, "t", None);
            sim.refresh_shard_copies(None);
            assert_eq!(book.knows_damaged(ip(A), "t"), costs, "{dirs:?}");
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                provider.delete("meta").await.expect("delete");
            });
            let marks = sim.inner.read().storage.state.copy_marks(ip(A));
            assert_eq!(marks.damaged.contains("t"), costs, "{dirs:?}: deleted");
        }
    }

    /// The code creates the files of a new store, and its boot ends before the
    /// first byte. The crash takes the names back, one at a time: they held
    /// nothing, so the copy of `t` in another directory is whole, also when
    /// its first record comes after the crash. It costs every shard when one
    /// of the files has a byte, or when the directory held an unnamed file
    /// with bytes before. (Seeds 16870624438811769283 and
    /// 8684912864246011867 of `sim-shards`.)
    #[test]
    fn a_new_file_with_no_byte_that_a_crash_takes_back_costs_no_store() {
        const META: &[TestFile] = &[("meta", Said::OtherRecord(1))];
        for (old, bytes, costs) in [(false, 0, false), (false, 1, true), (true, 0, true)] {
            for named_before in [false, true] {
                let case = format!("old {old}, bytes {bytes}, named before {named_before}");
                let (mut sim, book) = world();
                if named_before {
                    write_on_a(&mut sim, META, true);
                }
                if old {
                    write_on_a(&mut sim, &[("d/old", Said::Nothing)], true);
                }
                let provider = sim.storage_provider(ip(A));
                owned(&mut sim, A, async move {
                    provider.create_dir_all("d").await.expect("mkdir");
                    provider.sync_dir(".").await.expect("sync dir");
                    for path in ["d/x", "d/y"] {
                        let options = OpenOptions::create_write();
                        let file = provider.open(path, options).await.expect("open");
                        if path == "d/y" && bytes > 0 {
                            file.write_at(0, &[7; 1]).await.expect("write");
                            file.sync_all().await.expect("sync");
                        }
                    }
                });
                sim.set_storage_config(StorageConfiguration {
                    unsynced_dir_entry_loss_probability: 1.0,
                    ..StorageConfiguration::fast_local()
                });
                crash_judged(&mut sim);
                let files = sim.inner.read().storage.state.path_to_file.clone();
                for path in ["d/x", "d/y"] {
                    assert!(!files.contains_key(&(ip(A), path.to_string())), "{case}");
                }
                if !named_before {
                    write_on_a(&mut sim, META, true);
                }
                declare_on_a(&book, "t", None);
                sim.refresh_shard_copies(None);
                assert_eq!(book.knows_damaged(ip(A), "t"), costs, "{case}");
            }
        }
    }

    /// The loss of an empty directory is free, and changes nothing for what
    /// else the same crash takes: `t`, with no room, keeps the file that
    /// names it, and the claimed file of `s`, which has room, goes as it
    /// does with no directory beside it.
    #[test]
    fn an_empty_directory_changes_no_other_loss_of_its_crash() {
        const TO_LOSE: &[TestFile] = &[("d/x", Said::Claim), ("e/meta", Said::OtherClaim)];
        for dirs in [&["a"][..], &[]] {
            let (mut sim, book) = losing_names(1.0);
            write_on_a(&mut sim, TO_LOSE, false);
            write_in_new(&mut sim, dirs, &[]);
            declare_on_a(&book, "t", None);
            crash_judged(&mut sim);
            assert!(!has_directory(&sim, "a"), "{dirs:?}");
            let files = sim.inner.read().storage.state.path_to_file.clone();
            assert!(!files.contains_key(&(ip(A), "d/x".to_string())), "{dirs:?}");
            assert!(files.contains_key(&(ip(A), "e/meta".to_string())));
            assert!(!book.knows_damaged(ip(A), "t"), "{dirs:?}");
            assert!(book.knows_damaged(ip(A), "s"), "{dirs:?}");
            assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
        }
    }

    /// The crash takes an empty directory, and then the only file that
    /// names a store: in a directory whose own name was not synced. The
    /// price of the first stands: `u`, with no room, lost nothing.
    #[test]
    fn an_empty_directory_stays_free_when_its_crash_takes_the_last_store() {
        let (mut sim, book) = losing_names(1.0);
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            for directory in ["a", "z"] {
                provider.create_dir_all(directory).await.expect("mkdir");
            }
            write_files(&provider, &[("z/meta", Said::Claim)], true).await;
        });
        declare_on_a(&book, "u", None);
        crash_judged(&mut sim);
        for directory in ["a", "z"] {
            assert!(!has_directory(&sim, directory), "{directory}");
        }
        assert!(!book.knows_damaged(ip(A), "u"));
        assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
    }

    /// The code of A binds a Unix socket to `path`.
    fn bind_on_a(sim: &SimWorld, path: &str) {
        sim.bind_unix(ip(A), path, ip(A)).expect("bind");
    }

    /// The file of a socket has no bytes. A crash takes one back, and brings a
    /// deleted one back, though `t` has no room and nothing says whose files
    /// they are: no copy pays.
    #[test]
    fn the_file_of_a_socket_costs_no_store() {
        let (mut sim, book) = losing_names(1.0);
        bind_on_a(&sim, "old");
        sync_dirs(&mut sim, &["."]);
        delete_on_a(&mut sim, "old", false);
        bind_on_a(&sim, "d/new");
        declare_on_a(&book, "t", None);
        crash_judged(&mut sim);
        let world = sim.inner.read();
        let state = &world.storage.state;
        let has = |path: &str| state.is_socket(&(ip(A), path.to_string()));
        assert!(has("old") && !has("d/new"));
        assert!(state.lost_entries.is_empty());
        drop(world);
        assert!(!book.knows_damaged(ip(A), "t"));
        assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
    }

    /// A crash takes a directory with a socket in it. The socket says nothing
    /// of whose store that was, and nothing is what it holds: the directory
    /// counts as an empty one, and beside a store of `s` the loss costs `s`
    /// alone. `t` has no room.
    #[test]
    fn a_socket_in_a_lost_directory_costs_no_store() {
        const STORE: &[TestFile] = &[("new/x/f", Said::Record(1))];
        for (files, costs) in [(&[][..], false), (STORE, true)] {
            let (mut sim, book) = losing_names(1.0);
            write_in_new(&mut sim, &["new/x", "new/run"], files);
            bind_on_a(&sim, "new/run/sock");
            declare_on_a(&book, "t", None);
            crash_judged(&mut sim);
            assert!(!has_directory(&sim, "new"), "a store: {costs}");
            assert!(!book.knows_damaged(ip(A), "t"), "a store: {costs}");
            assert_eq!(book.knows_damaged(ip(A), "s"), costs);
            assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
        }
    }

    /// Nothing that a crash could take is in the name of a socket, nor in its
    /// delete or its rename in flight. A rename that puts it in the place of a
    /// file is another matter.
    #[test]
    fn a_crash_has_nothing_to_take_from_a_socket() {
        let dirty = |sim: &SimWorld| sim.inner.read().storage.state.copy_marks(ip(A)).dirty;
        for (to, costs) in [(None, false), (Some("d/moved"), false), (Some("d/f"), true)] {
            let (mut sim, _book) = world();
            write_on_a(&mut sim, &[("d/f", Said::Record(1))], true);
            bind_on_a(&sim, "d/sock");
            assert_eq!(dirty(&sim), BTreeSet::new(), "a new name");
            let disk = sim.storage_provider(ip(A));
            let mut change = std::pin::pin!(async {
                match to {
                    None => disk.delete("d/sock").await,
                    Some(to) => disk.rename("d/sock", to).await,
                }
            });
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(change.as_mut().poll(&mut context).is_pending(), "in flight");
            assert_eq!(dirty(&sim).contains("s"), costs, "to {to:?}");
        }
    }

    /// The code still writes a record that names no shard when the power
    /// goes. The crash abandons the record, and the file may still hold any
    /// copy: `t`, which repairs nothing and has no room, keeps it.
    #[test]
    fn a_lost_record_half_written_that_names_no_shard_costs_every_copy() {
        let (mut sim, book) = losing_names(1.0);
        write_on_a(&mut sim, &[("d/other", Said::Nothing)], true);
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let file = provider
                .open("d/f", OpenOptions::create_write())
                .await
                .expect("open");
            moonpool_buggify::record!("", 1, [("d/f", 0..1024)]);
            file.write_at(0, &[7; 512]).await.expect("write");
            file.sync_all().await.expect("sync");
        });
        declare_on_a(&book, "t", Some(false));
        crash(&mut sim, &book, A);
        let name = (ip(A), "d/f".to_string());
        let kept = sim
            .inner
            .read()
            .storage
            .state
            .path_to_file
            .contains_key(&name);
        assert!(kept, "`t` has no room");
        assert!(!book.knows_damaged(ip(A), "t"));
    }

    /// A lost file with a record that names no shard may hold any copy, as a
    /// lost directory with such a file does. It costs `t` too, which repairs
    /// nothing: the crash cannot take it while `t` has no room, and `t`
    /// declared after the loss misses its copy. A claim beside the file says
    /// whose it is.
    #[test]
    fn a_lost_record_that_names_no_shard_costs_every_copy() {
        const UNCLAIMED: &[TestFile] = &[("d/meta", Said::Nothing)];
        const CLAIMED: &[TestFile] = &[("d/meta", Said::Claim)];
        for (beside, costs) in [(UNCLAIMED, true), (CLAIMED, false)] {
            for declared_before in [true, false] {
                let (mut sim, book) = losing_names(1.0);
                write_on_a(&mut sim, beside, true);
                write_on_a(&mut sim, &[("d/f", Said::Nameless)], false);
                if declared_before {
                    declare_on_a(&book, "t", Some(false));
                }
                crash_judged(&mut sim);
                let name = (ip(A), "d/f".to_string());
                let inner = sim.inner.read();
                let kept = inner.storage.state.path_to_file.contains_key(&name);
                drop(inner);
                assert_eq!(kept, declared_before && costs, "{costs}");
                if !declared_before {
                    declare_on_a(&book, "t", Some(false));
                    sim.refresh_shard_copies(None);
                }
                let damaged = book.knows_damaged(ip(A), "t");
                assert_eq!(damaged, !declared_before && costs, "{costs}");
            }
        }
    }

    /// The store in the directory is not the store beside it: a claim there
    /// has every file of its keys.
    #[test]
    fn a_lost_directory_ruins_no_store_beside_it() {
        let (mut sim, book) = losing_names(1.0);
        write_on_a(&mut sim, &[("meta", Said::OtherClaim)], true);
        write_in_new(&mut sim, &["new"], &[("new/f", Said::Record(1))]);
        declare_on_a(&book, "t", Some(false));
        crash_judged(&mut sim);
        assert!(!has_directory(&sim, "new"), "the loss costs `s` alone");
        assert!(!book.knows_damaged(ip(A), "t"));
    }

    /// The directory stands where a file was. The crash brings the file
    /// back, damaged and with no key, and still takes the directory.
    #[test]
    fn a_directory_that_replaced_a_file_costs_both() {
        for guarded in [true, false] {
            let (mut sim, book) = losing_names(1.0);
            write_on_a(&mut sim, &[("new", Said::Nothing)], true);
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                provider.delete("new").await.expect("delete");
            });
            write_in_new(&mut sim, &["new"], &[("new/f", Said::Record(1))]);
            if guarded {
                declare_on_a(&book, "t", None);
            }
            crash_judged(&mut sim);
            assert_eq!(has_directory(&sim, "new"), guarded, "`t` has no room");
            assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
            if !guarded {
                // The code drops the old file: the loss of `s` stays.
                let provider = sim.storage_provider(ip(A));
                owned(&mut sim, A, async move {
                    provider.delete("new").await.expect("delete");
                });
                sim.refresh_shard_copies(None);
                assert!(book.knows_damaged(ip(A), "s"));
            }
        }
    }

    /// The directory paid for the files in it, so a coin that also takes
    /// one of their names, or misses it, costs nothing more.
    #[test]
    fn a_name_lost_with_its_directory_costs_nothing_more() {
        let mut lost = 0;
        for seed in 0..64 {
            let (mut sim, book) = losing_names(0.5);
            crate::sim::rng::set_sim_seed(seed);
            let files = &[("new/a", Said::Nothing), ("new/f", Said::Record(1))];
            write_in_new(&mut sim, &["new"], files);
            declare_on_a(&book, "t", None);
            crash_judged(&mut sim);
            lost += usize::from(!has_directory(&sim, "new"));
            assert!(!book.knows_damaged(ip(A), "t"), "seed {seed}");
            assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
        }
        assert!((1..64).contains(&lost), "both answers of the coin");
    }

    /// Two stores lost in one directory stay two stores: `t` is whole once
    /// its own directory is there again, also when a file of the other one
    /// says nothing.
    #[test]
    fn two_lost_directories_share_no_owner() {
        const T: &[TestFile] = &[("all/f", Said::OtherRecord(1))];
        for crashes in [1, 2] {
            let (mut sim, book) = losing_names(1.0);
            write_in_new(&mut sim, &["some"], &[("some/f", Said::Record(1))]);
            if crashes == 2 {
                crash_a(&mut sim, &book);
            }
            write_in_new(&mut sim, &["all"], T);
            crash_a(&mut sim, &book);
            write_in_new(&mut sim, &["all"], T);
            write_on_a(&mut sim, &[("meta", Said::OtherClaim)], false);
            declare_on_a(&book, "t", None);
            sim.refresh_shard_copies(None);
            assert!(!book.knows_damaged(ip(A), "t"), "crashes: {crashes}");
            assert!(book.knows_damaged(ip(A), "s"), "crashes: {crashes}");
        }
    }

    /// The code creates the directory again: every loss in it ends, those of
    /// the files deep in it too.
    #[test]
    fn a_directory_there_again_ends_each_loss_in_it() {
        let (mut sim, book) = losing_names(1.0);
        let files = &[("new/x/f", Said::Record(1)), ("new/y/g", Said::Nothing)];
        write_in_new(&mut sim, &["new/x", "new/y"], files);
        crash_a(&mut sim, &book);
        declare_on_a(&book, "t", None);
        sim.refresh_shard_copies(None);
        assert!(book.knows_damaged(ip(A), "t"), "`new/y` names no store");
        write_in_new(&mut sim, &["new"], &[("new/f", Said::Record(1))]);
        sim.refresh_shard_copies(None);
        assert!(!book.knows_damaged(ip(A), "t"), "`new` is there again");
        assert!(!book.knows_damaged(ip(A), "s"), "`new` is there again");
    }

    /// The directory held a file claimed for a family that has no shard on
    /// the machine yet. The loss costs every shard until one is declared,
    /// then that one alone, as for a lost file.
    #[test]
    fn a_lost_directory_of_a_family_costs_its_shard_declared_later() {
        let (mut sim, book) = losing_names(1.0);
        write_in_new(&mut sim, &["new"], &[("new/f", Said::Family)]);
        crash_a(&mut sim, &book);
        declare_on_a(&book, "t", None);
        sim.refresh_shard_copies(None);
        assert!(book.knows_damaged(ip(A), "t"), "nobody owns the loss yet");
        declare_on_a(&book, "fam1", None);
        sim.refresh_shard_copies(None);
        assert!(book.knows_damaged(ip(A), "fam1"));
        assert!(!book.knows_damaged(ip(A), "t"), "`fam1` owns the loss");
    }

    /// The code moved a file into the directory. The crash resolves the
    /// rename before or after the directory, by the order of the names, and
    /// the cost is the same.
    #[test]
    fn a_file_moved_into_a_lost_directory_says_whose_it_was() {
        for from in ["d/f", "z/f"] {
            let (mut sim, book) = losing_names(1.0);
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                provider.create_dir_all("z").await.expect("mkdir");
                provider.sync_dir(".").await.expect("sync dir");
                let file = provider
                    .open(from, OpenOptions::create_write())
                    .await
                    .expect("open");
                moonpool_buggify::record!("s", 1, [(from, 0..512)]);
                file.write_at(0, &[7; 512]).await.expect("write");
                file.sync_all().await.expect("sync");
                provider
                    .sync_dir(parent_directory(from))
                    .await
                    .expect("sync dir");
                provider.create_dir_all("new").await.expect("mkdir");
                provider.rename(from, "new/f").await.expect("rename");
            });
            declare_on_a(&book, "t", None);
            crash_judged(&mut sim);
            assert!(!has_directory(&sim, "new"), "from {from}");
            let entries: Vec<String> = {
                let world = sim.inner.read();
                let lost = &world.storage.state.lost_entries;
                lost.keys().map(|(_, path)| path.clone()).collect()
            };
            assert_eq!(entries, ["new"], "it stands for the file, from {from}");
            assert!(book.knows_damaged(ip(A), "s"), "from {from}");
            assert!(!book.knows_damaged(ip(A), "t"), "from {from}");
        }
    }

    /// A failed writeback that keeps the new bytes in the cache strands
    /// them: the device never got them, and the next cache drop (every
    /// open of a journal does one) or crash gives back the durable bytes.
    /// The engine judged the failure as the loss of the write, and that
    /// loss stands until the code writes the bytes again: rot on another
    /// copy of the record is refused meanwhile. (Seed 14699272176860526745
    /// of the helix: the engine counted the record whole again, admitted
    /// rot on a second copy, and the open's cache drop then showed the
    /// record damaged on two machines.)
    #[test]
    fn a_stranded_write_stays_lost_until_it_is_written_again() {
        let (mut sim, _book) = world();
        for machine in [A, B, C] {
            write_record(&mut sim, machine, "d/old", Some(1), true);
        }
        let config = StorageConfiguration {
            writeback_error_probability: 1.0,
            writeback_error_revert_probability: 0.0,
            ..StorageConfiguration::fast_local()
        };
        sim.set_storage_config(config);
        write_record(&mut sim, A, "d/new", Some(1), false);
        let damage = sim.record_damage(ip(A));
        assert!(
            damage.damaged.contains(&("s".to_string(), 1)),
            "the stranded write of record 1 counts as lost: {damage:?}"
        );
        assert!(
            is_rule(&sim.admit_fault(&Fault::Record(ip(B), "s".to_string(), 1))),
            "rot on B's record 1 would leave one whole copy of it"
        );
        // The next sync reports the writeback error: the code writes the
        // record again (a write clears the strand) before any sync.
        sim.set_storage_config(StorageConfiguration::fast_local());
        write_record(&mut sim, A, "d/new", Some(1), false);
        let damage = sim.record_damage(ip(A));
        assert!(
            damage.damaged.is_empty(),
            "written again: the cache holds the write for a sync to flush: {damage:?}"
        );
        // The failed writeback was judged with the crash the code may
        // answer it with: until that crash lands or A restarts, no fault
        // counts on A's copy, though A holds record 1 again.
        assert!(
            is_rule(&sim.admit_fault(&Fault::Record(ip(B), "s".to_string(), 1))),
            "A's crash is paid: rot on B would rest on A"
        );
    }

    /// On `owner`, in a task the machine owns (a declaration needs an
    /// owner for its boot's end to abandon it): run `job`.
    fn owned(
        sim: &mut SimWorld,
        owner: &str,
        job: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let mut job = Some(job);
        let mut task = None;
        let owner = ip(owner);
        crate::executor::Executor::new(0)
            .block_on(std::future::poll_fn(|context| {
                let handle = task.get_or_insert_with(|| {
                    crate::executor::spawn_owned("writer", owner, job.take().expect("once"))
                });
                if let std::task::Poll::Ready(done) = std::pin::Pin::new(handle).poll(context) {
                    return std::task::Poll::Ready(done);
                }
                if sim.has_pending_events() {
                    sim.step();
                }
                context.waker().wake_by_ref();
                std::task::Poll::Pending
            }))
            .expect("the job ends");
    }

    /// A copy whose record has two bad locations (a journal's hint record
    /// and its entry) has nothing to rebuild that record from: the code
    /// may refuse the copy for good, so it does not count as one that can
    /// heal. A copy damaged on bytes with no key (a torn header with a
    /// twin) still can. (paros journal-sim, rot seed 16744658917054379592:
    /// a node refused its store on such a double fault, the engine counted
    /// that copy as one that heals, and admitted a wipe of another node
    /// that left the shard beyond repair.)
    #[test]
    fn a_copy_with_two_bad_locations_of_a_record_cannot_heal() {
        let (mut sim, book) = world();
        // A holds record 1 at two locations: a hint and an entry.
        let provider = sim.storage_provider(ip(A));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            provider.create_dir_all("d").await.expect("mkdir");
            let hint = provider
                .open("d/hint", OpenOptions::create_write())
                .await
                .expect("open");
            let data = provider
                .open("d/data", OpenOptions::create_write())
                .await
                .expect("open");
            moonpool_buggify::record!("s", 1, [("d/hint", 0..512), ("d/data", 0..512)]);
            hint.write_at(0, &[7; 512]).await.expect("write");
            data.write_at(0, &[7; 512]).await.expect("write");
            hint.sync_all().await.expect("sync");
            data.sync_all().await.expect("sync");
            provider.sync_dir("d").await.expect("sync dir");
        }));
        write_record(&mut sim, B, "d/f", Some(1), true);
        write_record(&mut sim, B, "d/header", None, true);
        write_record(&mut sim, C, "d/f", Some(1), true);
        // B: damage on bytes with no key, in a directory with keys of `s`.
        sim.corrupt_process_file_bytes(ip(B), "d/header", 0..512)
            .expect("corrupt");
        sim.refresh_shard_copies(None);
        // A: the hint, then the entry, with no read of the disks since.
        sim.corrupt_process_file_bytes(ip(A), "d/hint", 0..512)
            .expect("corrupt");
        assert!(
            !sim.record_damage(ip(A)).costs_copy_of("s"),
            "one bad location costs the record"
        );
        assert!(sim.reads_wrong(ip(A), "d/hint", &(100..101)));
        assert!(!sim.reads_wrong(ip(A), "d/data", &(0..512)), "not yet");
        assert!(!sim.reads_wrong(ip(A), "d/none", &(0..512)), "no file");
        sim.corrupt_process_file_bytes(ip(A), "d/data", 0..512)
            .expect("corrupt");
        let damage = sim.record_damage(ip(A));
        assert!(damage.costs_copy_of("s") && damage.ruined.contains("s"));
        let damage = sim.record_damage(ip(B));
        assert!(damage.costs_copy_of("s") && !damage.ruined.contains("s"));
        // More rot on B's header piles on a lost copy, but would leave B
        // nothing to heal from: judged on the copies that can heal, read
        // off every disk, A's too.
        let piled = Hypothesis {
            damage: vec![("d/header".to_string(), 0..512)],
            ..Hypothesis::default()
        };
        assert!(
            !sim.inner
                .read()
                .storage
                .state
                .fault_allowed(ip(B), &piled, true),
            "only C could heal: rot on B's twin is refused"
        );
        sim.refresh_shard_copies(None);
        assert_eq!(
            book.check(&Fault::Wipe(ip(B)))
                .map_err(|refusal| refusal.to_string()),
            Err(
                "wipe of 10.0.1.2 refused: shard `s` would keep 1 clean copy of 3 and needs 2"
                    .to_string()
            ),
            "B can heal from its twin, A cannot: a wipe of B leaves only C"
        );
        // The failure of A's disk hides nothing: the reboot that ends it
        // brings back the same bytes, with nothing to heal from.
        sim.fail_disk_for_process(ip(A));
        sim.refresh_shard_copies(None);
        assert!(
            book.check(&Fault::Wipe(ip(B))).is_err(),
            "A is ruined under its failed disk: a wipe of B leaves only C"
        );
    }

    /// A store that repairs no damage (`repairs = false`, paros's
    /// matchmaker store) reads around damage on bytes no record names and
    /// around one bad location of a record with a twin, and serves: its
    /// copy still counts. It refuses at its next load once a record has
    /// nothing left to read, and that copy is lost for good. (paros
    /// journal-sim, top seeds 337617393360916303 and 17339179710368429509:
    /// matchmaker stores showed damage from their creation, loaded and
    /// served, the engine counted them lost and let wipes pile on them.)
    /// A store refuses to open on a record with two bad locations (a
    /// journal's double fault, also of a put a later one overwrote): each
    /// shard claimed in its directory loses its copy with it.
    #[test]
    fn a_double_fault_costs_the_shards_claimed_in_the_store() {
        let (mut sim, _book) = world();
        let provider = sim.storage_provider(ip(A));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            provider.create_dir_all("d").await.expect("mkdir");
            let file = provider
                .open("d/f", OpenOptions::create_write())
                .await
                .expect("open");
            moonpool_buggify::record!("s", 1, [("d/f", 0..512), ("d/f", 1024..1536)]);
            file.write_at(0, &[7; 1536]).await.expect("write");
            file.sync_all().await.expect("sync");
            provider.sync_dir("d").await.expect("sync dir");
        }));
        sim.inner.write().storage.claim_file(ip(A), "t", "d/f");
        let both = Hypothesis {
            damage: vec![("d/f".to_string(), 0..512), ("d/f".to_string(), 1024..1536)],
            ..Hypothesis::default()
        };
        let world = sim.inner.read();
        let view = world.storage.state.record_view(ip(A), &both);
        for shard in ["s", "t"] {
            assert!(
                view.whole.contains(shard) && view.ruined.contains(shard),
                "{shard}: {view:?}"
            );
        }
    }

    /// A record with two locations, twins the store reads either of (two
    /// copies of a metainfo): one damaged costs a store that repairs
    /// nothing no copy, both lose it.
    #[test]
    fn a_store_that_repairs_nothing_reads_around_a_damaged_twin() {
        let (mut sim, book) = world();
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: "s".to_string(),
                keep: None,
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "test",
                repairs: Some(false),
            },
        );
        let provider = sim.storage_provider(ip(A));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            provider.create_dir_all("d").await.expect("mkdir");
            let meta = provider
                .open("d/meta", OpenOptions::create_write())
                .await
                .expect("open");
            moonpool_buggify::record!("", 9, [("d/meta", 0..512), ("d/meta", 1024..1536)]);
            meta.write_at(0, &[7; 1536]).await.expect("write");
            meta.sync_all().await.expect("sync");
            provider.sync_dir("d").await.expect("sync dir");
        }));
        sim.inner.write().storage.claim_file(ip(A), "s", "d/meta");
        sim.corrupt_process_file_bytes(ip(A), "d/meta", 0..512)
            .expect("corrupt");
        sim.refresh_shard_copies(None);
        assert!(!book.knows_damaged(ip(A), "s"), "the twin reads");
        sim.corrupt_process_file_bytes(ip(A), "d/meta", 1024..1536)
            .expect("corrupt");
        sim.refresh_shard_copies(None);
        assert!(book.knows_damaged(ip(A), "s"), "both twins are gone");
    }

    /// A store writes its first record before it claims its shards (a
    /// journal's metainfo, under a temporary name). A fault that leaves
    /// nothing of that record costs each copy on the machine, also of a
    /// store that repairs nothing: it is refused once the shard has no copy
    /// to lose. One bad twin costs such a store nothing.
    #[test]
    fn a_first_record_that_no_shard_claims_yet_costs_every_copy_on_the_machine() {
        let (mut sim, book) = world();
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: "s".to_string(),
                keep: None,
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "test",
                repairs: Some(false),
            },
        );
        let write_lost = |twins: &[Range<u64>]| Hypothesis {
            damage: twins
                .iter()
                .map(|bytes| ("d/meta.tmp".to_string(), bytes.clone()))
                .collect(),
            ..Hypothesis::default()
        };
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.create_dir_all("d").await.expect("mkdir");
            let meta = provider
                .open("d/meta.tmp", OpenOptions::create_write())
                .await
                .expect("open");
            moonpool_buggify::record!("", 9, [("d/meta.tmp", 0..512), ("d/meta.tmp", 1024..1536)]);
            meta.write_at(0, &[7; 1536]).await.expect("write");
        });
        let allowed = |sim: &SimWorld, twins: &[Range<u64>]| {
            let world = sim.inner.read();
            world
                .storage
                .state
                .fault_allowed(ip(A), &write_lost(twins), true)
        };
        let both = [0..512, 1024..1536];
        assert!(allowed(&sim, &both), "B and C hold their copies");
        assert!(sim.admit_fault(&Fault::Wipe(ip(B))).is_ok());
        assert!(!allowed(&sim, &both), "A's copy is one the rule needs");
        assert!(allowed(&sim, &both[..1]), "the twin reads");
    }

    /// A program keeps a file that no `record!` and no claim names, such as
    /// the manifest of a machine: without it, it runs none of its stores.
    /// Damage there costs each copy on the machine, also of a store that
    /// repairs nothing: it is refused once the shard has no copy to lose.
    /// The same damage in the directory of the store costs it nothing.
    #[test]
    fn damage_in_a_file_of_no_store_costs_every_copy_on_the_machine() {
        for repairs in [true, false] {
            let (mut sim, book) = world();
            book.declare(
                Some(ip(A)),
                Duration::ZERO,
                Declaration {
                    name: "s".to_string(),
                    keep: None,
                    sets: Some(vec![replicas([A, B, C])]),
                    epoch: None,
                    site: "test",
                    repairs: Some(repairs),
                },
            );
            for machine in [A, B, C] {
                write_record(&mut sim, machine, "d/f", Some(1), true);
            }
            let provider = sim.storage_provider(ip(A));
            crate::executor::Executor::new(0).block_on(sim.drive(async move {
                provider.create_dir_all("m").await.expect("mkdir");
                for path in ["m/manifest", "d/spare"] {
                    let file = provider
                        .open(path, OpenOptions::create_write())
                        .await
                        .expect("open");
                    file.write_at(0, &[7; 512]).await.expect("write");
                    file.sync_all().await.expect("sync");
                }
                provider.sync_dir("m").await.expect("sync dir");
                provider.sync_dir("d").await.expect("sync dir");
            }));
            sim.refresh_shard_copies(None);
            let allowed = |sim: &SimWorld, path: &str| {
                let damage = Hypothesis {
                    damage: vec![(path.to_string(), 0..512)],
                    ..Hypothesis::default()
                };
                let world = sim.inner.read();
                world.storage.state.fault_allowed(ip(A), &damage, true)
            };
            assert!(allowed(&sim, "m/manifest"), "B and C hold their copies");
            assert!(sim.admit_fault(&Fault::Wipe(ip(B))).is_ok());
            assert!(
                !allowed(&sim, "m/manifest"),
                "repairs = {repairs}: A's copy is one the rule needs"
            );
            assert_eq!(
                allowed(&sim, "d/spare"),
                !repairs,
                "repairs = {repairs}: only a store that repairs nothing reads around it"
            );
        }
    }

    /// `s` has a copy on A, B and C, and its code repairs no damage.
    fn declare_no_repairs(book: &ShardBook) {
        declare_unrepaired(book, "s");
    }

    /// `name` has a copy on A, B and C, and its code repairs no damage.
    fn declare_unrepaired(book: &ShardBook, name: &str) {
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: name.to_string(),
                keep: Some(Keep::Majority),
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "test",
                repairs: Some(false),
            },
        );
    }

    /// Damage that a store reads around in its own directory costs a shard
    /// that repairs nothing no copy, so it can land on every machine. It
    /// stays free once the code took the store away from that directory, or
    /// the damaged file away from the store: no new fault came.
    #[test]
    fn free_damage_stays_free_once_its_store_moved() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Store {
            Written,
            Claimed,
            RenamedIn,
            SecondLocation,
            SpareRenamed,
            Truncated,
        }
        for store in [
            Store::Written,
            Store::Claimed,
            Store::RenamedIn,
            Store::SecondLocation,
            Store::SpareRenamed,
            Store::Truncated,
        ] {
            let (mut sim, book) = world();
            declare_no_repairs(&book);
            for machine in [A, B, C] {
                let provider = sim.storage_provider(ip(machine));
                owned(&mut sim, machine, async move {
                    for directory in ["d", "e", "x"] {
                        provider.create_dir_all(directory).await.expect("mkdir");
                    }
                    let named = if store == Store::RenamedIn {
                        "x/f"
                    } else {
                        "d/f"
                    };
                    match store {
                        Store::Claimed => {}
                        Store::SecondLocation => {
                            moonpool_buggify::record!("s", 1, [("x/f", 0..512), ("d/f", 0..512)]);
                        }
                        _ => moonpool_buggify::record!("s", 1, [(named, 0..512)]),
                    }
                    for path in ["x/f", "d/f", "d/spare"] {
                        if path == "d/f" && store == Store::RenamedIn {
                            continue;
                        }
                        let file = provider
                            .open(path, OpenOptions::create_write())
                            .await
                            .expect("open");
                        file.write_at(0, &[7; 512]).await.expect("write");
                        file.sync_all().await.expect("sync");
                    }
                    if store == Store::RenamedIn {
                        provider.rename("x/f", "d/f").await.expect("rename");
                    }
                    if store == Store::Claimed {
                        moonpool_buggify::record::claim("s", "d/f");
                    }
                    for directory in [".", "d", "x"] {
                        provider.sync_dir(directory).await.expect("sync dir");
                    }
                });
            }
            for machine in [A, B, C] {
                sim.refresh_shard_copies(None);
                let damage = Hypothesis::damage("d/spare", 0..512);
                let allowed = {
                    let world = sim.inner.read();
                    world
                        .storage
                        .state
                        .fault_allowed(ip(machine), &damage, true)
                };
                assert!(allowed, "{store:?} on {machine}: the store reads around it");
                sim.corrupt_process_file_bytes(ip(machine), "d/spare", 0..512)
                    .expect("corrupt");
            }
            for machine in [A, B, C] {
                write_on(&mut sim, machine, &[("e/f", Said::Record(1))], true);
                let provider = sim.storage_provider(ip(machine));
                owned(&mut sim, machine, async move {
                    if store == Store::SpareRenamed {
                        provider.rename("d/spare", "x/spare").await.expect("rename");
                    } else if store == Store::Truncated {
                        let file = provider
                            .open("d/f", OpenOptions::create_write())
                            .await
                            .expect("open");
                        file.sync_all().await.expect("sync");
                    } else {
                        provider.delete("d/f").await.expect("delete");
                    }
                    for directory in ["d", "x"] {
                        provider.sync_dir(directory).await.expect("sync dir");
                    }
                });
            }
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::new(), "{store:?}");
            assert_eq!(book.tick(Duration::from_millis(1)), Vec::new(), "{store:?}");
        }
    }

    /// Damage in a file of no store keeps its price when another machine
    /// writes a store in a directory of that name, or this one in another
    /// directory, until the code writes the file again.
    #[test]
    fn a_store_elsewhere_makes_no_manifest_free() {
        const IN_E: &[(&str, Said)] = &[("e/f", Said::OtherRecord(1))];
        const IN_K: &[(&str, Said)] = &[("k/f", Said::OtherRecord(1))];
        let (mut sim, book) = world();
        declare_no_repairs(&book);
        for machine in [A, B, C] {
            write_record(&mut sim, machine, "d/f", Some(1), true);
        }
        write_on(&mut sim, A, &[("e/manifest", Said::Nothing)], true);
        sim.corrupt_process_file_bytes(ip(A), "e/manifest", 0..512)
            .expect("corrupt");
        write_in_new(&mut sim, &["k"], &[]);
        for (machine, files) in [(C, IN_E), (A, IN_K)] {
            write_on(&mut sim, machine, files, true);
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]), "{machine} wrote");
        }
        write_on(&mut sim, A, &[("e/manifest", Said::Nothing)], true);
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::new(), "the code wrote it again");
    }

    /// A journal writes its reserve before its first record or claim. A
    /// fault there costs every copy on the machine, until the directory is a
    /// store: then the damage is in that store, which reads around it, and
    /// the copy beside it is whole. No later act brings the strike back.
    #[test]
    fn a_strike_on_a_store_that_is_created_ends_when_the_store_is_there() {
        let (mut sim, book) = manifests_beside_stores();
        let lost = |sim: &SimWorld| {
            sim.refresh_shard_copies(None);
            book.lost("s")
        };
        write_in_new(&mut sim, &["new"], &[("new/reserve", Said::Nothing)]);
        let landed = sim.corrupt_process_file_bytes_gated(ip(A), "new/reserve", 0..512);
        assert!(landed.expect("the file is there"));
        assert_eq!(lost(&sim), BTreeSet::from([ip(A)]), "no store yet");
        write_in_new(&mut sim, &[], &[("new/meta", Said::OtherRecord(1))]);
        assert_eq!(lost(&sim), BTreeSet::from([ip(A)]), "a crash can take it");
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            for directory in ["new", "."] {
                provider.sync_dir(directory).await.expect("sync dir");
            }
        });
        assert_eq!(lost(&sim), BTreeSet::new(), "the store is there");
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.delete("new/meta").await.expect("delete");
        });
        assert_eq!(lost(&sim), BTreeSet::new(), "the code took it away");
    }

    /// A crash that keeps the names of a new store puts the store on the
    /// disk, as a sync of the directory does: the strike ends there.
    #[test]
    fn a_strike_ends_when_a_crash_keeps_the_new_store() {
        let (mut sim, book) = manifests_beside_stores();
        write_in_new(&mut sim, &["new"], &[("new/reserve", Said::Nothing)]);
        let landed = sim.corrupt_process_file_bytes_gated(ip(A), "new/reserve", 0..512);
        assert!(landed.expect("the file is there"));
        write_in_new(&mut sim, &[], &[("new/meta", Said::OtherRecord(1))]);
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]));
        sim.set_storage_config(StorageConfiguration {
            unsynced_dir_entry_loss_probability: 0.0,
            ..StorageConfiguration::fast_local()
        });
        crash_judged(&mut sim);
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::new());
    }

    /// A store that no sync covered ends no strike: the crash takes the
    /// store away, and the manifest is damaged as before. So the rule has no
    /// room for a second manifest.
    #[test]
    fn a_store_that_a_crash_takes_away_ends_no_strike() {
        for renamed in [false, true] {
            let (mut sim, book) = manifests_beside_stores();
            assert!(damage_manifest(&sim, A));
            sim.set_storage_config(StorageConfiguration {
                clean_crash_probability: 0.0,
                unsynced_dir_entry_loss_probability: 1.0,
                ..StorageConfiguration::fast_local()
            });
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                if renamed {
                    let moved = provider.rename("e/manifest", "d/manifest").await;
                    moved.expect("rename into a store");
                } else {
                    write_files(&provider, &[("e/f", Said::OtherRecord(1))], false).await;
                }
            });
            sim.refresh_shard_copies(None);
            let lost = BTreeSet::from([ip(A)]);
            assert_eq!(book.lost("s"), lost, "renamed {renamed}");
            crash_judged(&mut sim);
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), lost, "renamed {renamed}, crashed");
            assert!(!damage_manifest(&sim, B), "renamed {renamed}");
        }
    }

    /// The name of the first record of a store is on the disk, and its bytes
    /// are not: a crash can take the record, so a struck manifest beside it
    /// stays struck until the file is synced.
    #[test]
    fn a_store_whose_record_is_not_synced_ends_no_strike() {
        let (mut sim, book) = manifests_beside_stores();
        write_in_new(
            &mut sim,
            &["k"],
            &[("k/manifest", Said::Nothing), ("k/f", Said::Nothing)],
        );
        sync_dirs(&mut sim, &[".", "k"]);
        let landed = sim.corrupt_process_file_bytes_gated(ip(A), "k/manifest", 0..512);
        assert!(landed.expect("the file is there"));
        for synced in [false, true] {
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::new().read(true).write(true);
                let file = provider.open("k/f", options).await.expect("open");
                moonpool_buggify::record!("t", 1, [("k/f", 0..512)]);
                file.write_at(0, &[7; 512]).await.expect("write");
                if synced {
                    file.sync_all().await.expect("sync");
                }
                provider.sync_dir("k").await.expect("sync dir");
            });
            sim.refresh_shard_copies(None);
            let lost = if synced {
                BTreeSet::new()
            } else {
                BTreeSet::from([ip(A)])
            };
            assert_eq!(book.lost("s"), lost, "synced: {synced}");
        }
    }

    /// The code repairs a struck manifest. A crash that tears a later write
    /// there is no fault of a file of no store: the old strike stays over.
    #[test]
    fn a_torn_write_brings_no_repaired_strike_back() {
        let mut torn = 0;
        for seed in 0..64 {
            let (mut sim, book) = manifests_beside_stores();
            crate::sim::rng::set_sim_seed(seed);
            let landed = sim.corrupt_process_file_bytes_gated(ip(A), "e/manifest", 0..512);
            assert!(landed.expect("the file is there"));
            for synced in [true, false] {
                let provider = sim.storage_provider(ip(A));
                owned(&mut sim, A, async move {
                    let options = OpenOptions::new().read(true).write(true);
                    let file = provider.open("e/manifest", options).await.expect("open");
                    file.write_at(0, &[9; 512]).await.expect("write");
                    if synced {
                        file.sync_all().await.expect("sync");
                    }
                });
            }
            crash_judged(&mut sim);
            torn += usize::from(!damaged_sectors_of(&sim, "e/manifest").is_empty());
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::new(), "seed {seed}");
        }
        assert!(torn > 0, "no crash tore the write");
    }

    /// The only record of a store moves from one name to another, and no sync
    /// covers either name. A crash can take both, so a struck manifest that
    /// moves in there stays struck until the directory is synced.
    #[test]
    fn a_store_that_changes_its_only_name_ends_no_strike() {
        let (mut sim, book) = manifests_beside_stores();
        let landed = sim.corrupt_process_file_bytes_gated(ip(A), "e/manifest", 0..512);
        assert!(landed.expect("the file is there"));
        write_in_new(&mut sim, &["k"], &[("k/f", Said::OtherRecord(1))]);
        sync_dirs(&mut sim, &[".", "k"]);
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.delete("k/f").await.expect("delete");
            write_files(&provider, &[("k/g", Said::OtherRecord(2))], false).await;
            let moved = provider.rename("e/manifest", "k/manifest").await;
            moved.expect("rename into a store");
            provider.sync_dir("e").await.expect("sync dir");
        });
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]));
        sync_dirs(&mut sim, &["k"]);
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::new());
    }

    /// A fault hits a manifest that the code renamed into a store, and no
    /// sync covered the rename: a crash can bring the name back, so the fault
    /// has its price.
    #[test]
    fn a_fault_after_an_unsynced_rename_into_a_store_has_its_price() {
        let (mut sim, book) = manifests_beside_stores();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let moved = provider.rename("e/manifest", "d/manifest").await;
            moved.expect("rename into a store");
        });
        let landed = sim.corrupt_process_file_bytes_gated(ip(A), "d/manifest", 0..512);
        assert!(landed.expect("the file is there"));
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]));
    }

    /// A file of no store that a fault damaged is deleted, and a crash
    /// brings it back: its copy stays lost all along, so the crash costs
    /// nothing that no one priced.
    #[test]
    fn a_struck_file_costs_its_copy_until_its_delete_is_durable() {
        let (mut sim, book) = losing_names(1.0);
        declare_no_repairs(&book);
        write_record(&mut sim, A, "d/old", Some(1), true);
        write_on(&mut sim, A, &[("e/manifest", Said::Nothing)], true);
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.delete("e/t").await.expect("delete");
            provider.sync_dir("e").await.expect("sync dir");
        });
        sim.corrupt_process_file_bytes(ip(A), "e/manifest", 0..512)
            .expect("corrupt");
        let lost = BTreeSet::from([ip(A)]);
        for synced in [false, true] {
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                provider.delete("e/manifest").await.expect("delete");
                if synced {
                    provider.sync_dir("e").await.expect("sync dir");
                }
            });
            sim.refresh_shard_copies(None);
            let expected = if synced {
                BTreeSet::new()
            } else {
                lost.clone()
            };
            assert_eq!(book.lost("s"), expected, "deleted, synced: {synced}");
            crash_judged(&mut sim);
            assert_eq!(book.lost("s"), expected, "crashed, synced: {synced}");
        }
    }

    /// A crash that takes a delete or a rename back leaves an older file.
    /// The code did not sync the change, so the older file costs a shard that
    /// repairs nothing no copy, before the crash and after it.
    #[test]
    fn a_name_that_a_crash_takes_back_is_free_for_a_store_that_repairs_nothing() {
        for renamed in [false, true] {
            let (mut sim, book) = world();
            sim.set_storage_config(StorageConfiguration {
                unsynced_dir_entry_loss_probability: 1.0,
                ..StorageConfiguration::fast_local()
            });
            declare_no_repairs(&book);
            for machine in [A, B, C] {
                write_record(&mut sim, machine, "d/f", Some(1), true);
                write_on(&mut sim, machine, &[("e/old", Said::Nothing)], true);
            }
            for machine in [A, B, C] {
                let provider = sim.storage_provider(ip(machine));
                owned(&mut sim, machine, async move {
                    if renamed {
                        let file = provider
                            .open("e/new", OpenOptions::create_write())
                            .await
                            .expect("open");
                        file.write_at(0, &[8; 512]).await.expect("write");
                        file.sync_all().await.expect("sync");
                        provider.rename("e/new", "e/old").await.expect("rename");
                    } else {
                        provider.delete("e/old").await.expect("delete");
                    }
                });
                sim.refresh_shard_copies(None);
                let dirty = sim.inner.read().storage.state.copy_marks(ip(machine)).dirty;
                assert!(dirty.is_empty(), "{machine}: the crash costs nothing");
                sim.simulate_crash_for_process(ip(machine), true);
                sim.refresh_shard_copies(None);
                assert_eq!(book.lost("s"), BTreeSet::new(), "renamed: {renamed}");
                assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
            }
        }
    }

    /// A crash brings back the older file of a store that no shard claims yet.
    /// Its record names no shard, so it may be of any copy: the crash pays for
    /// a copy, and the engine refuses the one too many. When the code gave the
    /// store up before, the file costs nothing.
    #[test]
    fn an_older_file_with_a_record_of_no_shard_costs_a_copy() {
        for way in ["rename", "delete", "give up", "give up renamed"] {
            let (mut sim, book) = world();
            sim.set_storage_config(StorageConfiguration {
                unsynced_dir_entry_loss_probability: 1.0,
                ..StorageConfiguration::fast_local()
            });
            declare_no_repairs(&book);
            for machine in [A, B, C] {
                write_record(&mut sim, machine, "d/f", Some(1), true);
            }
            for machine in [A, B, C] {
                let provider = sim.storage_provider(ip(machine));
                owned(&mut sim, machine, async move {
                    provider.create_dir_all("n").await.expect("directory");
                    provider.sync_dir(".").await.expect("sync the root");
                    for path in ["n/meta", "n/new"] {
                        let file = provider.open(path, OpenOptions::create_write());
                        let file = file.await.expect("open");
                        moonpool_buggify::record!("", 7, [(path, 0..512), (path, 512..1024)]);
                        file.write_at(0, &[8; 1024]).await.expect("write");
                        file.sync_all().await.expect("sync");
                        provider.sync_dir("n").await.expect("sync dir");
                    }
                    if way == "give up renamed" {
                        // A journal writes its first file under another name.
                        provider.rename("n/new", "n/meta").await.expect("rename");
                        provider.sync_dir("n").await.expect("sync dir");
                    }
                    if way.starts_with("give up") {
                        moonpool_buggify::record::give_up("n");
                    }
                    if way == "rename" {
                        provider.rename("n/new", "n/meta").await.expect("rename");
                    } else {
                        provider.delete("n/meta").await.expect("delete");
                    }
                });
                sim.simulate_crash_for_process(ip(machine), true);
                sim.refresh_shard_copies(None);
                assert_eq!(book.tick(Duration::from_millis(1)), Vec::new(), "{way}");
            }
            let lost = BTreeSet::from_iter((!way.starts_with("give up")).then_some(ip(A)));
            assert_eq!(book.lost("s"), lost, "{way}");
        }
    }

    /// A disk whose crash loses every entry that is not synced, with the store
    /// `d` of the shard `s` and the store `e` of the shard `t` on each machine.
    fn two_stores(repairs: bool) -> (SimWorld, ShardBook) {
        let (mut sim, book) = world();
        sim.set_storage_config(StorageConfiguration {
            unsynced_dir_entry_loss_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        for name in ["s", "t"] {
            let declaration = Declaration {
                name: name.to_string(),
                keep: Some(Keep::Majority),
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "two stores",
                repairs: Some(repairs),
            };
            book.declare(Some(ip(A)), Duration::ZERO, declaration);
        }
        for machine in [A, B, C] {
            let provider = sim.storage_provider(ip(machine));
            owned(&mut sim, machine, async move {
                for directory in ["d", "e", "m", "n"] {
                    provider.create_dir_all(directory).await.expect("directory");
                }
                provider.sync_dir(".").await.expect("sync the root");
                put_synced(&provider, "d/f", Some(("s", 1))).await;
                put_synced(&provider, "e/f", Some(("t", 1))).await;
            });
        }
        (sim, book)
    }

    /// Write 512 bytes at the new file `path`, with the record `of` a shard
    /// and an id, and sync them and the name.
    async fn put_synced<P: StorageProvider>(
        provider: &P,
        path: &'static str,
        of: Option<(&'static str, u64)>,
    ) {
        put_unnamed(provider, path, of).await;
        let directory = super::directory_of(path);
        provider.sync_dir(directory).await.expect("sync dir");
    }

    /// [`put_synced`], with a name that is not synced: a crash can take it.
    async fn put_unnamed<P: StorageProvider>(
        provider: &P,
        path: &'static str,
        of: Option<(&'static str, u64)>,
    ) {
        let file = provider.open(path, OpenOptions::create_write());
        let file = file.await.expect("open");
        if let Some((shard, id)) = of {
            moonpool_buggify::record!(shard, id, [(path, 0..512)]);
        }
        file.write_at(0, &[8; 512]).await.expect("write");
        file.sync_all().await.expect("sync");
    }

    /// The shards that count their copy on `A` lost.
    fn shards_lost_on_a(sim: &SimWorld, book: &ShardBook) -> Vec<&'static str> {
        sim.refresh_shard_copies(None);
        let is_lost = |shard: &&str| book.lost(shard).contains(&ip(A));
        ["s", "t"].into_iter().filter(is_lost).collect()
    }

    /// The shards that lose their copy on `A` when a crash takes `names`.
    fn cost_of_names(sim: &SimWorld, names: &[&str]) -> Vec<String> {
        let unit: Vec<_> = (names.iter())
            .map(|path| (ip(A), (*path).to_string()))
            .collect();
        let mut inner = sim.inner.write();
        let names_stores = inner.storage.state.names_stores(ip(A));
        let settled = inner.storage.settled(ip(A));
        let loss = (inner.storage).try_loss(ip(A), &unit, names_stores, Some(&settled));
        let state = &inner.storage.state;
        let machine = state.machine_shards(ip(A));
        let (whole, _) = state.costs_on(ip(A), &loss.price, &machine);
        whole.into_iter().collect()
    }

    /// A journal claims its `meta` file for its shard, and its data files hold
    /// records that name no shard. A crash that takes the delete of a data file
    /// back costs that shard, and no other one of the machine, also when both
    /// files come back in one unit.
    #[test]
    fn an_older_file_of_a_claimed_store_costs_no_other_shard() {
        for repairs in [false, true] {
            for in_one_unit in [false, true] {
                let case = format!("repairs: {repairs}, one unit: {in_one_unit}");
                let (mut sim, book) = two_stores(repairs);
                let provider = sim.storage_provider(ip(A));
                owned(&mut sim, A, async move {
                    put_synced(&provider, "n/data", Some(("", 7))).await;
                    put_synced(&provider, "n/meta", None).await;
                    moonpool_buggify::record::claim("s", "n/meta");
                    if in_one_unit {
                        let renamed = provider.rename("n/meta", "n/data");
                        renamed.await.expect("rename");
                    } else {
                        provider.delete("n/data").await.expect("delete");
                    }
                });
                // `t` can lose no other copy.
                sim.corrupt_process_file_bytes(ip(B), "e/f", 0..512)
                    .expect("the file is there");
                sim.refresh_shard_copies(None);
                assert_eq!(book.lost("t").len(), usize::from(!repairs), "{case}");
                let name = (ip(A), "n/data".to_string());
                let older = sim.inner.read().storage.state.durable_paths[&name];
                sim.simulate_crash_for_process(ip(A), true);
                let now = sim
                    .inner
                    .read()
                    .storage
                    .state
                    .path_to_file
                    .get(&name)
                    .copied();
                assert_eq!(now, Some(older), "the crash is refused, {case}");
                assert!(!shards_lost_on_a(&sim, &book).contains(&"t"), "{case}");
                assert_eq!(book.tick(Duration::from_millis(1)), Vec::new(), "{case}");
            }
        }
    }

    /// What a store left when the code gave it up costs nothing when a crash
    /// brings it back, under any name the record had, for a shard that repairs
    /// too. The price before the crash says the same.
    #[test]
    fn a_file_given_up_that_comes_back_costs_nothing() {
        for repairs in [false, true] {
            for renamed in [false, true] {
                for overwritten in [false, true] {
                    let case = format!("{repairs}, renamed {renamed}, overwritten {overwritten}");
                    let (mut sim, book) = two_stores(repairs);
                    let provider = sim.storage_provider(ip(A));
                    owned(&mut sim, A, async move {
                        let first = if renamed { "n/new" } else { "n/meta" };
                        put_synced(&provider, first, Some(("", 7))).await;
                        if renamed {
                            provider.rename(first, "n/meta").await.expect("rename");
                            provider.sync_dir("n").await.expect("sync dir");
                        }
                        if overwritten {
                            let file = provider.open("n/meta", OpenOptions::read_write());
                            let file = file.await.expect("open");
                            file.write_at(0, &[0; 512]).await.expect("write");
                            moonpool_buggify::record::give_up("n");
                        } else {
                            moonpool_buggify::record::give_up("n");
                            provider.delete("n/meta").await.expect("delete");
                        }
                    });
                    let dirty = sim.inner.read().storage.state.copy_marks(ip(A)).dirty;
                    assert!(dirty.is_empty(), "{case}: {dirty:?}");
                    if !overwritten {
                        let price = cost_of_names(&sim, &["n/meta"]);
                        assert!(price.is_empty(), "{case}: {price:?}");
                    }
                    sim.simulate_crash_for_process(ip(A), true);
                    assert!(shards_lost_on_a(&sim, &book).is_empty(), "{case}");
                }
            }
        }
    }

    /// The price of a returned record that names no shard, at its edges: a claim
    /// that the same unit takes says nothing about it, a file given up hides no
    /// file in use at its name, and a record that the code abandoned costs
    /// nothing.
    #[test]
    fn the_price_of_an_older_file_follows_what_is_left() {
        for (way, both) in [("claim goes", true), ("in use", true), ("abandoned", false)] {
            // Bytes with no record cost only a shard that repairs.
            let (mut sim, book) = two_stores(way == "in use");
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                match way {
                    "claim goes" => {
                        put_synced(&provider, "n/a", Some(("", 7))).await;
                        provider.rename("n/a", "n/b").await.expect("rename");
                        moonpool_buggify::record::claim("s", "n/b");
                    }
                    "in use" => {
                        put_synced(&provider, "n/a", Some(("", 7))).await;
                        moonpool_buggify::record::give_up("n");
                        provider.delete("n/a").await.expect("delete");
                        let file = provider.open("n/a", OpenOptions::create_write());
                        let file = file.await.expect("open");
                        file.write_at(0, &[9; 512]).await.expect("write");
                        file.sync_all().await.expect("sync");
                    }
                    _ => {
                        moonpool_buggify::record!("", 7, [("n/a", 0..512), ("n/z", 0..512)]);
                        put_synced(&provider, "n/a", None).await;
                    }
                }
            });
            if way == "abandoned" {
                sim.simulate_crash_for_process(ip(A), true);
                let provider = sim.storage_provider(ip(A));
                owned(&mut sim, A, async move {
                    provider.delete("n/a").await.expect("delete");
                });
            }
            let unit = &["n/a", "n/b"][..if way == "claim goes" { 2 } else { 1 }];
            let price = cost_of_names(&sim, unit);
            assert_eq!(price.len(), if both { 2 } else { 0 }, "{way}: {price:?}");
            sim.simulate_crash_for_process(ip(A), true);
            let lost = shards_lost_on_a(&sim, &book);
            // The disk does not remember the new file with no record that the
            // older one replaced: only the price before counts it.
            let is_left = both && way != "in use";
            assert_eq!(lost.len(), if is_left { 2 } else { 0 }, "{way}: {lost:?}");
        }
    }

    /// A crash that takes several names pays for each shard that it costs. The
    /// shard `t` has no copy to spare, so the crash must refuse the name that
    /// would leave a record with no owner, and it takes the other ones.
    #[test]
    fn a_crash_pays_for_a_record_that_it_leaves_with_no_owner() {
        let ways = [
            "comes back",
            "rots",
            "is torn",
            "is torn, delete in flight",
            "moved",
            "moved from a lost directory",
            "two stores",
            "two stores, claim goes",
        ];
        for way in ways {
            for repairs in [false, true] {
                let (mut sim, book) = two_stores(repairs);
                sim.corrupt_process_file_bytes(ip(B), "e/f", 0..512)
                    .expect("the file is there");
                let provider = sim.storage_provider(ip(A));
                owned(&mut sim, A, async move {
                    match way {
                        "moved" => {
                            put_synced(&provider, "m/meta", None).await;
                            moonpool_buggify::record::claim("s", "m/meta");
                            put_synced(&provider, "n/x", Some(("", 7))).await;
                            provider.rename("n/x", "m/x").await.expect("rename");
                            provider.sync_dir("n").await.expect("sync dir");
                            provider.sync_dir("m").await.expect("sync dir");
                            provider.delete("m/x").await.expect("delete");
                        }
                        "moved from a lost directory" => {
                            provider.create_dir_all("a").await.expect("directory");
                            put_synced(&provider, "a/z", None).await;
                            moonpool_buggify::record::claim("s", "a/z");
                            put_synced(&provider, "a/x", Some(("", 7))).await;
                            provider.rename("a/x", "n/x").await.expect("rename");
                            provider.sync_dir("n").await.expect("sync dir");
                            provider.sync_dir("a").await.expect("sync dir");
                            provider.delete("n/x").await.expect("delete");
                        }
                        "two stores" => {
                            put_synced(&provider, "m/meta", None).await;
                            moonpool_buggify::record::claim("s", "m/meta");
                            put_synced(&provider, "n/x", Some(("", 7))).await;
                            provider.delete("n/x").await.expect("delete");
                            put_unnamed(&provider, "m/x", Some(("", 8))).await;
                        }
                        "two stores, claim goes" => {
                            put_synced(&provider, "n/x", Some(("", 7))).await;
                            provider.delete("n/x").await.expect("delete");
                            put_unnamed(&provider, "m/x", Some(("", 8))).await;
                            put_unnamed(&provider, "m/z", None).await;
                            moonpool_buggify::record::claim("s", "m/z");
                        }
                        _ => {
                            put_synced(&provider, "m/k", Some(("", 8))).await;
                            put_synced(&provider, "n/k", Some(("", 7))).await;
                            put_unnamed(&provider, "n/z", None).await;
                            moonpool_buggify::record::claim("s", "n/z");
                            if way == "comes back" {
                                provider.delete("n/k").await.expect("delete");
                            }
                            if way.starts_with("is torn") {
                                let file = provider.open("n/k", OpenOptions::read_write());
                                let file = file.await.expect("open");
                                file.write_at(0, &[9; 512]).await.expect("write");
                            }
                            if way == "is torn, delete in flight" {
                                // The crash comes first, so it never lands.
                                let mut delete = Box::pin(provider.delete("m/k"));
                                std::future::poll_fn(|cx| {
                                    assert!(delete.as_mut().poll(cx).is_pending());
                                    std::task::Poll::Ready(())
                                })
                                .await;
                            }
                        }
                    }
                });
                if way == "rots" {
                    sim.corrupt_process_file_bytes(ip(A), "n/k", 0..512)
                        .expect("the file is there");
                }
                let case = format!("{way}, repairs: {repairs}");
                let before = shards_lost_on_a(&sim, &book);
                assert!(!before.contains(&"t"), "{case}: {before:?} before");
                sim.simulate_crash_for_process(ip(A), true);
                let lost = shards_lost_on_a(&sim, &book);
                assert!(!lost.contains(&"t"), "{case}: {lost:?}");
                let left: &[&str] = match way {
                    "moved" | "two stores" => &["m/meta"],
                    "moved from a lost directory" | "two stores, claim goes" => &[],
                    _ => &["m/k", "n/k", "n/z"],
                };
                assert_eq!(names_on_a(&sim), left, "{case}");
            }
        }
    }

    /// The files on `A`, but for those that [`two_stores`] makes.
    fn names_on_a(sim: &SimWorld) -> Vec<String> {
        let inner = sim.inner.read();
        let files = inner.storage.state.path_to_file.keys();
        files
            .filter(|(owner, path)| *owner == ip(A) && !["d/f", "e/f"].contains(&path.as_str()))
            .map(|(_, path)| path.clone())
            .collect()
    }

    /// A crash takes each name whose loss the rule allows, and the shard `t` has
    /// no copy to spare. A name that costs nothing goes also when the machine
    /// holds a damaged copy that must heal. An empty file that comes back costs
    /// the shard of its claim alone. A loss that the crash made before does not
    /// count again in the price of the next one.
    #[test]
    fn a_crash_takes_each_name_that_the_rule_allows() {
        for way in ["free", "claimed", "second"] {
            for repairs in [false, true] {
                let (mut sim, _book) = two_stores(repairs);
                if way == "free" {
                    sim.wipe_storage_for_process(ip(B));
                    let provider = sim.storage_provider(ip(A));
                    owned(&mut sim, A, async move {
                        put_synced(&provider, "d/g", None).await;
                    });
                    sim.corrupt_process_file_bytes(ip(A), "d/g", 0..512)
                        .expect("the file is there");
                } else {
                    sim.corrupt_process_file_bytes(ip(B), "e/f", 0..512)
                        .expect("the file is there");
                }
                let provider = sim.storage_provider(ip(A));
                owned(&mut sim, A, async move {
                    let claim = moonpool_buggify::record::claim;
                    if way == "second" {
                        put_synced(&provider, "m/meta", None).await;
                        claim("s", "m/meta");
                        put_unnamed(&provider, "m/x", Some(("", 7))).await;
                        put_unnamed(&provider, "n/y", Some(("s", 9))).await;
                        return;
                    }
                    let file = provider.open("n/c", OpenOptions::create_write());
                    drop(file.await.expect("open"));
                    if way == "claimed" {
                        claim("s", "n/c");
                        provider.sync_dir("n").await.expect("sync dir");
                        provider.delete("n/c").await.expect("delete");
                    }
                });
                sim.simulate_crash_for_process(ip(A), true);
                let left: &[&str] = match way {
                    "free" => &["d/g"],
                    "claimed" => &["n/c"],
                    _ => &["m/meta"],
                };
                assert_eq!(names_on_a(&sim), left, "{way}, repairs: {repairs}");
            }
        }
    }

    /// The price of a name that a crash takes is what the disk loses with it, and
    /// no more: a lost entry keeps its owner, and a record belongs to the
    /// directory where the code declared it, also in a file that moved.
    #[test]
    fn the_price_of_a_name_is_what_its_loss_costs() {
        for way in ["claim goes", "older file moved", "new file moved"] {
            for repairs in [false, true] {
                let (mut sim, book) = two_stores(repairs);
                let provider = sim.storage_provider(ip(A));
                owned(&mut sim, A, async move {
                    let claim = moonpool_buggify::record::claim;
                    match way {
                        "claim goes" => {
                            put_synced(&provider, "m/x", None).await;
                            put_unnamed(&provider, "m/z", Some(("", 7))).await;
                            claim("s", "m/z");
                        }
                        "older file moved" => {
                            put_synced(&provider, "m/z", None).await;
                            claim("t", "m/z");
                            put_synced(&provider, "n/z", None).await;
                            claim("s", "n/z");
                            put_synced(&provider, "n/x", Some(("", 7))).await;
                            provider.rename("n/x", "m/x").await.expect("rename");
                            provider.sync_dir("n").await.expect("sync dir");
                            provider.sync_dir("m").await.expect("sync dir");
                            provider.delete("m/x").await.expect("delete");
                        }
                        _ => {
                            put_unnamed(&provider, "n/x", Some(("", 7))).await;
                            provider.rename("n/x", "m/x").await.expect("rename");
                            claim("s", "m/x");
                        }
                    }
                });
                if way == "claim goes" {
                    sim.corrupt_process_file_bytes(ip(A), "m/x", 0..512)
                        .expect("the file is there");
                }
                let case = format!("{way}, repairs: {repairs}");
                let names: &[&str] = match way {
                    "claim goes" => &["m/z"],
                    _ => &["m/x"],
                };
                let before = shards_lost_on_a(&sim, &book);
                let price = cost_of_names(&sim, names);
                assert!(!price.contains(&"t".to_string()), "{case}: {price:?}");
                sim.simulate_crash_for_process(ip(A), true);
                // What was lost before has a price only when it is lost again.
                let is_new = |shard: &&str| !before.contains(shard);
                let lost: Vec<_> = (shards_lost_on_a(&sim, &book).into_iter())
                    .filter(is_new)
                    .collect();
                let paid: Vec<_> = (price.iter().map(String::as_str)).filter(is_new).collect();
                assert_eq!(lost, paid, "{case}");
            }
        }
    }

    /// A crash after a random program over a few names, on a machine that may
    /// lose no copy, takes no copy: each loss has a price.
    fn a_crash_of_random_names_takes_no_copy(seeds: Range<u64>) {
        let paths = ["a/x", "a/z", "m/x", "m/z", "n/x", "n/z"];
        for seed in seeds {
            let (mut sim, book) = two_stores(seed % 2 == 0);
            crate::sim::rng::set_sim_seed(seed);
            let draw = |below: usize| crate::sim::rng::sim_random_range(0..below);
            // Two copies of three must stay, and those of `B` are lost.
            for path in ["d/f", "e/f"] {
                sim.corrupt_process_file_bytes(ip(B), path, 0..512)
                    .expect("the file is there");
            }
            let provider = sim.storage_provider(ip(A));
            let program = Arc::new(std::sync::Mutex::new(Vec::new()));
            let steps = Arc::clone(&program);
            owned(&mut sim, A, async move {
                provider.create_dir_all("a").await.expect("directory");
                for _ in 0..6 + draw(12) {
                    let (path, other) = (paths[draw(6)], paths[draw(6)]);
                    let directory = super::directory_of(path);
                    let is_there = provider.exists(path).await.expect("exists");
                    let step = match draw(15) {
                        0..=5 if !is_there => {
                            let of = [None, Some(("", 7)), Some(("", 8)), Some(("s", 9))][draw(4)];
                            put_unnamed(&provider, path, of).await;
                            format!("put {path} {of:?}")
                        }
                        6..=7 if is_there => {
                            provider.delete(path).await.expect("delete");
                            format!("delete {path}")
                        }
                        8..=9 if is_there && path != other => {
                            provider.rename(path, other).await.expect("rename");
                            format!("rename {path} {other}")
                        }
                        10..=11 if is_there => {
                            let shard = ["s", "s", "t"][draw(3)];
                            moonpool_buggify::record::claim(shard, path);
                            format!("claim {shard} {path}")
                        }
                        12 => {
                            moonpool_buggify::record::give_up(directory);
                            format!("give up {directory}")
                        }
                        13..=14 => {
                            let directory = [directory, directory, "."][draw(3)];
                            provider.sync_dir(directory).await.expect("sync dir");
                            format!("sync {directory}")
                        }
                        _ => continue,
                    };
                    steps.lock().expect("one task").push(step);
                }
            });
            let before = shards_lost_on_a(&sim, &book);
            sim.simulate_crash_for_process(ip(A), true);
            let lost = shards_lost_on_a(&sim, &book);
            let unpaid: Vec<_> = lost.iter().filter(|s| !before.contains(s)).collect();
            assert!(
                unpaid.is_empty(),
                "seed {seed}: {unpaid:?} after {program:?}"
            );
        }
    }

    #[test]
    fn a_crash_of_random_names_takes_no_copy_that_the_rule_needs_seeds_0_to_66() {
        a_crash_of_random_names_takes_no_copy(0..67);
    }

    #[test]
    fn a_crash_of_random_names_takes_no_copy_that_the_rule_needs_seeds_67_to_133() {
        a_crash_of_random_names_takes_no_copy(67..134);
    }

    #[test]
    fn a_crash_of_random_names_takes_no_copy_that_the_rule_needs_seeds_134_to_199() {
        a_crash_of_random_names_takes_no_copy(134..200);
    }

    /// A store that the code gave up costs nothing when a crash takes its whole
    /// directory. A store in use beside it in that directory still pays.
    #[test]
    fn a_lost_directory_of_a_store_given_up_costs_nothing() {
        for in_use in [false, true] {
            for repairs in [false, true] {
                let (mut sim, book) = two_stores(repairs);
                let provider = sim.storage_provider(ip(A));
                owned(&mut sim, A, async move {
                    for directory in ["p", "p/old", "p/new"] {
                        provider.create_dir_all(directory).await.expect("directory");
                    }
                    put_synced(&provider, "p/old/x", Some(("", 7))).await;
                    moonpool_buggify::record::give_up("p/old");
                    if in_use {
                        put_synced(&provider, "p/new/x", Some(("s", 8))).await;
                    }
                });
                let price = cost_of_names(&sim, &["p"]);
                sim.simulate_crash_for_process(ip(A), true);
                let paid: &[&str] = if in_use { &["s"] } else { &[] };
                let case = format!("in use: {in_use}, repairs: {repairs}");
                assert_eq!(shards_lost_on_a(&sim, &book), paid, "{case}");
                assert_eq!(price, paid, "{case}");
            }
        }
    }

    /// The only record of a file is one that a crash took whole, and that the
    /// code keeps: the file still names the shard, by every way to read it.
    #[test]
    fn a_file_with_only_a_hole_names_its_shard() {
        let (mut sim, book) = two_stores(false);
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            put_synced(&provider, "n/a", None).await;
            let file = provider.open("n/a", OpenOptions::read_write());
            let file = file.await.expect("open");
            moonpool_buggify::record!("s", 8, [("n/a", 512..1024)]);
            file.write_at(512, &[8; 512]).await.expect("write");
        });
        sim.simulate_crash_for_process(ip(A), true);
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            // The other file with a record of the shard goes.
            provider.delete("d/f").await.expect("delete");
            let kept = moonpool_buggify::record::Location::kept("n/a", 512..1024);
            moonpool_buggify::record!("s", 8, [kept]);
        });
        assert_eq!(shards_lost_on_a(&sim, &book), ["s"]);
    }

    /// A record of a store given up that the disk holds no byte of any more
    /// costs nothing, as one with bytes.
    #[test]
    fn a_hole_in_a_store_given_up_costs_nothing() {
        for give_up in [false, true] {
            let (mut sim, book) = two_stores(false);
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                put_synced(&provider, "n/a", Some(("", 7))).await;
                let file = provider.open("n/a", OpenOptions::read_write());
                let file = file.await.expect("open");
                moonpool_buggify::record!("", 8, [("n/a", 512..1024)]);
                file.write_at(512, &[8; 512]).await.expect("write");
            });
            sim.simulate_crash_for_process(ip(A), true);
            owned(&mut sim, A, async move {
                let kept = moonpool_buggify::record::Location::kept("n/a", 512..1024);
                moonpool_buggify::record!("", 8, [kept]);
                if give_up {
                    moonpool_buggify::record::give_up("n");
                }
            });
            let lost = shards_lost_on_a(&sim, &book);
            assert_eq!(lost.is_empty(), give_up, "{lost:?}");
        }
    }

    /// A record of a store in use pays, also when a file that the code gave up
    /// has now the name that the record was declared at, and when a part of
    /// the record is in a file given up.
    #[test]
    fn a_record_in_use_pays_beside_a_file_given_up() {
        for way in ["old name", "two files"] {
            for give_up in [false, true] {
                let (mut sim, book) = two_stores(false);
                let provider = sim.storage_provider(ip(A));
                owned(&mut sim, A, async move {
                    if way == "old name" {
                        put_synced(&provider, "n/x", Some(("", 7))).await;
                    } else {
                        moonpool_buggify::record!("", 7, [("n/x", 0..512), ("n/y", 0..512)]);
                        put_synced(&provider, "n/x", None).await;
                        put_synced(&provider, "n/y", None).await;
                    }
                    provider.rename("n/x", "m/x").await.expect("rename");
                    if way == "old name" {
                        put_synced(&provider, "n/x", None).await;
                    }
                    provider.sync_dir("n").await.expect("sync dir");
                    provider.sync_dir("m").await.expect("sync dir");
                    if give_up {
                        moonpool_buggify::record::give_up("n");
                    }
                });
                for path in ["m/x", "n/y"] {
                    if way == "two files" || path == "m/x" {
                        sim.corrupt_process_file_bytes(ip(A), path, 0..512)
                            .expect("the file is there");
                    }
                }
                let lost = shards_lost_on_a(&sim, &book);
                assert_eq!(lost, ["s", "t"], "{way}, give up: {give_up}");
            }
        }
    }

    /// The code declares a record and has not written it yet, so the disk is
    /// as it was. A crash cuts the record all the same, and a store that
    /// repairs nothing then refuses the wrong bytes beside it, which it read
    /// around before. The crash has that price before it lands.
    #[test]
    fn a_crash_of_a_quiet_disk_pays_for_a_record_that_is_declared() {
        for declared in [false, true] {
            let (mut sim, book) = world();
            declare_no_repairs(&book);
            for machine in [A, B, C] {
                write_record(&mut sim, machine, "d/f", Some(1), true);
            }
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                // A record in both files names them together, as the header of
                // a journal pair does.
                moonpool_buggify::record!("s", 2, [("d/f", 512..1024), ("d/hint", 0..512)]);
                for (path, at, len) in [("d/f", 512, 512), ("d/hint", 0, 1024)] {
                    let options = OpenOptions::read_write().create(true);
                    let file = provider.open(path, options).await.expect("open");
                    file.write_at(at, &vec![5; len]).await.expect("write");
                    file.sync_all().await.expect("sync");
                }
                provider.sync_dir("d").await.expect("sync dir");
            });
            sim.corrupt_process_file_bytes(ip(A), "d/hint", 512..1024)
                .expect("corrupt");
            if declared {
                owned(&mut sim, A, async {
                    moonpool_buggify::record!("s", 3, [("d/f", 1024..1536)]);
                });
            }
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::new(), "read around");
            let dirty = sim.inner.read().storage.state.copy_marks(ip(A)).dirty;
            assert_eq!(dirty.contains("s"), declared, "the price of the crash");
            crash_judged(&mut sim);
            let lost = book.lost("s").contains(&ip(A));
            assert_eq!(lost, declared, "after the crash");
            assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
        }
    }

    /// The code writes over a sector that does not read, and does not sync it
    /// yet. A crash can keep the old sector, which does not read again, and a
    /// store that repairs nothing refuses its copy there. The crash has that
    /// price before it lands.
    #[test]
    fn a_crash_that_brings_an_unreadable_sector_back_has_its_price() {
        for synced in [false, true] {
            let (mut sim, book) = world();
            declare_no_repairs(&book);
            for machine in [A, B, C] {
                write_record(&mut sim, machine, "d/f", Some(1), true);
            }
            write_on_a(&mut sim, &[("d/pad", Said::Nothing)], true);
            {
                let mut world = sim.inner.write();
                let state = &mut world.storage.state;
                let pad = state.path_to_file[&(ip(A), "d/pad".to_string())];
                let file = state.files.get_mut(&pad).expect("the pad");
                file.image.make_unreadable(0);
                file.image.mark_damaged(0..1);
            }
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]), "it does not read");
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let file = provider.open("d/pad", options).await.expect("open");
                file.write_at(0, &[8; 512]).await.expect("write");
                if synced {
                    file.sync_all().await.expect("sync");
                }
            });
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::new(), "written again");
            let dirty = sim.inner.read().storage.state.copy_marks(ip(A)).dirty;
            assert_eq!(dirty.contains("s"), !synced, "synced: {synced}");
        }
    }

    /// New damage on a file of no store is a new fault, also where the code
    /// repaired older damage.
    #[test]
    fn damage_on_a_repaired_file_of_no_store_costs_the_copy_again() {
        let (mut sim, book) = world();
        declare_no_repairs(&book);
        for machine in [A, B, C] {
            write_record(&mut sim, machine, "d/f", Some(1), true);
        }
        for _ in 0..2 {
            write_on(&mut sim, A, &[("e/manifest", Said::Nothing)], true);
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::new());
            sim.corrupt_process_file_bytes(ip(A), "e/manifest", 0..512)
                .expect("corrupt");
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]));
        }
    }

    /// A crash loses a file of no store whose name was never synced, alone
    /// or with its directory. The code cannot count on it, so the loss costs a
    /// shard that repairs nothing no copy.
    #[test]
    fn a_lost_name_of_no_store_is_free_for_a_store_that_repairs_nothing() {
        for directory_synced in [true, false] {
            let (mut sim, book) = losing_names(1.0);
            declare_no_repairs(&book);
            write_record(&mut sim, A, "d/old", Some(1), true);
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                provider.create_dir_all("m").await.expect("mkdir");
                if directory_synced {
                    provider.sync_dir(".").await.expect("sync dir");
                }
                let file = provider
                    .open("m/new", OpenOptions::create_write())
                    .await
                    .expect("open");
                file.write_at(0, &[7; 512]).await.expect("write");
                file.sync_all().await.expect("sync");
                if !directory_synced {
                    provider.sync_dir("m").await.expect("sync dir");
                }
            });
            crash_judged(&mut sim);
            assert_eq!(has_directory(&sim, "m"), directory_synced, "what is lost");
            assert!(
                !book.knows_damaged(ip(A), "s"),
                "directory synced: {directory_synced}"
            );
        }
    }

    /// `e/manifest` on `machine` is damaged as far as the rule allows.
    /// Whether it was.
    fn damage_manifest(sim: &SimWorld, machine: &str) -> bool {
        let landed = sim.corrupt_process_file_bytes_gated(ip(machine), "e/manifest", 0..512);
        sim.refresh_shard_copies(None);
        landed.expect("the file is there")
    }

    /// The code repairs a struck file, and then makes its directory a store:
    /// new damage there is free, and the old mark does not come back.
    #[test]
    fn a_repaired_strike_is_forgotten() {
        let (mut sim, book) = world();
        declare_no_repairs(&book);
        for machine in [A, B, C] {
            write_record(&mut sim, machine, "d/f", Some(1), true);
            write_on(&mut sim, machine, &[("e/manifest", Said::Nothing)], true);
        }
        for machine in [A, B, C] {
            assert!(
                damage_manifest(&sim, machine),
                "{machine} may lose its copy"
            );
            write_on(&mut sim, machine, &[("e/manifest", Said::Nothing)], true);
            write_on(&mut sim, machine, &[("e/f", Said::Record(1))], true);
            assert!(damage_manifest(&sim, machine), "{machine}: free in a store");
            assert_eq!(book.lost("s"), BTreeSet::new(), "{machine}");
            assert_eq!(book.tick(Duration::from_millis(1)), Vec::new(), "{machine}");
        }
    }

    /// The disk swallows or corrupts a write with no key over the last key of
    /// a directory. The price and the mark read the same disk, so a fault that
    /// the rule allows leaves no loss that it forbids.
    #[test]
    fn a_fault_on_the_write_that_ends_a_store_costs_what_its_price_said() {
        for phantom in [true, false] {
            let (mut sim, book) = world();
            declare_no_repairs(&book);
            for machine in [A, B, C] {
                write_record(&mut sim, machine, "d/f", Some(1), true);
                write_on(&mut sim, machine, &[("e/f", Said::Record(1))], true);
            }
            assert!(sim.admit_fault(&Fault::Wipe(ip(B))).is_ok(), "one may go");
            let probability = |hit: bool| if hit { 1.0 } else { 0.0 };
            sim.set_storage_config(StorageConfiguration {
                phantom_write_probability: probability(phantom),
                write_corruption_probability: probability(!phantom),
                ..StorageConfiguration::fast_local()
            });
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let file = provider
                    .open("d/f", OpenOptions::read_write())
                    .await
                    .expect("open");
                file.write_at(0, &[9; 512]).await.expect("write");
            });
            sim.refresh_shard_copies(None);
            assert_eq!(
                book.tick(Duration::from_millis(1)),
                Vec::new(),
                "phantom: {phantom}"
            );
        }
    }

    /// A fault damaged a file of a store. The code writes the file again with
    /// no sync, so the disk still holds the old damage, and it takes the store
    /// away. The disk then corrupts none, one or both sectors of the next
    /// write, that brings a record in the first one. Only damage of this
    /// write strikes the file: the old damage below the second sector, or
    /// past the end of the write in it, is no loss of the whole copy.
    #[test]
    fn a_corrupt_write_strikes_only_the_sectors_it_damaged() {
        for (len, old) in [(1024, 512..1024), (600, 600..1024)] {
            let mut hits = BTreeSet::new();
            for seed in 1..=32 {
                let (mut sim, _book) = world();
                crate::sim::rng::set_sim_seed(seed);
                for machine in [A, B, C] {
                    write_record(&mut sim, machine, "d/f", Some(1), true);
                }
                write_on(&mut sim, A, &[("e/store", Said::Record(1))], true);
                write_two_sectors(&mut sim, None, 1024, true);
                sim.corrupt_process_file_bytes(ip(A), "e/f", old.clone())
                    .expect("corrupt");
                write_two_sectors(&mut sim, None, len, false);
                let provider = sim.storage_provider(ip(A));
                owned(&mut sim, A, async move {
                    provider.delete("e/store").await.expect("delete");
                    provider.sync_dir("e").await.expect("sync dir");
                });
                sim.set_storage_config(StorageConfiguration {
                    write_corruption_probability: 0.5,
                    ..StorageConfiguration::fast_local()
                });
                write_two_sectors(&mut sim, Some(1), len, false);
                let inner = sim.inner.read();
                let state = &inner.storage.state;
                let file = &state.files[&state.path_to_file[&(ip(A), "e/f".to_string())]];
                let hit = [0, 1].map(|sector| file.image.is_corrupt(sector));
                assert_eq!(state.is_struck(ip(A)), hit[1], "{len} bytes: {hit:?}");
                hits.insert(hit);
            }
            assert_eq!(hits.len(), 4, "each way to hit two sectors: {hits:?}");
        }
    }

    /// B lost its copy, so the rule refuses each fault on the disk of A. A fault
    /// that hits few sectors of a large write or a large read asks for few prices:
    /// one read of the disk for each sector would take minutes.
    #[test]
    fn a_large_transfer_asks_the_price_of_the_sectors_that_a_fault_hits() {
        const LEN: usize = 1 << 20;
        let (mut sim, _book) = world();
        for machine in [A, B, C] {
            write_unsynced(&mut sim, machine, "data");
            sync(&mut sim, machine, "data");
        }
        sim.corrupt_process_file_bytes(ip(B), "data", 0..512)
            .expect("corrupt");
        sim.set_storage_config(StorageConfiguration {
            write_corruption_probability: 0.005,
            read_corruption_probability: 0.005,
            ..StorageConfiguration::fast_local()
        });
        let asked = |sim: &SimWorld| {
            let inner = sim.inner.read();
            let prices = &inner.storage.state.prices;
            prices.swap(0, std::sync::atomic::Ordering::Relaxed)
        };
        let provider = sim.storage_provider(ip(A));
        asked(&sim);
        owned(&mut sim, A, async move {
            let file = provider
                .open("data", OpenOptions::read_write())
                .await
                .expect("open");
            file.write_at(0, &vec![7; LEN]).await.expect("write");
            let mut back = vec![0; LEN];
            let read = file.read_at(0, &mut back).await.expect("read");
            assert_eq!(read, LEN);
            assert!(back.iter().all(|byte| *byte == 7), "the rule refuses all");
        });
        let sectors = (LEN / SECTOR_SIZE) as u64;
        let prices = asked(&sim);
        assert!(prices > 0, "no fault hit a sector");
        assert!(
            prices < sectors / 4,
            "{prices} prices for {sectors} sectors"
        );
    }

    /// The code of A writes `len` bytes in two sectors of `e/f`, the first one
    /// with a record of `s` when `record` names one, and syncs them and the
    /// name when `synced`.
    fn write_two_sectors(sim: &mut SimWorld, record: Option<u64>, len: usize, synced: bool) {
        let provider = sim.storage_provider(ip(A));
        owned(sim, A, async move {
            let options = OpenOptions::read_write().create(true);
            let file = provider.open("e/f", options).await.expect("open");
            if let Some(id) = record {
                moonpool_buggify::record!("s", id, [("e/f", 0..512)]);
            }
            file.write_at(0, &vec![7; len]).await.expect("write");
            if synced {
                file.sync_all().await.expect("sync");
                provider.sync_dir("e").await.expect("sync dir");
            }
        });
    }

    /// Damage that was free because no shard was on the machine stays free
    /// once a shard names it, beside a file claimed for a family and in no
    /// store.
    #[test]
    fn free_damage_stays_free_once_a_shard_names_the_machine() {
        for claimed in [true, false] {
            let (mut sim, book) = world();
            book.declare(
                Some(ip(A)),
                Duration::ZERO,
                Declaration {
                    name: "s".to_string(),
                    keep: Some(Keep::Majority),
                    sets: Some(Vec::new()),
                    epoch: None,
                    site: "test",
                    repairs: None,
                },
            );
            for machine in [A, B, C] {
                if claimed {
                    write_on(&mut sim, machine, &[("e/f", Said::Family)], true);
                }
                write_on(&mut sim, machine, &[("e/manifest", Said::Nothing)], true);
                assert!(damage_manifest(&sim, machine), "{machine} holds no copy");
            }
            book.declare(
                Some(ip(A)),
                Duration::ZERO,
                Declaration {
                    name: "fam/2".to_string(),
                    keep: Some(Keep::Majority),
                    sets: Some(vec![replicas([A, B, C])]),
                    epoch: None,
                    site: "test",
                    repairs: Some(false),
                },
            );
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("fam/2"), BTreeSet::new(), "claimed: {claimed}");
        }
    }

    /// Three machines with a copy of `s`, whose code repairs no damage, and
    /// each with a manifest in `e`, which is no store.
    fn manifests_beside_stores() -> (SimWorld, ShardBook) {
        let (mut sim, book) = world();
        declare_no_repairs(&book);
        for machine in [A, B, C] {
            write_record(&mut sim, machine, "d/f", Some(1), true);
            write_on(&mut sim, machine, &[("e/manifest", Said::Nothing)], true);
        }
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::new());
        (sim, book)
    }

    /// The code appends to a manifest, and the writeback fails and drops what
    /// the cache can read again from the disk. An append has no old bytes, so
    /// the cache keeps it, and it counts as lost until a crash settles it.
    /// Sectors that the crash keeps read right, and the code never writes them
    /// again: they are no damage. (`parosd-sim`, seed top 6409403287988265196.)
    #[test]
    fn an_append_that_a_crash_keeps_after_a_failed_writeback_is_no_damage() {
        let (mut sim, book) = manifests_beside_stores();
        let quiet = StorageConfiguration {
            clean_crash_probability: 0.0,
            correlated_rollback_probability: 0.0,
            length_survives_crash_probability: 1.0,
            ..StorageConfiguration::fast_local()
        };
        sim.set_storage_config(StorageConfiguration {
            writeback_error_probability: 1.0,
            writeback_error_revert_probability: 1.0,
            ..quiet.clone()
        });
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let options = OpenOptions::read_write();
            let file = provider.open("e/manifest", options).await.expect("open");
            let end = file.size().await.expect("size");
            file.write_at(end, &[9; 8 * 512]).await.expect("write");
        });
        sim.refresh_shard_copies(None);
        let a = BTreeSet::from([ip(A)]);
        assert_eq!(book.lost("s"), a, "the append is only in the cache");
        sim.set_storage_config(quiet);
        crash_judged(&mut sim);
        let world = sim.inner.read();
        let state = &world.storage.state;
        let file_id = state.path_to_file[&(ip(A), "e/manifest".to_string())];
        let image = &state.files[&file_id].image;
        let bytes = image.visible_bytes();
        let kept = bytes.chunks(512).filter(|sector| *sector == [9; 512]);
        assert!(kept.count() > 0, "the crash kept a part of the append");
        assert!(!image.has_damage(), "and it reads right");
        drop(world);
        assert_eq!(book.lost("s"), BTreeSet::new());
    }

    /// The code gives up a store and starts a new one in its directory, with
    /// a manifest first. The old record there makes no store, also when the
    /// code opens its file again: damage in the manifest costs each copy of
    /// the machine, until the new store has a record.
    #[test]
    fn what_a_given_up_store_left_makes_no_new_file_free() {
        for (given_up, opened, repairs) in [
            (false, false, false),
            (false, false, true),
            (true, false, false),
            (true, false, true),
            (true, true, false),
            (true, true, true),
        ] {
            let case = format!("given up: {given_up}, opened: {opened}, repairs: {repairs}");
            let (mut sim, book) = world();
            if !repairs {
                declare_no_repairs(&book);
            }
            for machine in [A, B, C] {
                write_record(&mut sim, machine, "d/f", Some(1), true);
            }
            write_on(&mut sim, A, &[("e/old", Said::OtherRecord(1))], true);
            if given_up {
                owned(&mut sim, A, async {
                    moonpool_buggify::record::give_up("e");
                });
            }
            write_on(&mut sim, A, &[("e/new", Said::Nothing)], true);
            if opened {
                let provider = sim.storage_provider(ip(A));
                owned(&mut sim, A, async move {
                    let options = OpenOptions::read_only();
                    drop(provider.open("e/old", options).await.expect("open"));
                });
            }
            sim.corrupt_process_file_bytes(ip(A), "e/new", 0..512)
                .expect("corrupt");
            sim.refresh_shard_copies(None);
            let lost = book.lost("s").contains(&ip(A));
            assert_eq!(lost, given_up, "damage in a new file, {case}");
            write_on(&mut sim, A, &[("e/first", Said::OtherRecord(2))], true);
            sim.refresh_shard_copies(None);
            let lost = book.lost("s");
            assert_eq!(lost, BTreeSet::new(), "the new store is there, {case}");
        }
    }

    /// The new store writes its first record under a name that the disk still
    /// gives to a file of the store given up. A crash can bring that file
    /// back, so nothing makes the directory a store before the sync of it.
    #[test]
    fn a_name_that_a_given_up_store_holds_on_the_disk_makes_no_store() {
        let (mut sim, book) = manifests_beside_stores();
        write_on(&mut sim, A, &[("e/old", Said::OtherRecord(1))], true);
        owned(&mut sim, A, async {
            moonpool_buggify::record::give_up("e");
        });
        write_on(&mut sim, A, &[("e/new", Said::Nothing)], true);
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.delete("e/old").await.expect("delete");
            moonpool_buggify::record!("t", 2, [("e/old", 0..512)]);
            let options = OpenOptions::create_write();
            let file = provider.open("e/old", options).await.expect("open");
            file.write_at(0, &[7; 512]).await.expect("write");
            file.sync_all().await.expect("sync");
        });
        for synced in [false, true] {
            if synced {
                sync_dirs(&mut sim, &["e"]);
            }
            sim.corrupt_process_file_bytes(ip(A), "e/new", 0..512)
                .expect("corrupt");
            sim.refresh_shard_copies(None);
            let lost = book.lost("s").contains(&ip(A));
            assert_eq!(lost, !synced, "synced: {synced}");
        }
    }

    #[test]
    fn a_manifest_is_struck_however_its_path_is_spelled() {
        for path in ["e/manifest", "./e/manifest", "e//manifest"] {
            let (sim, book) = manifests_beside_stores();
            let landed = sim.corrupt_process_file_bytes_gated(ip(A), path, 0..512);
            assert!(landed.expect("the file is there"), "{path}");
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]), "{path}");
        }
    }

    /// The directory of a store that was being created is gone after a crash.
    /// The directory that held its name is no store for that.
    #[test]
    fn a_lost_directory_makes_no_store_of_the_directory_above_it() {
        let (mut sim, book) = manifests_beside_stores();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            write_files(&provider, &[("manifest", Said::Nothing)], true).await;
            provider.sync_dir(".").await.expect("sync");
        });
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: "t".to_string(),
                keep: Some(Keep::Majority),
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "test",
                repairs: Some(false),
            },
        );
        for machine in [B, C] {
            write_on(&mut sim, machine, &[("e/t", Said::OtherRecord(1))], true);
        }
        sim.set_storage_config(StorageConfiguration {
            unsynced_dir_entry_loss_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        write_in_new(&mut sim, &["new"], &[("new/f", Said::OtherRecord(1))]);
        crash_judged(&mut sim);
        let landed = sim.corrupt_process_file_bytes_gated(ip(A), "manifest", 0..512);
        assert!(landed.expect("the file is there"));
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]));
    }

    /// How the boot of A can end.
    const ENDS: [fn(&SimWorld); 3] = [
        |sim| sim.simulate_exit_for_process(ip(A)),
        |sim| sim.simulate_crash_for_process(ip(A), true),
        |sim| sim.simulate_kill_keep_cache_for_process(ip(A)),
    ];

    /// Bytes that read wrong for two boots cost what rot costs, and nothing
    /// once these boots are over, however they ended.
    #[test]
    fn wrong_reads_cost_a_copy_until_their_boots_end() {
        for end in ENDS {
            // A file of no store, beside a store that repairs nothing, and a
            // record of a store that repairs damage.
            for (path, whole) in [("e/manifest", true), ("d/f", false)] {
                let (mut sim, book) = if whole {
                    manifests_beside_stores()
                } else {
                    let (mut sim, book) = world();
                    for machine in [A, B, C] {
                        write_record(&mut sim, machine, path, Some(1), true);
                    }
                    (sim, book)
                };
                let wrong = |sim: &SimWorld| {
                    sim.corrupt_process_file_reads_gated(ip(A), path, 0..8, 2)
                        .expect("in the file")
                };
                let lost = |sim: &SimWorld| {
                    sim.refresh_shard_copies(None);
                    let damage = sim.record_damage(ip(A));
                    let whole = book.lost("s").contains(&ip(A));
                    (whole, !damage.damaged.is_empty())
                };
                assert_eq!(lost(&sim), (false, false), "{path}");
                assert!(wrong(&sim), "the rule allows one lost copy");
                assert_eq!(lost(&sim).0, whole, "{path}");
                let costs = lost(&sim);
                assert!(costs.0 || costs.1, "{path}: {costs:?}");
                read_on_a(&mut sim, path, 0..512, false);
                assert_eq!(lost(&sim), costs, "a read ends nothing");
                end(&sim);
                assert_eq!(lost(&sim), costs, "one boot is left");
                end(&sim);
                assert_eq!(lost(&sim), (false, false), "{path}");
            }
        }
    }

    /// A store that repairs nothing holds record 1 in two files of A. Whether
    /// its copy counts lost after each step of `steps`. Another store of A, of
    /// the shard `t`, does the same in two other files.
    fn twins_on_a(steps: &[Twin]) -> Vec<bool> {
        let (mut sim, book) = world();
        declare_no_repairs(&book);
        declare_unrepaired(&book, "t");
        for machine in [A, B, C] {
            let provider = sim.storage_provider(ip(machine));
            owned(&mut sim, machine, async move {
                provider.create_dir_all("d").await.expect("mkdir");
                provider.create_dir_all("e").await.expect("mkdir");
                moonpool_buggify::record!("s", 1, [("d/a", 0..512), ("d/b", 0..512)]);
                moonpool_buggify::record!("t", 1, [("e/a", 0..512), ("e/b", 0..512)]);
                for path in ["d/a", "d/b", "e/a", "e/b"] {
                    let options = OpenOptions::create_write();
                    let file = provider.open(path, options).await.expect("open");
                    file.write_at(0, &[7; 512]).await.expect("write");
                    file.sync_all().await.expect("sync");
                }
                provider.sync_dir("d").await.expect("sync dir");
                provider.sync_dir("e").await.expect("sync dir");
                provider.sync_dir(".").await.expect("sync dir");
            });
        }
        let mut lost = Vec::new();
        for step in steps {
            match step {
                Twin::Wrong(path) => {
                    let boots = 1;
                    let landed = sim.corrupt_process_file_reads_gated(ip(A), path, 0..512, boots);
                    assert!(landed.expect("in the file"));
                }
                Twin::Rot(path) => {
                    sim.corrupt_process_file_bytes(ip(A), path, 0..512)
                        .expect("in the file");
                }
                Twin::Read(path) => read_on_a(&mut sim, path, 0..512, false),
                Twin::Restart => sim.simulate_exit_for_process(ip(A)),
            }
            sim.refresh_shard_copies(None);
            lost.push(book.lost("s").contains(&ip(A)));
        }
        lost
    }

    /// A step of [`twins_on_a`].
    #[derive(Clone, Copy)]
    enum Twin {
        /// The file reads wrong until the next restart.
        Wrong(&'static str),
        Rot(&'static str),
        Read(&'static str),
        Restart,
    }

    /// A store that repairs nothing refuses its copy for good when it reads a
    /// record with no location left. The engine must not count that copy again
    /// when the disk serves the bytes right at the next boot. A store that had
    /// a location left, or that never read the bytes, still has its copy.
    #[test]
    fn a_copy_refused_on_wrong_reads_stays_lost() {
        use Twin::{Read, Restart, Rot, Wrong};
        let (a, b) = ("d/a", "d/b");
        // Both twins read wrong, and the store saw it.
        let seen = twins_on_a(&[Wrong(a), Wrong(b), Read(a), Read(b), Restart, Restart]);
        assert_eq!(seen, [false, true, true, true, true, true]);
        // It read `a` while `b` was still right, and refused when it met the rot.
        let later = twins_on_a(&[Wrong(a), Read(a), Rot(b), Read(b), Restart]);
        assert_eq!(later, [false, false, true, true, true]);
        // It read nothing of it.
        let unseen = twins_on_a(&[Wrong(a), Wrong(b), Restart]);
        assert_eq!(unseen, [false, true, false]);
        // It went on with `b`: `a` stands for it again when `b` rots.
        let around = twins_on_a(&[Wrong(a), Read(a), Read(b), Restart, Rot(b)]);
        assert_eq!(around, [false; 5]);
        // It never looked after `b` rotted, and `a` reads right at its next boot.
        let never = twins_on_a(&[Wrong(a), Read(a), Rot(b), Restart]);
        assert_eq!(never, [false, false, true, false]);
        // The store of `t` beside it lost its copy, and refuses that one alone.
        let gone = [Rot("e/a"), Rot("e/b"), Wrong(a), Read(a), Restart, Rot(b)];
        assert_eq!(twins_on_a(&gone), [false; 6]);
    }

    /// A crash can come after a store read a record with no location left, and
    /// before it did anything about that. A later boot that reads a location
    /// right goes on with the copy, so the copy counts again. (`sim-shards`,
    /// seed 12334626383384962930: a node that repairs nothing held a whole copy
    /// to the end, and the engine counted it lost.)
    #[test]
    fn a_later_boot_that_reads_right_has_its_copy_again() {
        use Twin::{Read, Restart, Rot, Wrong};
        let (a, b) = ("d/a", "d/b");
        let refused = [Wrong(a), Rot(b), Read(a), Read(b), Restart];
        let then = |more: &[Twin]| {
            let steps: Vec<Twin> = refused.iter().chain(more).copied().collect();
            twins_on_a(&steps).split_off(refused.len() - 1)
        };
        assert_eq!(then(&[Read(b), Read(a)]), [true, true, false]);
        // The rot is there at each boot, so it brings nothing back.
        assert_eq!(then(&[Read(b), Restart, Read(b)]), [true; 4]);
        // It reads wrong again before it reads right.
        let again = [Wrong(a), Read(a), Restart, Read(a)];
        assert_eq!(then(&again), [true, true, true, true, false]);
        // Rot on the location that it read wrong is a fault of its own.
        assert_eq!(then(&[Rot(a), Read(a), Restart, Read(a)]), [true; 5]);
    }

    /// The same after two misdirected reads, on a disk that is right.
    #[test]
    fn a_later_right_read_ends_what_misdirected_reads_cost() {
        let (mut sim, book) = a_record_on_two_files(false, false);
        for right in ["d/x", "d/y"] {
            for path in ["d/x", "d/y"] {
                read_on_a(&mut sim, path, 0..512, true);
            }
            assert!(lost_on_a(&sim, &book), "no location is left");
            sim.simulate_exit_for_process(ip(A));
            assert!(lost_on_a(&sim, &book), "it may have refused its copy");
            read_on_a(&mut sim, right, 0..100, false);
            assert!(lost_on_a(&sim, &book), "it read a part of the record");
            read_on_a(&mut sim, right, 0..512, false);
            assert!(!lost_on_a(&sim, &book), "it goes on with {right}");
        }
    }

    /// The copy is lost since the last boot, and this boot finds no location
    /// again: the store may refuse the copy now.
    #[test]
    fn a_copy_can_be_refused_in_a_second_boot() {
        let (mut sim, book) = a_record_on_two_files(false, false);
        wrong_for_a_boot(&sim, "d/x", 0..512);
        sim.corrupt_process_file_bytes(ip(A), "d/y", 0..512)
            .expect("rot");
        for misdirected in [false, true] {
            read_on_a(&mut sim, "d/x", 0..512, misdirected);
            read_on_a(&mut sim, "d/y", 0..512, false);
            assert!(lost_on_a(&sim, &book), "no location reads");
            if misdirected {
                read_on_a(&mut sim, "d/x", 0..512, false);
                assert!(lost_on_a(&sim, &book), "a right read in the same boot");
            }
            sim.simulate_exit_for_process(ip(A));
            assert!(lost_on_a(&sim, &book), "it may have refused its copy");
        }
        read_on_a(&mut sim, "d/x", 0..512, false);
        assert!(!lost_on_a(&sim, &book), "it goes on with d/x");
    }

    /// A write that no sync covers, in the sectors of the record. A crash takes
    /// it back, and changes nothing in what the store read or did.
    #[test]
    fn a_crash_that_undoes_a_write_beside_keeps_what_a_refusal_says() {
        for right in [false, true] {
            let (mut sim, book) = world();
            declare_no_repairs(&book);
            let write = |sim: &mut SimWorld, machine: &'static str, at: u64, sync: bool| {
                let provider = sim.storage_provider(ip(machine));
                owned(sim, machine, async move {
                    provider.create_dir_all("d").await.expect("mkdir");
                    if sync {
                        moonpool_buggify::record!("s", 1, [("d/x", 0..100), ("d/y", 0..100)]);
                    }
                    for path in ["d/x", "d/y"] {
                        let options = OpenOptions::new().read(true).write(true).create(true);
                        let file = provider.open(path, options).await.expect("open");
                        file.write_at(at, &vec![7; if sync { 8192 } else { 50 }])
                            .await
                            .expect("write");
                        if sync {
                            file.sync_all().await.expect("sync");
                        }
                    }
                    provider.sync_dir("d").await.expect("sync dir");
                    provider.sync_dir(".").await.expect("sync dir");
                });
            };
            for machine in [A, B, C] {
                write(&mut sim, machine, 0, true);
            }
            let refuse = |sim: &mut SimWorld| {
                for path in ["d/x", "d/y"] {
                    read_on_a(sim, path, 0..100, true);
                }
            };
            if right {
                refuse(&mut sim);
                sim.simulate_exit_for_process(ip(A));
                read_on_a(&mut sim, "d/x", 0..100, false);
                read_on_a(&mut sim, "d/y", 0..100, false);
                write(&mut sim, A, 200, false);
            } else {
                write(&mut sim, A, 200, false);
                refuse(&mut sim);
            }
            assert_eq!(lost_on_a(&sim, &book), !right, "before the crash");
            sim.set_storage_config(StorageConfiguration {
                clean_crash_probability: 0.0,
                correlated_rollback_probability: 1.0,
                ..StorageConfiguration::fast_local()
            });
            sim.simulate_crash_for_process(ip(A), true);
            assert_eq!(lost_on_a(&sim, &book), !right, "after the crash");
        }
    }

    /// Reads `path` on A and does not mind an error.
    fn fail_read_on_a(sim: &mut SimWorld, path: &'static str) {
        sim.set_storage_config(StorageConfiguration {
            read_eio_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        let provider = sim.storage_provider(ip(A));
        owned(sim, A, async move {
            let file = provider
                .open(path, OpenOptions::read_write())
                .await
                .expect("open");
            assert!(file.read_at(0, &mut [0; 512]).await.is_err(), "EIO");
        });
        sim.set_storage_config(StorageConfiguration::fast_local());
    }

    fn twin_stores() -> (SimWorld, ShardBook) {
        let (mut sim, book) = world();
        declare_no_repairs(&book);
        for machine in [A, B, C] {
            let provider = sim.storage_provider(ip(machine));
            owned(&mut sim, machine, async move {
                provider.create_dir_all("d").await.expect("mkdir");
                moonpool_buggify::record!("s", 1, [("d/a", 0..512), ("d/b", 0..512)]);
                for path in ["d/a", "d/b"] {
                    let file = provider
                        .open(path, OpenOptions::create_write())
                        .await
                        .expect("open");
                    file.write_at(0, &[7; 512]).await.expect("write");
                    file.sync_all().await.expect("sync");
                }
                provider.sync_dir("d").await.expect("sync dir");
                provider.sync_dir(".").await.expect("sync dir");
            });
        }
        (sim, book)
    }

    fn lost_on_a(sim: &SimWorld, book: &ShardBook) -> bool {
        sim.refresh_shard_copies(None);
        book.lost("s").contains(&ip(A))
    }

    fn wrong_for_a_boot(sim: &SimWorld, path: &str, bytes: Range<u64>) {
        assert!(
            sim.corrupt_process_file_reads_gated(ip(A), path, bytes, 1)
                .expect("in")
        );
    }

    fn refused_by_second(second: fn(&mut SimWorld)) {
        let (mut sim, book) = twin_stores();
        wrong_for_a_boot(&sim, "d/a", 0..512);
        read_on_a(&mut sim, "d/a", 0..512, false);
        assert!(!lost_on_a(&sim, &book));
        second(&mut sim);
        assert!(
            lost_on_a(&sim, &book),
            "it read nothing of the record: refused"
        );
        sim.simulate_exit_for_process(ip(A));
        assert!(lost_on_a(&sim, &book), "refused for good");
    }

    #[test]
    fn a_copy_refused_on_an_unreadable_twin_stays_lost() {
        refused_by_second(|sim| fail_read_on_a(sim, "d/b"));
    }

    #[test]
    fn a_copy_refused_on_a_misdirected_twin_stays_lost() {
        refused_by_second(|sim| {
            let provider = sim.storage_provider(ip(A));
            owned(sim, A, async move {
                let file = provider
                    .open("d/b", OpenOptions::read_write())
                    .await
                    .expect("open");
                file.write_at(512, &[1; 4096]).await.expect("write");
                file.sync_all().await.expect("sync");
            });
            read_on_a(sim, "d/b", 0..512, true);
        });
    }

    /// A write beside, not synced, in the sectors that read wrong; the store
    /// refuses; a crash keeps the old sectors and ends the boot.
    #[test]
    fn a_copy_refused_beside_an_unsynced_write_stays_lost() {
        let (mut sim, book) = world();
        declare_no_repairs(&book);
        for machine in [A, B, C] {
            write_beside(&mut sim, machine, 1, (7, true));
            write_beside(&mut sim, machine, 2, (7, true));
        }
        wrong_for_a_boot(&sim, "d/two", 0..200);
        write_beside(&mut sim, A, 2, (7, false));
        read_on_a(&mut sim, "d/two", 0..200, false);
        assert!(lost_on_a(&sim, &book), "record 1 has no other location");
        sim.set_storage_config(StorageConfiguration {
            clean_crash_probability: 0.0,
            correlated_rollback_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        crash_judged(&mut sim);
        assert!(lost_on_a(&sim, &book), "refused for good");
    }

    /// A strike on a manifest that passes, and a crash that tears another
    /// write in the same sector, which is free.
    #[test]
    fn a_strike_ends_with_its_wrong_reads() {
        for wrong in [false, true] {
            let (mut sim, book) = manifests_beside_stores();
            if wrong {
                wrong_for_a_boot(&sim, "e/manifest", 0..8);
            }
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let file = provider
                    .open("e/manifest", OpenOptions::read_write())
                    .await
                    .expect("open");
                file.write_at(100, &[9; 50]).await.expect("write");
            });
            sim.set_storage_config(StorageConfiguration {
                clean_crash_probability: 0.0,
                correlated_rollback_probability: 1.0,
                ..StorageConfiguration::fast_local()
            });
            crash_judged(&mut sim);
            assert!(
                !lost_on_a(&sim, &book),
                "wrong {wrong}: a tear of an unsynced write is free"
            );
        }
    }

    /// The store writes a record with wrong bytes again as it was, in both
    /// files, and a crash takes the unsynced write back in the first one.
    #[test]
    fn a_repair_of_wrong_reads_that_a_crash_takes_back_loses_nothing() {
        for wrong in [false, true] {
            let (mut sim, book) = world();
            let write = |sim: &mut SimWorld, machine: &'static str, sync: bool| {
                let provider = sim.storage_provider(ip(machine));
                owned(sim, machine, async move {
                    provider.create_dir_all("d").await.expect("mkdir");
                    moonpool_buggify::record!("s", 1, [("d/a", 0..512), ("d/b", 0..512)]);
                    for path in ["d/a", "d/b"] {
                        let options = OpenOptions::new().read(true).write(true).create(true);
                        let file = provider.open(path, options).await.expect("open");
                        file.write_at(0, &[7; 512]).await.expect("write");
                        if sync {
                            file.sync_all().await.expect("sync");
                        }
                    }
                    provider.sync_dir("d").await.expect("sync dir");
                    provider.sync_dir(".").await.expect("sync dir");
                });
            };
            for machine in [A, B, C] {
                write(&mut sim, machine, true);
            }
            if wrong {
                wrong_for_a_boot(&sim, "d/a", 0..512);
            }
            write(&mut sim, A, false);
            sim.set_storage_config(StorageConfiguration {
                clean_crash_probability: 0.0,
                correlated_rollback_probability: 1.0,
                correlated_rollback_max_run: 8,
                ..StorageConfiguration::fast_local()
            });
            crash_judged(&mut sim);
            let damage = sim.record_damage(ip(A));
            assert!(
                !lost_on_a(&sim, &book) && damage.damaged.is_empty(),
                "wrong {wrong}: {damage:?}"
            );
            assert_eq!(sim.record_copies(ip(A)).len(), 1, "wrong {wrong}: the copy");
        }
    }

    /// The pair rule: wrong bytes with no record in two files that share a
    /// declaration cost the copy, because the store refuses to open.
    #[test]
    fn a_copy_refused_on_bytes_with_no_record_stays_lost() {
        let (mut sim, book) = twin_stores();
        for path in ["d/a", "d/b"] {
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let file = provider
                    .open(path, OpenOptions::read_write())
                    .await
                    .expect("open");
                file.write_at(512, &[1; 512]).await.expect("write");
                file.sync_all().await.expect("sync");
            });
            wrong_for_a_boot(&sim, path, 512..1024);
        }
        for path in ["d/a", "d/b"] {
            read_on_a(&mut sim, path, 0..1024, false);
        }
        assert!(lost_on_a(&sim, &book), "refuses to open");
        sim.simulate_exit_for_process(ip(A));
        assert!(lost_on_a(&sim, &book), "refused for good");
    }

    /// Aimed at three boots, where a fault of one boot is there already.
    #[test]
    fn the_longer_of_two_wrong_reads_holds() {
        let (mut sim, _book) = world();
        for machine in [A, B, C] {
            write_record(&mut sim, machine, "d/f", Some(1), true);
        }
        let wrong = |boots| {
            sim.corrupt_process_file_reads_gated(ip(A), "d/f", 0..8, boots)
                .expect("in")
        };
        assert!(wrong(1));
        if wrong(3) {
            sim.simulate_exit_for_process(ip(A));
            assert!(
                !sim.record_damage(ip(A)).damaged.is_empty(),
                "said that it landed for three boots"
            );
        }
    }

    /// The program read other bytes than it wrote, so the read costs the copy
    /// also after the code repaired the damage that was there before it.
    #[test]
    fn a_misdirected_read_strikes_a_machine_that_is_struck_already() {
        let (mut sim, book) = manifests_beside_stores();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let options = OpenOptions::create_write();
            let file = provider.open("e/big", options).await.expect("open");
            file.write_at(0, &[7; 8192]).await.expect("write");
            file.sync_all().await.expect("sync");
            provider.sync_dir("e").await.expect("sync dir");
        });
        assert!(damage_manifest(&sim, A));
        sim.set_storage_config(StorageConfiguration {
            misdirect_read_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let options = OpenOptions::read_write();
            let file = provider.open("e/big", options).await.expect("open");
            file.read_at(0, &mut [0; 512]).await.expect("read");
        });
        sim.set_storage_config(StorageConfiguration::fast_local());
        assert_eq!(
            sim.take_storage_fault_records()
                .iter()
                .filter(|record| record.kind == StorageFaultKind::MisdirectedRead)
                .count(),
            1
        );
        write_on(&mut sim, A, &[("e/manifest", Said::Nothing)], true);
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]));
    }

    /// A read `bytes` of `path` on A, from the wrong place when `misdirected`.
    fn read_on_a(sim: &mut SimWorld, path: &'static str, bytes: Range<u64>, misdirected: bool) {
        sim.set_storage_config(StorageConfiguration {
            misdirect_read_probability: f64::from(u8::from(misdirected)),
            ..StorageConfiguration::fast_local()
        });
        let provider = sim.storage_provider(ip(A));
        owned(sim, A, async move {
            let options = OpenOptions::read_write();
            let file = provider.open(path, options).await.expect("open");
            let len = usize::try_from(bytes.end - bytes.start).expect("fits");
            file.read_at(bytes.start, &mut vec![0; len])
                .await
                .expect("read");
        });
        sim.set_storage_config(StorageConfiguration::fast_local());
        let landed = sim.take_storage_fault_records();
        let landed = (landed.iter()).any(|record| record.kind == StorageFaultKind::MisdirectedRead);
        assert_eq!(landed, misdirected);
    }

    /// Three machines, and A read the first 1024 bytes of its manifest of
    /// 8 KiB from the wrong place.
    fn a_manifest_read_wrong() -> (SimWorld, ShardBook) {
        let (mut sim, book) = manifests_beside_stores();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let options = OpenOptions::create_write();
            let file = provider.open("e/big", options).await.expect("open");
            file.write_at(0, &[7; 8192]).await.expect("write");
            file.sync_all().await.expect("sync");
            provider.sync_dir("e").await.expect("sync dir");
        });
        read_on_a(&mut sim, "e/big", 0..1024, true);
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]), "A read it wrong");
        (sim, book)
    }

    /// The disk held the right bytes all the time. A program that reads its
    /// manifest once more goes on with the right one, and never writes it.
    /// Rot on the same bytes is on the disk, and stays. (paros parosd-sim,
    /// #2143: the scrub of a machine read the header of its manifest twice,
    /// and each copy on that machine counted lost to the end of the run.)
    #[test]
    fn a_manifest_read_wrong_and_then_right_strikes_no_more() {
        for rot in [false, true] {
            let (mut sim, book) = a_manifest_read_wrong();
            read_on_a(&mut sim, "e/big", 4096..8192, false);
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]), "other bytes");
            read_on_a(&mut sim, "e/big", 0..512, false);
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]), "one half");
            if rot {
                sim.corrupt_process_file_bytes(ip(A), "e/big", 0..1024)
                    .expect("rot");
            }
            read_on_a(&mut sim, "e/big", 0..1024, false);
            sim.refresh_shard_copies(None);
            let lost = if rot { vec![ip(A)] } else { Vec::new() };
            assert_eq!(book.lost("s"), lost.into_iter().collect(), "rot: {rot}");
        }
    }

    /// A right read ends only what it gave back: 100 bytes of a sector leave
    /// the rest of the sector as it was.
    #[test]
    fn a_right_read_of_a_part_of_a_sector_ends_only_that_part() {
        let (mut sim, book) = a_manifest_read_wrong();
        for (bytes, lost) in [(0..100, true), (100..1000, true), (1000..1024, false)] {
            read_on_a(&mut sim, "e/big", bytes.clone(), false);
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s").contains(&ip(A)), lost, "{bytes:?}");
        }
    }

    /// What a crash does to a manifest that the code did not sync costs
    /// nothing, also on bytes that the program read wrong before or after.
    #[test]
    fn free_crash_damage_does_not_make_a_misread_last() {
        for misread_first in [true, false] {
            let (mut sim, book) = if misread_first {
                a_manifest_read_wrong()
            } else {
                manifests_beside_stores()
            };
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write().create(true);
                let file = provider.open("e/big", options).await.expect("open");
                if !misread_first {
                    file.write_at(0, &[7; 8192]).await.expect("write");
                    file.sync_all().await.expect("sync");
                    provider.sync_dir("e").await.expect("sync dir");
                }
                file.write_at(0, &[8; 100]).await.expect("write");
            });
            sim.set_storage_config(StorageConfiguration {
                crash_lost_probability: 1.0,
                ..StorageConfiguration::fast_local()
            });
            sim.simulate_crash_for_process(ip(A), true);
            sim.set_storage_config(StorageConfiguration::fast_local());
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::new(), "{misread_first}");
            read_on_a(&mut sim, "e/big", 0..1024, true);
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]), "{misread_first}");
            read_on_a(&mut sim, "e/big", 0..1024, false);
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::new(), "{misread_first}");
        }
    }

    /// Three machines, each with one record on two files of its store, `d/x`
    /// and `d/y`. The declaration names the shard "s", or no shard at all in
    /// a store that "s" claims, as the header of a journal does.
    fn a_record_on_two_files(repairs: bool, claimed: bool) -> (SimWorld, ShardBook) {
        let (mut sim, book) = world();
        declare_on_all(&book, "s", Keep::Majority, Some(repairs));
        for machine in [A, B, C] {
            let provider = sim.storage_provider(ip(machine));
            owned(&mut sim, machine, async move {
                provider.create_dir_all("d").await.expect("mkdir");
                if claimed {
                    moonpool_buggify::record::claim("s", "d/x");
                }
                let shard = if claimed { "" } else { "s" };
                moonpool_buggify::record!(shard, 1, [("d/x", 0..512), ("d/y", 0..512)]);
                for path in ["d/x", "d/y"] {
                    let options = OpenOptions::create_write();
                    let file = provider.open(path, options).await.expect("open");
                    file.write_at(0, &[7; 8192]).await.expect("write");
                    file.sync_all().await.expect("sync");
                }
                provider.sync_dir("d").await.expect("sync dir");
                provider.sync_dir(".").await.expect("sync dir");
            });
        }
        (sim, book)
    }

    /// A record with two locations, and a read of one of them from the wrong
    /// place. A store that repairs nothing goes on with the other location,
    /// and the disk is right: when the store reads the location right, rot on
    /// the other one costs one location, not the copy. A store that repairs
    /// damage may still hold the record lost in memory. (Seed
    /// 1034817748166208814 of `sim-shards`.)
    #[test]
    fn a_right_read_ends_a_wrong_one_where_nothing_repairs() {
        for (repairs, claimed) in [(false, false), (false, true), (true, false), (true, true)] {
            let case = format!("repairs {repairs}, claimed {claimed}");
            let (mut sim, book) = a_record_on_two_files(repairs, claimed);
            read_on_a(&mut sim, "d/x", 0..512, true);
            sim.corrupt_process_file_bytes(ip(A), "d/y", 0..512)
                .expect("rot");
            sim.refresh_shard_copies(None);
            let a = BTreeSet::from([ip(A)]);
            assert_eq!(book.lost("s"), a, "{case}: both are bad");
            read_on_a(&mut sim, "d/x", 0..256, false);
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), a, "{case}: one half is right");
            read_on_a(&mut sim, "d/x", 0..512, false);
            sim.refresh_shard_copies(None);
            let lost = if repairs { a } else { BTreeSet::new() };
            assert_eq!(book.lost("s"), lost, "{case}: read right");
        }
    }

    /// A store that repairs nothing read both locations of a record wrong, so
    /// it refused its copy for good. A right read of one of them afterwards
    /// does not bring the copy back, and neither does the next boot.
    #[test]
    fn a_right_read_does_not_bring_a_refused_copy_back() {
        for claimed in [false, true] {
            for right in ["d/x", "d/y"] {
                let case = format!("claimed {claimed}, {right} read right");
                let (mut sim, book) = a_record_on_two_files(false, claimed);
                sim.refresh_shard_copies(None);
                let a = BTreeSet::from([ip(A)]);
                read_on_a(&mut sim, "d/x", 0..512, true);
                sim.refresh_shard_copies(None);
                assert_eq!(book.lost("s"), BTreeSet::new(), "{case}: one is left");
                read_on_a(&mut sim, "d/y", 0..512, true);
                sim.refresh_shard_copies(None);
                assert_eq!(book.lost("s"), a, "{case}: none is left");
                read_on_a(&mut sim, right, 0..512, false);
                sim.refresh_shard_copies(None);
                assert_eq!(book.lost("s"), a, "{case}: refused");
                sim.simulate_exit_for_process(ip(A));
                sim.refresh_shard_copies(None);
                assert_eq!(book.lost("s"), a, "{case}: the next boot");
            }
        }
    }

    /// A record in a new file, in a directory that no crash keeps yet, is
    /// still a record: a store that repairs nothing refuses it for good.
    #[test]
    fn a_record_read_wrong_beside_no_store_stays_lost() {
        let (mut sim, book) = manifests_beside_stores();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.create_dir_all("n").await.expect("mkdir");
            let options = OpenOptions::create_write();
            let file = provider.open("n/mix", options).await.expect("open");
            moonpool_buggify::record!("s", 2, [("n/mix", 0..100)]);
            file.write_at(0, &[7; 8192]).await.expect("write");
            file.sync_all().await.expect("sync");
        });
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::new());
        read_on_a(&mut sim, "n/mix", 0..512, true);
        read_on_a(&mut sim, "n/mix", 0..512, false);
        sim.simulate_exit_for_process(ip(A));
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]));
    }

    /// A read with no fault leaves the version of the disk as it is, so the
    /// engine does not read the disk again.
    #[test]
    fn a_read_with_no_fault_changes_no_file() {
        let (mut sim, _book) = manifests_beside_stores();
        let versions = |sim: &SimWorld| {
            let world = sim.inner.read();
            let files = world.storage.state.files.values();
            files
                .map(super::super::kept::Versioned::version)
                .collect::<Vec<_>>()
        };
        let (opened, open) = std::sync::mpsc::channel();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let options = OpenOptions::read_only();
            let file = provider.open("e/manifest", options).await.expect("open");
            opened.send(file).expect("the test waits for it");
        });
        let file = open.recv().expect("the job opened it");
        let before = versions(&sim);
        owned(&mut sim, A, async move {
            file.read_at(0, &mut [0; 8]).await.expect("read");
            // The handle stays open: a close changes the file.
            std::mem::forget(file);
        });
        assert_eq!(versions(&sim), before);
    }

    /// A program that deletes its store on a manifest that it read wrong has
    /// lost its copy, also when it reads the manifest right afterwards.
    #[test]
    fn a_store_deleted_on_a_manifest_read_wrong_stays_lost() {
        let (mut sim, book) = a_manifest_read_wrong();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.delete("d/f").await.expect("delete");
            provider.sync_dir("d").await.expect("sync dir");
        });
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]), "before");
        read_on_a(&mut sim, "e/big", 0..1024, false);
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]), "after");
        assert!(is_rule(&book.check(&Fault::Wipe(ip(B)))));
    }

    /// The next boot reads the manifest again, however the last one ended.
    /// Damage that lands on those bytes later is a fault of its own.
    #[test]
    fn a_manifest_read_wrong_strikes_no_more_after_its_boot() {
        let ends: [fn(&SimWorld); 3] = [
            |sim| sim.simulate_exit_for_process(ip(A)),
            |sim| sim.simulate_crash_for_process(ip(A), true),
            |sim| sim.simulate_kill_keep_cache_for_process(ip(A)),
        ];
        for end in ends {
            let (sim, book) = a_manifest_read_wrong();
            end(&sim);
            let is_struck = |sim: &SimWorld| sim.inner.read().storage.state.is_struck(ip(A));
            assert!(!is_struck(&sim));
            for file in sim.inner.write().storage.state.files.values_mut() {
                file.image.mark_damaged(0..2);
            }
            assert!(!is_struck(&sim), "an ended strike never comes back");
            drop(book);
        }
    }

    #[test]
    fn a_give_up_ends_the_strikes_of_the_files_left_there() {
        for misread in [false, true] {
            let (mut sim, book) = if misread {
                a_manifest_read_wrong()
            } else {
                manifests_beside_stores()
            };
            assert!(misread || damage_manifest(&sim, A));
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]), "{misread}");
            owned(&mut sim, A, async {
                moonpool_buggify::record::give_up("e");
            });
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::new(), "{misread}");
        }
    }

    /// The cache keeps the new bytes, the disk does not hold them, and the
    /// sync says nothing: the code trusts a manifest that is not there.
    #[test]
    fn a_silent_failed_writeback_strikes_a_manifest_until_it_is_written_again() {
        for revert in [1.0, 0.0] {
            let (mut sim, book) = manifests_beside_stores();
            sim.set_storage_config(StorageConfiguration {
                writeback_error_probability: 1.0,
                writeback_error_revert_probability: revert,
                writeback_error_reporting: crate::storage::WritebackErrorReporting::Silent,
                ..StorageConfiguration::fast_local()
            });
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let file = provider.open("e/manifest", options).await.expect("open");
                file.write_at(0, &[9; 512]).await.expect("write");
                file.sync_all().await.expect("the sync says nothing");
            });
            sim.set_storage_config(StorageConfiguration {
                writeback_error_reporting: crate::storage::WritebackErrorReporting::Silent,
                ..StorageConfiguration::fast_local()
            });
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]), "{revert}");
            write_on(&mut sim, A, &[("e/manifest", Said::Nothing)], true);
            sim.refresh_shard_copies(None);
            assert_eq!(book.lost("s"), BTreeSet::new(), "{revert}");
        }
    }

    /// A random program writes, deletes, renames, truncates, claims and syncs
    /// files on three machines, in stores and beside them. The disks fail at
    /// random, scripted damage lands where the rule allows it, and machines
    /// crash when the rule allows that. A file of no store is struck only by
    /// a fault that is no crash, each fault that damages one there strikes it,
    /// and no strike takes a copy that the rule needs. Many seeds, in
    /// [`LANDING_PARTS`] tests so that each one is short; none is pinned.
    fn a_strike_costs_what_its_price_said(part: u64) {
        const FILES: [&str; 6] = ["m/a", "m/b", "d/a", "d/b", "e/a", "e/b"];
        let first = std::time::UNIX_EPOCH
            .elapsed()
            .expect("after 1970")
            .as_secs()
            * 1000;
        for seed in (first..first + LANDING_SEEDS).filter(|seed| seed % LANDING_PARTS == part) {
            let (mut sim, book) = random_world(seed);
            let draw = |below: usize| crate::sim_random_range(0..below);
            sim.refresh_shard_copies(None);
            let struck = |sim: &SimWorld| {
                let world = sim.inner.read();
                [A, B, C].map(|machine| world.storage.state.is_struck(ip(machine)))
            };
            let mut story = Vec::new();
            for step in 0..60 {
                let machine = [A, B, C][draw(3)];
                let (path, other) = (FILES[draw(6)], FILES[draw(6)]);
                let provider = sim.storage_provider(ip(machine));
                let action = draw(12);
                if (2..=5).contains(&action) && draw(2) == 0 {
                    // The program takes away what the file held, and maybe its
                    // last good copy with it, before any fault on the write.
                    let provider = provider.clone();
                    owned(&mut sim, machine, async move {
                        drop(provider.open(path, OpenOptions::create_write()).await);
                    });
                    sim.refresh_shard_copies(None);
                    story.push("  truncated".to_string());
                }
                let before = struck(&sim);
                let (damaged, beside) = damage_beside_stores(&sim);
                // A write with no record over a record takes it away before a
                // later fault of the same act.
                let takes = matches!(action, 4 | 5) && holds_record(&sim, ip(machine), path);
                let lost = book.lost("s");
                drop(sim.take_storage_fault_records());
                story.push(format!("{machine} {action} {path} {other}"));
                match action {
                    0 => {
                        let landed =
                            sim.corrupt_process_file_bytes_gated(ip(machine), path, 0..512);
                        story.push(format!("  damage: {landed:?}"));
                    }
                    1 if sim.admit_fault(&Fault::Reboot(ip(machine))).is_ok() => {
                        sim.simulate_crash_for_process(ip(machine), true);
                        sim.crash_landed_in_shards(ip(machine));
                        book.restarted(ip(machine));
                        story.push("  crash".to_string());
                    }
                    _ => owned(&mut sim, machine, random_act(provider, action, path, other)),
                }
                sim.refresh_shard_copies(None);
                let breaches = book.tick(Duration::from_millis(step + 1));
                let (damaged_now, beside_now) = damage_beside_stores(&sim);
                for at in damaged_now.difference(&damaged) {
                    let marked = |(file_id, sector): &(FileId, u64)| {
                        let world = sim.inner.read();
                        let file = &world.storage.state.files[file_id];
                        file.struck.contains(sector)
                            || file.misread.contains(sector)
                            || file.wrong_for_boots.contains(sector)
                    };
                    assert!(
                        action == 1
                            || !beside.contains(at)
                            || !beside_now.contains(at)
                            || marked(at),
                        "seed {seed}, step {step}: no mark at {at:?}\n{}",
                        story.join("\n")
                    );
                }
                let new = [A, B, C]
                    .into_iter()
                    .zip(struck(&sim).into_iter().zip(before))
                    .find_map(|(machine, (now, before))| (now && !before).then_some(ip(machine)));
                // A crash is no strike, whatever it does to the files.
                let landed =
                    action == 0 || (action != 1 && !sim.take_storage_fault_records().is_empty());
                assert!(
                    new.is_none_or(
                        |new| landed && (takes || lost.contains(&new) || breaches.is_empty())
                    ),
                    "seed {seed}, step {step}, a fault landed: {landed}: {breaches:?}\n{}",
                    story.join("\n")
                );
                // The rest of the program may take the last good copy of a
                // record itself: another rule judges that.
                if !breaches.is_empty() {
                    break;
                }
            }
        }
    }

    /// How many tests share the seeds of
    /// [`a_strike_costs_what_its_price_said`].
    const LANDING_PARTS: u64 = 4;

    #[test]
    fn a_strike_costs_what_its_price_said_and_only_a_fault_strikes_0() {
        a_strike_costs_what_its_price_said(0);
    }

    #[test]
    fn a_strike_costs_what_its_price_said_and_only_a_fault_strikes_1() {
        a_strike_costs_what_its_price_said(1);
    }

    #[test]
    fn a_strike_costs_what_its_price_said_and_only_a_fault_strikes_2() {
        a_strike_costs_what_its_price_said(2);
    }

    #[test]
    fn a_strike_costs_what_its_price_said_and_only_a_fault_strikes_3() {
        a_strike_costs_what_its_price_said(3);
    }

    /// Machines A, B and C with a copy of `s`, whose code repairs no damage,
    /// in `k/a` and `d/a`, and two files of no store. Then the disks fail at
    /// rates that `seed` draws.
    fn random_world(seed: u64) -> (SimWorld, ShardBook) {
        let (_, book) = world();
        let mut sim = SimWorld::new_with_seed(seed);
        sim.set_shard_book(Some(book.clone()));
        declare_no_repairs(&book);
        for machine in [A, B, C] {
            for path in ["k/a", "d/a", "m/a", "e/a"] {
                let record = matches!(path, "k/a" | "d/a").then_some(1);
                let provider = sim.storage_provider(ip(machine));
                owned(&mut sim, machine, async move {
                    for directory in ["d", "e", "k", "m"] {
                        provider.create_dir_all(directory).await.expect("mkdir");
                    }
                    write_step(&provider, path, record).await;
                    for directory in ["d", "e", "k", "m", "."] {
                        provider.sync_dir(directory).await.expect("sync dir");
                    }
                });
            }
        }
        let draw = |below: usize| crate::sim_random_range(0..below);
        let rare = |hit: usize| if hit == 0 { 0.2 } else { 0.0 };
        sim.set_storage_config(StorageConfiguration {
            read_corruption_probability: rare(draw(2)),
            write_corruption_probability: rare(draw(2)),
            misdirect_read_probability: rare(draw(2)),
            wrong_read_probability: rare(draw(2)),
            misdirect_write_probability: rare(draw(2)),
            phantom_write_probability: rare(draw(2)),
            writeback_error_probability: rare(draw(2)),
            writeback_error_revert_probability: 0.5,
            unsynced_dir_entry_loss_probability: if draw(2) == 0 { 0.5 } else { 0.0 },
            ..StorageConfiguration::fast_local()
        });
        (sim, book)
    }

    fn holds_record(sim: &SimWorld, machine: IpAddr, path: &str) -> bool {
        let world = sim.inner.read();
        let state = &world.storage.state;
        let file_id = state.path_to_file.get(&(machine, path.to_string()));
        file_id.is_some_and(|file_id| state.files[file_id].image.keys().runs().next().is_some())
    }

    /// Sectors of files of any machine.
    type Sectors = BTreeSet<(FileId, u64)>;

    /// The sectors of every file that are damaged or were read wrong, and the
    /// sectors with no key in the files of no store.
    fn damage_beside_stores(sim: &SimWorld) -> (Sectors, Sectors) {
        let world = sim.inner.read();
        let state = &world.storage.state;
        let size = SECTOR_SIZE as u64;
        let (mut damaged, mut beside) = (BTreeSet::new(), BTreeSet::new());
        for ((machine, path), file_id) in state.path_to_file.iter() {
            let file = &state.files[file_id];
            let store = file.given_up || state.is_all_in_store(*machine, path, *file_id, Keys::Now);
            for sector in 0..file.image.size().div_ceil(size) {
                if file.image.damage_marked(sector) || file.image.is_misread(sector) {
                    damaged.insert((*file_id, sector));
                }
                let bytes = sector * size..(sector + 1) * size;
                if !store && file.image.keys().overlapping(bytes).next().is_none() {
                    beside.insert((*file_id, sector));
                }
            }
        }
        (damaged, beside)
    }

    /// One act of the random program. The disk may refuse each of them: the
    /// program goes on.
    async fn random_act<P: StorageProvider>(
        provider: P,
        action: usize,
        path: &'static str,
        other: &'static str,
    ) {
        match action {
            2 | 3 => write_step(&provider, path, Some(1)).await,
            4 | 5 => write_step(&provider, path, None).await,
            6 => drop(provider.delete(path).await),
            7 => drop(provider.rename(path, other).await),
            8 => {
                if let Ok(file) = provider.open(path, OpenOptions::read_write()).await {
                    drop(file.read_at(0, &mut [0; 1024]).await);
                }
            }
            9 => {
                if provider.exists(path).await.is_ok_and(|there| there) {
                    moonpool_buggify::record::claim("s", path);
                }
            }
            10 => moonpool_buggify::record::give_up(super::directory_of(path)),
            _ => {
                let directory = super::directory_of(path);
                drop(provider.sync_dir(directory).await);
            }
        }
    }

    /// The worlds that the random test of landed faults runs.
    const LANDING_SEEDS: u64 = 25;

    /// Write the first two sectors of `path`, the first with a record of `s` or with no
    /// key, and sync them half of the time.
    async fn write_step<P: StorageProvider>(provider: &P, path: &'static str, record: Option<u64>) {
        let options = OpenOptions::read_write().create(true);
        let Ok(file) = provider.open(path, options).await else {
            return;
        };
        if let Some(id) = record {
            moonpool_buggify::record!("s", id, [(path, 0..512)]);
        }
        drop(file.write_at(0, &[7; 1024]).await);
        if crate::sim_random_range(0..2) == 0 {
            drop(file.sync_all().await);
        }
    }

    /// `s` on `machines`. On A: a store with one record of `s` and no shard
    /// (record 1 in `d/data`, which also holds 4 KiB no record names, so a
    /// read can be served from elsewhere), claimed for `s`; B and C hold
    /// record 1 too.
    /// Then A reads record 1 while every read is misdirected, and the
    /// disks are read back.
    fn misdirected_read_of_a_record(
        machines: [&str; 3],
        repairs: Option<bool>,
    ) -> (SimWorld, ShardBook) {
        let (mut sim, book) = world();
        book.declare(
            Some(ip(machines[0])),
            Duration::ZERO,
            Declaration {
                name: "s".to_string(),
                keep: None,
                sets: Some(vec![replicas(machines)]),
                epoch: None,
                site: "test",
                repairs,
            },
        );
        let provider = sim.storage_provider(ip(A));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            provider.create_dir_all("d").await.expect("mkdir");
            let data = provider
                .open("d/data", OpenOptions::create_write())
                .await
                .expect("open");
            moonpool_buggify::record!("", 1, [("d/data", 0..512)]);
            data.write_at(0, &[7; 512]).await.expect("write");
            data.write_at(512, &[9; 4096]).await.expect("write");
            data.sync_all().await.expect("sync");
            provider.sync_dir("d").await.expect("sync dir");
        }));
        sim.inner.write().storage.claim_file(ip(A), "s", "d/data");
        write_record(&mut sim, B, "d/f", Some(1), true);
        write_record(&mut sim, C, "d/f", Some(1), true);
        sim.refresh_shard_copies(None);
        assert!(!book.knows_damaged(ip(A), "s"), "A's copy reads");
        sim.set_storage_config(StorageConfiguration {
            misdirect_read_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        let provider = sim.storage_provider(ip(A));
        let read = crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let data = provider
                .open("d/data", OpenOptions::read_only())
                .await
                .expect("open");
            let mut bytes = vec![0; 512];
            data.read_at(0, &mut bytes).await.expect("read");
            bytes
        }));
        assert_ne!(read, vec![7; 512], "the read was served from elsewhere");
        sim.refresh_shard_copies(None);
        (sim, book)
    }

    /// A store that repairs nothing (paros's matchmaker store) refuses its
    /// copy for good once a record does not read, also when the read was
    /// only misdirected and the disk still holds the record. The engine
    /// counts that copy lost, so the next fault cannot take another copy
    /// the rule needs. (paros journal-sim, rot seed 632500980819880936: a
    /// misdirected read made spare matchmaker 9 refuse its store, the
    /// engine still counted its copy of the matchmaker pool, then wiped
    /// matchmaker 5 and left the pool one copy short with no spare.)
    #[test]
    fn a_misdirected_read_costs_a_store_that_repairs_nothing_its_copy() {
        let (sim, book) = misdirected_read_of_a_record([A, B, C], Some(false));
        assert!(book.knows_damaged(ip(A), "s"), "A refuses its copy");
        assert!(
            is_rule(&book.check(&Fault::Wipe(ip(B)))),
            "A's copy is lost: a wipe of B would leave C alone"
        );
        drop(sim);
    }

    /// A store that repairs damage may hold the record it misread as lost
    /// until it fetches it again (a journal node marks the slot faulty):
    /// the record counts damaged until the code writes its bytes again or
    /// its boot ends, and the rest of the copy stays whole. (paros journal-sim, top seed
    /// 15501136959284372633: node 3 read its learned slot 0 from the wrong
    /// offset, marked it faulty, and the engine read the disk clean.)
    #[test]
    fn a_misdirected_read_costs_a_store_that_repairs_its_record() {
        let (sim, book) = misdirected_read_of_a_record([A, B, C], None);
        assert!(!book.knows_damaged(ip(A), "s"), "the copy can heal");
        let damage = sim.record_damage(ip(A));
        assert!(
            damage.damaged.contains(&("s".to_string(), 1)),
            "record 1 counts damaged: {damage:?}"
        );
        assert!(
            damage.reads_wrong.is_empty(),
            "the next read shows its bytes right: {damage:?}"
        );
        drop(sim);
    }

    /// The disk held the right bytes all the time, so the next boot reads
    /// record 1 and never writes it: the mark ends with the boot that read
    /// wrong, however it ends. Rot on the same record is on the disk, and
    /// stays. (`sim-shards`, seed 7503248634334410596: node 4 restarted before
    /// it looked at what it had read, and its copy counted lost to the end.)
    #[test]
    fn a_misdirected_read_costs_nothing_after_its_boot() {
        let ends: [fn(&SimWorld); 3] = [
            |sim| sim.simulate_exit_for_process(ip(A)),
            |sim| sim.simulate_crash_for_process(ip(A), true),
            |sim| sim.simulate_kill_keep_cache_for_process(ip(A)),
        ];
        for (end, rot) in ends.iter().flat_map(|end| [(end, false), (end, true)]) {
            let (sim, _book) = misdirected_read_of_a_record([A, B, C], None);
            if rot {
                sim.corrupt_process_file_bytes(ip(A), "d/data", 100..101)
                    .expect("rot");
            }
            let hurt = |sim: &SimWorld| {
                let damaged = sim.record_damage(ip(A)).damaged;
                damaged.contains(&("s".to_string(), 1))
            };
            assert!(hurt(&sim), "the boot that read it holds record 1 lost");
            end(&sim);
            assert_eq!(hurt(&sim), rot);
        }
    }

    /// A write over the record ends the mark in the same boot.
    #[test]
    fn a_rewrite_ends_what_a_misdirected_read_cost() {
        let (mut sim, _book) = misdirected_read_of_a_record([A, B, C], None);
        sim.set_storage_config(StorageConfiguration::fast_local());
        assert_eq!(damaged_sectors_of(&sim, "d/data"), [0]);
        let provider = sim.storage_provider(ip(A));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            // In place: a truncation would end the mark by itself.
            let data = provider
                .open("d/data", OpenOptions::read_write())
                .await
                .expect("open");
            moonpool_buggify::record!("s", 1, [("d/data", 0..512)]);
            data.write_at(0, &[7; 512]).await.expect("write");
            data.sync_all().await.expect("sync");
        }));
        assert_eq!(damaged_sectors_of(&sim, "d/data"), [] as [u64; 0]);
        assert!(sim.record_damage(ip(A)).damaged.is_empty());
    }

    /// B and C hold record 1, and a crash cut it on A.
    fn cut_record() -> (SimWorld, ShardBook) {
        let (mut sim, book) = world();
        for owner in [B, C] {
            write_record(&mut sim, owner, "d/data", Some(1), true);
        }
        cut_record_on(&mut sim, A, 512);
        assert!(!says_damaged(&sim), "no boot wrote the record to its end");
        (sim, book)
    }

    /// A crash cuts record 1 on `owner`: the first `landed` bytes of its entry
    /// are on the disk, and nothing of its hint.
    fn cut_record_on(sim: &mut SimWorld, owner: &str, landed: usize) {
        let provider = sim.storage_provider(ip(owner));
        owned(sim, owner, async move {
            provider.create_dir_all("d").await.expect("mkdir");
            let create = OpenOptions::create_write;
            let hint = provider.open("d/hint", create()).await.expect("open");
            let data = provider.open("d/data", create()).await.expect("open");
            hint.write_at(0, &[0; 512]).await.expect("grow");
            data.write_at(0, &[0; 1024]).await.expect("grow");
            moonpool_buggify::record!("s", 1, [("d/hint", 0..512), ("d/data", 0..1024)]);
            data.write_at(0, &vec![7; landed]).await.expect("entry");
            hint.sync_all().await.expect("sync");
            data.sync_all().await.expect("sync");
            provider.sync_dir("d").await.expect("sync dir");
            provider.sync_dir(".").await.expect("sync dir");
        });
        sim.simulate_crash_for_process(ip(owner), true);
    }

    /// The next boot of A takes record 1 for a good one: it declares it again,
    /// keeps the entry (`kept` says so), and writes the hint.
    fn say_again(sim: &mut SimWorld, kept: bool) {
        say_again_on(sim, A, kept, Some(true));
    }

    /// [`say_again`] on `owner`. `sync` says whether it syncs the hint that it
    /// writes; with `None` it writes none.
    fn say_again_on(sim: &mut SimWorld, owner: &str, kept: bool, sync: Option<bool>) {
        use moonpool_buggify::record::Location;

        let provider = sim.storage_provider(ip(owner));
        owned(sim, owner, async move {
            let options = OpenOptions::read_write();
            let hint = provider.open("d/hint", options).await.expect("open");
            let entry = if kept {
                Location::kept("d/data", 0..1024)
            } else {
                Location::new("d/data", 0..1024)
            };
            moonpool_buggify::record!("s", 1, [Location::new("d/hint", 0..512), entry]);
            if let Some(sync) = sync {
                hint.write_at(0, &[7; 512]).await.expect("write");
                if sync {
                    hint.sync_all().await.expect("sync");
                }
            }
        });
    }

    /// The repair of record 1 on A: the code writes all of it again.
    fn repair_record(sim: &mut SimWorld) {
        let provider = sim.storage_provider(ip(A));
        owned(sim, A, async move {
            let options = OpenOptions::read_write;
            let hint = provider.open("d/hint", options()).await.expect("open");
            let data = provider.open("d/data", options()).await.expect("open");
            moonpool_buggify::record!("s", 1, [("d/hint", 0..512), ("d/data", 0..1024)]);
            data.write_at(0, &[7; 1024]).await.expect("write");
            hint.write_at(0, &[7; 512]).await.expect("write");
            data.sync_all().await.expect("sync");
            hint.sync_all().await.expect("sync");
        });
    }

    /// Whether the engine counts record 1 as damaged on A.
    fn says_damaged(sim: &SimWorld) -> bool {
        let damaged = sim.record_damage(ip(A)).damaged;
        damaged.contains(&("s".to_string(), 1))
    }

    /// A journal whose open met damage beside a cut batch keeps the batch and
    /// reports its entry as damaged. The engine must say the same: the entry
    /// has a hole that no write fills. (#842, paros `nightly replay rot
    /// 12170369379431486049`.)
    #[test]
    fn a_hole_in_an_entry_that_the_code_keeps_is_damage() {
        let (mut sim, _book) = cut_record();
        say_again(&mut sim, true);
        assert!(
            says_damaged(&sim),
            "the code holds it, and it does not read"
        );
        sim.refresh_shard_copies(None);
        let rot = Fault::Record(ip(B), "s".to_string(), 1);
        assert!(is_rule(&sim.admit_fault(&rot)), "C alone is too few");
        sim.simulate_crash_for_process(ip(A), true);
        assert!(says_damaged(&sim), "the next boot reads the same");

        repair_record(&mut sim);
        assert!(!says_damaged(&sim), "every byte is there");
        sim.refresh_shard_copies(None);
        assert!(sim.admit_fault(&rot).is_ok(), "A and C hold it");
    }

    /// The header of the entry names the record: a journal holds it, damaged,
    /// also when a crash takes the hint that it writes back. With the hint
    /// gone, damage in the entry leaves nothing that names the record, and
    /// the journal refuses to open.
    #[test]
    fn a_crash_before_the_hint_is_durable_leaves_the_hole() {
        for sync in [None, Some(false), Some(true)] {
            let (mut sim, _book) = cut_record();
            say_again_on(&mut sim, A, true, sync);
            assert!(says_damaged(&sim), "{sync:?}: said, so held");
            sim.simulate_crash_for_process(ip(A), true);
            assert!(says_damaged(&sim), "{sync:?}: the header names it");
            assert!(!sim.record_damage(ip(A)).costs_copy_of("s"), "{sync:?}");
            sim.corrupt_process_file_bytes(ip(A), "d/data", 0..1)
                .expect("rot");
            let whole = sim.record_damage(ip(A)).costs_copy_of("s");
            assert_eq!(whole, sync != Some(true), "{sync:?}");
        }
    }

    /// A crash before the hint is written costs more than the record when a
    /// fault struck the entry too. The price of the crash says so before.
    #[test]
    fn a_crash_beside_a_damaged_kept_entry_has_its_price() {
        let (mut sim, _book) = cut_record();
        sim.corrupt_process_file_bytes(ip(A), "d/data", 0..1)
            .expect("rot");
        say_again_on(&mut sim, A, true, None);
        assert!(!sim.record_damage(ip(A)).costs_copy_of("s"));
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        assert!(marks.dirty.contains("s"), "{marks:?}");
        sim.simulate_crash_for_process(ip(A), true);
        assert!(sim.record_damage(ip(A)).costs_copy_of("s"));
    }

    /// A crash cut the batch after its whole entry, and before its hint. The
    /// next open keeps the entry, so it is the copy of its record from then
    /// on, also when a crash takes the hint that the code writes.
    #[test]
    fn a_crash_takes_no_whole_entry_that_the_code_keeps() {
        for sync in [None, Some(false), Some(true)] {
            let (mut sim, _book) = world();
            cut_record_on(&mut sim, A, 1024);
            let copies = |sim: &SimWorld| sim.record_copies(ip(A)).len();
            assert_eq!(copies(&sim), 0, "no boot wrote the record to its end");
            say_again_on(&mut sim, A, true, sync);
            sim.simulate_crash_for_process(ip(A), true);
            assert!(!says_damaged(&sim), "{sync:?}");
            assert!(!sim.record_damage(ip(A)).costs_copy_of("s"), "{sync:?}");
            assert_eq!(copies(&sim), 1, "{sync:?}");
        }
    }

    /// A fault strikes the part of the entry that never landed. The record is
    /// damaged there already, and the journal reads the others, so the copy
    /// stays. Damage behind the entry is in no record, and costs the copy.
    #[test]
    fn damage_in_a_hole_costs_the_record_only() {
        for (at, whole) in [(600, false), (1100, true)] {
            let (mut sim, _book) = cut_record();
            say_again(&mut sim, true);
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let data = provider.open("d/data", options).await.expect("open");
                data.write_at(1024, &[0; 512]).await.expect("grow");
                data.sync_all().await.expect("sync");
            });
            sim.corrupt_process_file_bytes(ip(A), "d/data", at..at + 1)
                .expect("rot");
            assert!(says_damaged(&sim), "at {at}");
            assert_eq!(
                sim.record_damage(ip(A)).costs_copy_of("s"),
                whole,
                "at {at}"
            );
        }
    }

    /// The hint is the one bad location then: the journal rebuilds it from
    /// the header of the entry.
    #[test]
    fn damage_on_the_hint_beside_a_hole_costs_the_record_only() {
        let (mut sim, _book) = cut_record();
        say_again(&mut sim, true);
        sim.corrupt_process_file_bytes(ip(A), "d/hint", 0..1)
            .expect("rot");
        assert!(says_damaged(&sim));
        assert!(!sim.record_damage(ip(A)).costs_copy_of("s"));
    }

    /// The hole is gone once the code wrote the record again: later damage
    /// there is not the code's.
    #[test]
    fn a_repaired_hole_excuses_no_later_damage() {
        let (mut sim, book) = cut_record();
        say_again(&mut sim, true);
        sim.refresh_shard_copies(None);
        repair_record(&mut sim);
        sim.corrupt_process_file_bytes(ip(B), "d/data", 0..1)
            .expect("rot");
        sim.refresh_shard_copies(None);
        assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
        sim.corrupt_process_file_bytes(ip(A), "d/data", 0..1)
            .expect("rot");
        sim.refresh_shard_copies(None);
        assert_eq!(book.tick(Duration::from_millis(2)).len(), 1);
    }

    /// The guard of a machine that no declaration names keeps the whole disk:
    /// a hole there costs it, and the code said the hole.
    #[test]
    fn a_hole_on_a_guarded_machine_is_the_loss_of_the_code() {
        let (mut sim, book) = guarded_world();
        cut_record_on(&mut sim, D, 512);
        sim.refresh_shard_copies(None);
        assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
        say_again_on(&mut sim, D, true, Some(true));
        let marks = sim.inner.read().storage.state.copy_marks(ip(D));
        assert!(!marks.damaged.is_empty(), "the guard lost its copy");
        sim.refresh_shard_copies(None);
        assert_eq!(book.tick(Duration::from_millis(2)), Vec::new());
    }

    /// A store that does not say that it keeps the entry is still writing it.
    #[test]
    fn a_hole_in_an_entry_that_the_code_still_writes_is_no_damage() {
        let (mut sim, _book) = cut_record();
        say_again(&mut sim, false);
        assert!(!says_damaged(&sim));
    }

    /// No fault made the hole when the code says it: with no room left, the
    /// loss is the code's own, not a breach that nobody explains.
    #[test]
    fn a_hole_that_the_code_keeps_is_its_own_loss() {
        let (mut sim, book) = cut_record();
        sim.corrupt_process_file_bytes(ip(B), "d/data", 0..1)
            .expect("rot");
        sim.refresh_shard_copies(None);
        assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
        say_again(&mut sim, true);
        sim.refresh_shard_copies(None);
        assert!(says_damaged(&sim), "C alone holds record 1");
        assert_eq!(book.tick(Duration::from_millis(2)), Vec::new());
    }

    /// The sectors of `path` on A that hold a damage mark.
    fn damaged_sectors_of(sim: &SimWorld, path: &str) -> Vec<u64> {
        let world = sim.inner.read();
        let state = &world.storage.state;
        let files = state.files.values();
        files
            .filter(|file| file.owner_ip == ip(A) && file.path == path)
            .flat_map(|file| {
                let sectors = file.image.damaged_sectors();
                assert_eq!(file.image.has_damage(), !sectors.is_empty());
                sectors
            })
            .collect()
    }

    /// The mark of a store that repairs nothing stands for its refusal, so it
    /// outlives the boot.
    #[test]
    fn a_misdirected_read_costs_a_store_that_repairs_nothing_for_good() {
        let (sim, book) = misdirected_read_of_a_record([A, B, C], Some(false));
        sim.simulate_exit_for_process(ip(A));
        sim.refresh_shard_copies(None);
        assert!(book.knows_damaged(ip(A), "s"), "A refused its copy");
    }

    /// The same on a machine that no shard names: its store holds the
    /// record and reads it, so the disk shows the record damaged there too.
    /// (paros journal-sim, top seed 4985204371758359887: a node outside
    /// every declared set read three learned records from the wrong offset
    /// at its boot, and the engine read its disk clean.)
    #[test]
    fn a_misdirected_read_leaves_its_mark_on_a_machine_outside_every_shard() {
        let (sim, _book) = misdirected_read_of_a_record([B, C, D], None);
        let damage = sim.record_damage(ip(A));
        assert!(
            damage.damaged.contains(&("s".to_string(), 1)),
            "record 1 counts damaged: {damage:?}"
        );
        drop(sim);
    }

    /// A rotted record reads wrong, and only that one, until the code writes
    /// it again. Rot of the new copy names a later declaration.
    #[test]
    fn a_rotted_record_reads_wrong_until_it_is_written_again() {
        let (mut sim, _book) = world();
        write_record(&mut sim, A, "d/one", Some(1), true);
        write_record(&mut sim, A, "d/two", Some(2), true);
        assert!(
            sim.corrupt_process_file_bytes(ip(A), "d/two", 100..101)
                .is_ok()
        );
        let two = ("s".to_string(), 2);
        let first = sim.record_damage(ip(A));
        assert_eq!(first.damaged, BTreeSet::from([two.clone()]));
        assert!(first.reads_wrong.keys().eq([&two]));
        write_record(&mut sim, A, "d/two", Some(2), true);
        let damage = sim.record_damage(ip(A));
        assert!(damage.damaged.is_empty() && damage.reads_wrong.is_empty());
        assert!(
            sim.corrupt_process_file_bytes(ip(A), "d/two", 100..101)
                .is_ok()
        );
        let again = sim.record_damage(ip(A));
        assert!(again.reads_wrong[&two] > first.reads_wrong[&two]);
    }

    #[test]
    fn a_store_that_repairs_nothing_loses_its_copy_on_a_damaged_record() {
        let (mut sim, book) = world();
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: "s".to_string(),
                keep: None,
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "test",
                repairs: Some(false),
            },
        );
        // A's store names no shard and claims its copy of `s`: its record 1
        // has no shard and lives in `d/data` alone; `d/hint` holds no record.
        let provider = sim.storage_provider(ip(A));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            provider.create_dir_all("d").await.expect("mkdir");
            let hint = provider
                .open("d/hint", OpenOptions::create_write())
                .await
                .expect("open");
            let data = provider
                .open("d/data", OpenOptions::create_write())
                .await
                .expect("open");
            moonpool_buggify::record!("", 1, [("d/data", 0..512)]);
            hint.write_at(0, &[7; 512]).await.expect("write");
            data.write_at(0, &[7; 512]).await.expect("write");
            hint.sync_all().await.expect("sync");
            data.sync_all().await.expect("sync");
            provider.sync_dir("d").await.expect("sync dir");
        }));
        sim.inner.write().storage.claim_file(ip(A), "s", "d/hint");
        write_record(&mut sim, B, "d/f", Some(1), true);
        write_record(&mut sim, C, "d/f", Some(1), true);
        // Bytes no record names: the store reads around them and serves.
        sim.corrupt_process_file_bytes(ip(A), "d/hint", 0..512)
            .expect("corrupt");
        sim.refresh_shard_copies(None);
        assert!(!book.knows_damaged(ip(A), "s"), "bare bytes cost no copy");
        assert_eq!(
            book.check(&Fault::Wipe(ip(B)))
                .map_err(|refusal| refusal.to_string()),
            Ok(()),
            "A and C keep the majority"
        );
        // The record with no shard counts for the shard claimed in its
        // store: its damage loses A's copy, which B and C can afford.
        let rot = Hypothesis {
            damage: vec![("d/data".to_string(), 0..512)],
            ..Hypothesis::default()
        };
        let after = Hypothesis {
            damage: vec![
                ("d/hint".to_string(), 0..512),
                ("d/data".to_string(), 0..512),
            ],
            ..Hypothesis::default()
        };
        {
            let world = sim.inner.read();
            let state = &world.storage.state;
            let view = state.record_view(ip(A), &after);
            assert!(
                view.damaged.contains(&(std::sync::Arc::from("s"), 1)),
                "record 1 counts for `s`: {view:?}"
            );
            assert!(state.fault_allowed(ip(A), &rot, true), "B and C keep it");
            // A file a crash brings back damaged (a deleted one, its entry
            // lost) costs the shards of its keys, the record with no shard
            // for the shard claimed in its directory.
            let back = Hypothesis {
                lost_keyed: [("d".to_string(), [std::sync::Arc::from("")].into())].into(),
                ..Hypothesis::default()
            };
            let view = state.record_view(ip(A), &back);
            assert!(
                view.ruined.contains("s") && view.whole.contains("s"),
                "{view:?}"
            );
        }
        sim.corrupt_process_file_bytes(ip(A), "d/data", 0..512)
            .expect("corrupt");
        sim.refresh_shard_copies(None);
        assert!(book.knows_damaged(ip(A), "s"), "the record does not read");
        assert!(
            book.check(&Fault::Wipe(ip(B))).is_err(),
            "only C would be left"
        );
    }

    /// A failed writeback that reverts drops only the sectors the durable
    /// file holds whole: a write that grew the file keeps its bytes and its
    /// keys, damaged. On a store that repairs nothing that record does not
    /// read, so the copy is lost, and the engine prices it so. (Seed
    /// 11501893265489236739 of the paros journal: the price read the grown
    /// sector with its durable keys, none, as bare bytes that cost
    /// nothing, and the matchmaker's copy was lost with no fault judged.)
    #[test]
    fn a_reverted_writeback_prices_a_grown_record_as_damaged() {
        let (mut sim, book) = world();
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: "s".to_string(),
                keep: None,
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "test",
                repairs: Some(false),
            },
        );
        for owner in [A, B, C] {
            write_record(&mut sim, owner, "d/f", Some(1), true);
        }
        sim.refresh_shard_copies(None);
        assert!(
            sim.admit_fault(&Fault::Wipe(ip(C))).is_ok(),
            "A and B keep two"
        );
        sim.set_storage_config(StorageConfiguration {
            writeback_error_probability: 1.0,
            writeback_error_revert_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        let provider = sim.storage_provider(ip(A));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let file = provider
                .open("d/f", OpenOptions::read_write())
                .await
                .expect("open");
            moonpool_buggify::record!("s", 2, [("d/f", 512..1024)]);
            file.write_at(512, &[8; 512]).await.expect("write");
        }));
        sim.refresh_shard_copies(None);
        assert!(
            !book.knows_damaged(ip(A), "s"),
            "losing A's copy leaves B alone: the writeback is refused"
        );
    }

    /// A store that repairs nothing reads around wrong bytes that hold no
    /// record, but not around a sector it cannot read: what that sector
    /// held is unknown, and a journal refuses to open over an unreadable
    /// hint past its last batch (a batch it may have acknowledged could be
    /// there). So a latent sector error on bytes with no key costs the
    /// copy. (Seed 2519429805599243212 of the paros journal: a read error
    /// on a matchmaker's last hint block was priced free, and its store
    /// refused at the next open.)
    #[test]
    fn a_store_that_repairs_nothing_cannot_read_around_an_unreadable_sector() {
        let (mut sim, book) = world();
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: "s".to_string(),
                keep: None,
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "test",
                repairs: Some(false),
            },
        );
        for owner in [A, B, C] {
            write_record(&mut sim, owner, "d/f", Some(1), true);
        }
        // A file of A's store that holds no record: a journal's hints.
        let provider = sim.storage_provider(ip(A));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let hint = provider
                .open("d/hint", OpenOptions::create_write())
                .await
                .expect("open");
            hint.write_at(0, &[7; 512]).await.expect("write");
            hint.sync_all().await.expect("sync");
            provider.sync_dir("d").await.expect("sync dir");
        }));
        sim.refresh_shard_copies(None);
        assert!(
            sim.admit_fault(&Fault::Wipe(ip(C))).is_ok(),
            "A and B keep two"
        );
        let rot = Hypothesis::damage("d/hint", 0..512);
        let unreadable = Hypothesis {
            unreadable: vec![("d/hint".to_string(), 0..512)],
            ..Hypothesis::damage("d/hint", 0..512)
        };
        let world = sim.inner.read();
        let state = &world.storage.state;
        assert!(
            state.fault_allowed(ip(A), &rot, true),
            "wrong bytes with no key: the store reads around them"
        );
        assert!(
            !state.fault_allowed(ip(A), &unreadable, true),
            "a sector it cannot read costs A's copy, and B alone is too few"
        );
    }

    /// On A, a store of `s` that repairs nothing: a pair of files with one
    /// header record in both, record 1 durable in `d/data`, and zeros with
    /// no record in `d/hint`. An older pair, `d/old.data` and `d/old.hint`,
    /// holds a header alone.
    fn pairs() -> SimWorld {
        pairs_in(world())
    }

    /// [`pairs`], in a new [`world`].
    fn pairs_in((mut sim, book): (SimWorld, ShardBook)) -> SimWorld {
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: "s".to_string(),
                keep: None,
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "test",
                repairs: Some(false),
            },
        );
        for owner in [B, C] {
            write_record(&mut sim, owner, "d/data", Some(1), true);
        }
        write_pair(&mut sim, 10, ["d/old.data", "d/old.hint"]);
        write_pair(&mut sim, 11, ["d/data", "d/hint"]);
        write_in(&mut sim, "d/data", 1, 512, true);
        sim
    }

    /// [`pairs`], then A writes record 2 to `d/data` with no sync, and C is
    /// wiped.
    fn cut_store() -> SimWorld {
        let mut sim = pairs();
        write_in(&mut sim, "d/data", 2, 1024, false);
        sim.refresh_shard_copies(None);
        assert!(sim.admit_fault(&Fault::Wipe(ip(C))).is_ok(), "A and B stay");
        sim
    }

    /// The files beside a cut record on A.
    fn cut_files(sim: &SimWorld) -> Vec<String> {
        let world = sim.inner.read();
        let cut = world
            .storage
            .state
            .cut_files_of(ip(A), &Hypothesis::default());
        cut.iter().map(ToString::to_string).collect()
    }

    /// Create the two files of a pair on A, durable: one header record in
    /// block 0 of both, and a block of zeros with no record.
    fn write_pair(sim: &mut SimWorld, id: u64, paths: [&'static str; 2]) {
        let provider = sim.storage_provider(ip(A));
        owned(sim, A, async move {
            provider.create_dir_all("d").await.expect("mkdir");
            moonpool_buggify::record!("s", id, paths.map(|path| (path, 0..512)));
            for path in paths {
                let options = OpenOptions::create_write();
                let file = provider.open(path, options).await.expect("open");
                let mut bytes = [0; 1024];
                bytes[..512].fill(9);
                file.write_at(0, &bytes).await.expect("write");
                file.sync_all().await.expect("sync");
            }
            provider.sync_dir("d").await.expect("sync dir");
        });
    }

    /// Write record `id` in the sector at `at` of `path` on A.
    fn write_in(sim: &mut SimWorld, path: &'static str, id: u64, at: u64, sync: bool) {
        let provider = sim.storage_provider(ip(A));
        owned(sim, A, async move {
            let options = OpenOptions::read_write();
            let file = provider.open(path, options).await.expect("open");
            moonpool_buggify::record!("s", id, [(path, at..at + 512)]);
            file.write_at(at, &[7; 512]).await.expect("write");
            if sync {
                file.sync_all().await.expect("sync");
            }
        });
    }

    /// Whether the rule allows wrong bytes in the zeros of `path` on A.
    fn rot_allowed(sim: &SimWorld, path: &str) -> bool {
        let rot = Hypothesis::damage(path, 512..1024);
        let world = sim.inner.read();
        world.storage.state.fault_allowed(ip(A), &rot, true)
    }

    /// A crash cut the last write of a store that repairs nothing. Wrong
    /// bytes in the zeros where its hints would go then look like a second
    /// fault in a batch that was acknowledged, and a journal refuses to
    /// open. So they cost the copy, until the header of a new pair is
    /// durable: the open that writes it fences the torn batch. (#793, seed
    /// 563200878865253723 of the paros journal, level top.)
    #[test]
    fn damage_beside_a_write_a_crash_cut_costs_a_store_that_repairs_nothing() {
        let mut sim = cut_store();
        assert!(rot_allowed(&sim, "d/hint"), "no crash yet: the store runs");
        sim.simulate_crash_for_process(ip(A), true);
        assert!(!rot_allowed(&sim, "d/hint"), "beside the torn write");
        assert!(rot_allowed(&sim, "d/old.hint"), "no torn write there");

        write_in(&mut sim, "d/old.data", 9, 512, true);
        assert!(!rot_allowed(&sim, "d/hint"), "an older file fences nothing");
        write_pair(&mut sim, 12, ["d/new.data", "d/new.hint"]);
        assert!(rot_allowed(&sim, "d/hint"), "the new pair fences the batch");
    }

    /// A crash cuts an entry in a store that repairs nothing, and a fault
    /// strikes the empty hint beside it. The next open keeps the entry, as it
    /// can be one that the program acknowledged, and the store refuses its
    /// copy. That is the price of the fault, and no act of the code. (#843.)
    #[test]
    fn a_kept_entry_beside_a_damaged_hint_is_the_loss_of_the_fault() {
        use moonpool_buggify::record::Location;

        let (sim, book) = world();
        let mut sim = pairs_in((sim, book.clone()));
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let options = OpenOptions::read_write();
            let data = provider.open("d/data", options).await.expect("open");
            data.write_at(1024, &[0; 1024]).await.expect("grow");
            data.sync_all().await.expect("sync");
            moonpool_buggify::record!("s", 2, [("d/data", 1024..2048)]);
            data.write_at(1024, &[7; 512]).await.expect("write");
            data.sync_all().await.expect("sync");
        });
        sim.simulate_crash_for_process(ip(A), true);
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::new(), "a cut entry is no record");
        let placed = sim.corrupt_process_file_bytes_gated(ip(A), "d/hint", 512..513);
        assert!(placed.expect("the hint file"), "B and C stay");
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]), "the price");
        assert!(
            sim.admit_fault(&Fault::Wipe(ip(C))).is_err(),
            "B alone is too few"
        );
        owned(&mut sim, A, async {
            moonpool_buggify::record!("s", 2, [Location::kept("d/data", 1024..2048)]);
        });
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]), "the open keeps it");
        assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
    }

    /// A store that repairs nothing reads around wrong bytes in the zeros of
    /// one file of a pair: the other file says that no batch is there. With
    /// wrong bytes in both, they look like an acknowledged batch that lost
    /// its hint and its entry, and a journal refuses to open, with no crash
    /// before. So the second one costs the copy. Two files of two pairs say
    /// nothing of each other. (Seed 4216989407360133468 of the paros
    /// journal, level top.)
    #[test]
    fn damage_in_both_files_of_a_pair_costs_a_store_that_repairs_nothing() {
        for (first, second, allowed) in [
            ("d/old.hint", "d/old.data", false),
            ("d/old.data", "d/old.hint", false),
            ("d/old.hint", "d/old.hint", true),
            ("d/hint", "d/old.data", true),
        ] {
            let sim = cut_store();
            let placed = sim
                .corrupt_process_file_bytes_gated(ip(A), first, 600..601)
                .expect("a file of A");
            assert!(placed, "one file: the store reads around it");
            assert_eq!(rot_allowed(&sim, second), allowed, "{first}, {second}");
        }
    }

    /// Record 1 is written again in a later pair. A journal still reads the
    /// old entry in its open, and its hint is what is left when that entry
    /// is damaged: damage in both files costs the copy, damage in the old
    /// entry alone nothing.
    #[test]
    fn a_dead_entry_and_its_hint_cost_a_store_that_repairs_nothing() {
        let mut sim = pairs();
        write_pair(&mut sim, 12, ["d/new.data", "d/new.hint"]);
        write_in(&mut sim, "d/new.data", 1, 512, true);
        sim.refresh_shard_copies(None);
        assert!(sim.admit_fault(&Fault::Wipe(ip(C))).is_ok(), "A and B stay");
        let placed = sim
            .corrupt_process_file_bytes_gated(ip(A), "d/data", 512..513)
            .expect("the data file");
        assert!(placed, "the old entry: the hint and the new one are whole");
        assert!(!rot_allowed(&sim, "d/hint"), "the hint of the old entry");
        assert!(rot_allowed(&sim, "d/old.hint"), "another pair");
    }

    /// A writeback fails, and the process drops its cache (an open of the
    /// store reads from the device) while it runs: the same cut, with no
    /// crash and no end of a boot.
    #[test]
    fn a_write_the_device_took_back_is_cut_before_any_crash() {
        let mut sim = pairs();
        let failing = crate::StorageConfiguration {
            writeback_error_probability: 1.0,
            writeback_error_revert_probability: 0.0,
            ..crate::StorageConfiguration::fast_local()
        };
        sim.set_process_storage_config(ip(A), failing);
        write_in(&mut sim, "d/data", 2, 1024, false);
        sim.set_process_storage_config(ip(A), crate::StorageConfiguration::fast_local());
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let options = OpenOptions::read_write();
            let file = provider.open("d/data", options).await.expect("open");
            file.drop_cache().await.expect("drop the cache");
        });
        assert_eq!(cut_files(&sim), ["d/hint"], "beside record 2");
    }

    /// A commit dropped halfway closes its files with half a record written,
    /// over zeros made durable before it: the record is cut. With no damage
    /// beside it, a crash there costs the copy nothing: it takes back a
    /// write nobody was told of.
    #[test]
    fn a_dropped_commit_is_cut_and_a_crash_over_it_is_free() {
        for path in ["d/data", "d/hint"] {
            let mut sim = pairs();
            let provider = sim.storage_provider(ip(A));
            // The write covers half the record.
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let file = provider.open(path, options).await.expect("open");
                file.write_at(1024, &[0; 1024]).await.expect("grow");
                file.sync_all().await.expect("sync");
                moonpool_buggify::record!("s", 2, [(path, 1024..2048)]);
                file.write_at(1024, &[7; 512]).await.expect("write");
            });
            let beside = if path == "d/data" { "d/hint" } else { "d/data" };
            assert_eq!(cut_files(&sim), [beside], "the commit was dropped");
            sim.refresh_shard_copies(None);
            assert!(sim.admit_fault(&Fault::Wipe(ip(C))).is_ok(), "A and B stay");
            assert!(sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(), "{path}");
        }
    }

    /// A crash that tears the rewrite of a twin cuts nothing: the code reads
    /// the other copy.
    #[test]
    fn a_torn_twin_is_not_a_cut_record() {
        let mut sim = pairs();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            moonpool_buggify::record!("s", 11, [("d/data", 0..512), ("d/hint", 0..512)]);
            let options = OpenOptions::read_write();
            let file = provider.open("d/data", options).await.expect("open");
            file.write_at(0, &[8; 512]).await.expect("the first copy");
        });
        sim.simulate_crash_for_process(ip(A), true);
        assert!(cut_files(&sim).is_empty(), "{:?}", cut_files(&sim));
    }

    /// The disk refuses the write of a record: the process can open its
    /// store again and read what the batch left, before any crash.
    #[test]
    fn a_record_the_disk_refused_is_cut_before_any_crash() {
        let mut sim = pairs();
        let failing = crate::StorageConfiguration {
            write_eio_probability: 1.0,
            ..crate::StorageConfiguration::fast_local()
        };
        sim.set_process_storage_config(ip(A), failing);
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let options = OpenOptions::read_write();
            let file = provider.open("d/data", options).await.expect("open");
            moonpool_buggify::record!("s", 2, [("d/data", 1024..1536)]);
            assert!(file.write_at(1024, &[7; 512]).await.is_err(), "refused");
        });
        sim.set_process_storage_config(ip(A), crate::StorageConfiguration::fast_local());
        assert_eq!(cut_files(&sim), ["d/hint"], "beside record 2");
    }

    /// How far A writes a batch that holds no record (see [`batch`]).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Stop {
        /// The entries are written, with no sync.
        Entries,
        /// The entries are durable, and no hint is written.
        EntriesDurable,
        /// The hints are written too, with no sync.
        Hints,
        /// All of it is durable.
        Whole,
    }

    const STOPS: [Stop; 4] = [
        Stop::Entries,
        Stop::EntriesDurable,
        Stop::Hints,
        Stop::Whole,
    ];

    /// The entries and the hints of [`batch`].
    const BATCH: [(&str, Range<u64>); 2] = [("d/data", 1024..2048), ("d/hint", 512..1536)];

    /// A writes a batch of one unit and no record (the tombstones of a
    /// journal), the entries and then the hints ([`BATCH`]), and closes no
    /// file before the end of its boot. Returns once it is at `stop`. With
    /// `grown`, zeros are durable there first.
    fn batch(sim: &mut SimWorld, stop: Stop, grown: bool) {
        let provider = sim.storage_provider(ip(A));
        owned(sim, A, async move {
            let mut files = Vec::new();
            for (path, bytes) in BATCH {
                let options = OpenOptions::read_write();
                let file = provider.open(path, options).await.expect("open");
                if grown {
                    file.write_at(bytes.start, &[0; 1024]).await.expect("grow");
                    file.sync_all().await.expect("sync");
                }
                files.push((file, bytes.start));
            }
            moonpool_buggify::record::unit(|| BATCH);
            let (data, at) = &files[0];
            data.write_at(*at, &[7; 1024]).await.expect("entries");
            if stop != Stop::Entries {
                data.sync_all().await.expect("sync");
            }
            let (hint, at) = &files[1];
            if matches!(stop, Stop::Hints | Stop::Whole) {
                hint.write_at(*at, &[7; 1024]).await.expect("hints");
            }
            if stop == Stop::Whole {
                hint.sync_all().await.expect("sync");
            }
            std::mem::forget(files);
        });
        sim.refresh_shard_copies(None);
    }

    /// [`pairs`], with C wiped: A and B must stay.
    fn pairs_at_the_edge() -> SimWorld {
        let sim = pairs();
        sim.refresh_shard_copies(None);
        assert!(sim.admit_fault(&Fault::Wipe(ip(C))).is_ok(), "A and B stay");
        sim
    }

    /// Whether the rule allows wrong bytes at the start of the entries of
    /// [`batch`], and of its hints.
    fn batch_rot_allowed(sim: &SimWorld) -> [bool; 2] {
        let world = sim.inner.read();
        BATCH.map(|(path, bytes)| {
            let rot = Hypothesis::damage(path, bytes.start..bytes.start + 1);
            world.storage.state.fault_allowed(ip(A), &rot, true)
        })
    }

    /// The disk as it is, for [`exposed`].
    const NOW: (bool, bool) = (false, false);
    /// The boot ends and the page cache stays, for [`exposed`].
    const EXIT: (bool, bool) = (true, false);
    /// The machine crashes, for [`exposed`].
    const CRASH: (bool, bool) = (true, true);
    /// What torn entries of [`batch`] expose: the hints.
    const HINTS: [(&str, u64); 1] = [("d/hint", 512)];
    /// What torn hints of [`batch`] expose: the entries.
    const ENTRIES: [(&str, u64); 1] = [("d/data", 1024)];

    /// Each file of A that a unit exposes, with its first exposed byte, when
    /// the boot (ends, by a crash).
    fn exposed(sim: &SimWorld, (ends, crash): (bool, bool)) -> Vec<(&'static str, u64)> {
        let world = sim.inner.read();
        let files = world.storage.state.exposed_by_units(ip(A), ends, crash);
        let named = |path: &str| {
            BATCH
                .map(|(name, _)| name)
                .into_iter()
                .find(|at| *at == path)
        };
        files
            .iter()
            .map(|(path, within)| {
                let first = within.iter().map(|bytes| bytes.start).min();
                let path = named(path).expect("a file of the batch");
                (path, first.expect("some bytes"))
            })
            .collect()
    }

    fn units(sim: &SimWorld) -> usize {
        sim.inner.read().storage.state.units.len()
    }

    /// Whether each part of [`batch`] is torn: neither whole nor absent, by
    /// the bytes on the disk alone.
    fn batch_torn(sim: &SimWorld) -> [bool; 2] {
        BATCH.map(|(path, bytes)| {
            let disk = sim.process_file_durable_bytes(ip(A), path).expect("a file");
            let byte = |at| usize::try_from(at).expect("a small file");
            let there = &disk[byte(bytes.start).min(disk.len())..byte(bytes.end).min(disk.len())];
            let whole = there.len() == 1024 && there.iter().all(|byte| *byte == 7);
            !whole && there.iter().any(|byte| *byte != 0)
        })
    }

    /// A crash leaves a batch that holds no record in part, and no key says
    /// so. A journal refuses to open with damage in the one file and torn
    /// bytes of the batch in the other: `DoubleFault`. With a part that is
    /// whole or absent it reads on. (Issues #797 and #814.)
    fn a_torn_batch_has_a_price(grown: bool, garbage: f64) {
        let mut seen = BTreeSet::new();
        for stop in STOPS {
            for seed in 0..24 {
                let config = StorageConfiguration {
                    clean_crash_probability: 0.0,
                    correlated_rollback_probability: 0.0,
                    crash_lost_probability: 0.5,
                    length_survives_crash_probability: 0.5,
                    garbage_fill_probability: garbage,
                    ..StorageConfiguration::fast_local()
                };
                let (sim, book) = world();
                sim.set_process_storage_config(ip(A), config);
                let mut sim = pairs_in((sim, book));
                sim.refresh_shard_copies(None);
                assert!(sim.admit_fault(&Fault::Wipe(ip(C))).is_ok(), "A and B stay");
                crate::sim::rng::set_sim_seed(seed);
                batch(&mut sim, stop, grown);
                assert_eq!(batch_rot_allowed(&sim), [true; 2], "the store runs");
                sim.simulate_crash_for_process(ip(A), true);
                let torn = batch_torn(&sim);
                let case = format!("{stop:?}, grown {grown}, garbage {garbage}, seed {seed}");
                let beside_torn = [!torn[1], !torn[0]];
                assert_eq!(batch_rot_allowed(&sim), beside_torn, "{case}");
                seen.insert(torn);
            }
        }
        let all = [[false, false], [true, false], [false, true]];
        assert_eq!(seen, BTreeSet::from(all), "one part after the other");
    }

    #[test]
    fn a_torn_batch_with_no_record_has_a_price() {
        a_torn_batch_has_a_price(false, 0.0);
    }

    #[test]
    fn a_torn_batch_with_no_record_has_a_price_where_a_crash_leaves_garbage() {
        a_torn_batch_has_a_price(false, 1.0);
    }

    #[test]
    fn a_torn_batch_with_no_record_has_a_price_in_a_file_that_grew() {
        a_torn_batch_has_a_price(true, 0.0);
    }

    #[test]
    fn a_torn_batch_with_no_record_has_a_price_in_a_file_that_grew_with_garbage() {
        a_torn_batch_has_a_price(true, 1.0);
    }

    /// The price of a torn batch ends once the header of a new pair is
    /// durable, and then nothing follows the batch any more.
    #[test]
    fn a_new_pair_fences_a_torn_batch_with_no_record() {
        let mut sim = torn_batch();
        assert_eq!(batch_rot_allowed(&sim), [true, false]);
        write_in(&mut sim, "d/old.data", 9, 512, true);
        assert_eq!(batch_rot_allowed(&sim), [true, false], "an older file");
        write_pair(&mut sim, 12, ["d/new.data", "d/new.hint"]);
        assert_eq!(batch_rot_allowed(&sim), [true; 2], "the new pair");
        assert_eq!(units(&sim), 0);

        // The name is durable first, and the record then.
        let mut sim = torn_batch();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let options = OpenOptions::create_write();
            provider.open("d/new.data", options).await.expect("open");
            provider.sync_dir("d").await.expect("sync dir");
        });
        assert_eq!(exposed(&sim, NOW), HINTS, "no record there");
        write_in(&mut sim, "d/new.data", 12, 0, true);
        assert_eq!(units(&sim), 0, "the sync fences it");
    }

    /// [`pairs_at_the_edge`], where a crash tore the entries of a [`batch`].
    fn torn_batch() -> SimWorld {
        for seed in 0..64 {
            let mut sim = pairs_at_the_edge();
            crate::sim::rng::set_sim_seed(seed);
            sim.set_process_storage_config(
                ip(A),
                StorageConfiguration {
                    clean_crash_probability: 0.0,
                    ..StorageConfiguration::fast_local()
                },
            );
            batch(&mut sim, Stop::Entries, true);
            sim.simulate_crash_for_process(ip(A), true);
            sim.set_process_storage_config(ip(A), StorageConfiguration::fast_local());
            if batch_torn(&sim) == [true, false] {
                return sim;
            }
        }
        panic!("a crash tears one of two sectors");
    }

    /// Only damage from the start of the batch on costs: an open reads what
    /// is before it as whole batches. A file that a later boot makes under
    /// the name, a wipe and the delete of the store end the price.
    #[test]
    fn the_price_of_a_torn_batch_stays_on_its_bytes_and_files() {
        let sim = torn_batch();
        let hint = |bytes: Range<u64>| {
            let rot = Hypothesis::damage("d/hint", bytes);
            let world = sim.inner.read();
            world.storage.state.fault_allowed(ip(A), &rot, true)
        };
        assert!(!hint(1500..1501), "in the hints");
        assert_eq!(units(&sim), 1);
        sim.wipe_storage_for_process(ip(A));
        assert_eq!(units(&sim), 0, "a wipe");

        let mut sim = torn_batch();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            for path in ["d/data", "d/hint"] {
                provider.delete(path).await.expect("delete");
            }
            provider.sync_dir("d").await.expect("sync dir");
        });
        assert_eq!(units(&sim), 0, "the store is deleted");
    }

    /// What ends the price of a torn batch, and what does not: another batch
    /// on the same bytes that wrote nothing yet, and a delete that a crash can
    /// undo, end nothing.
    #[test]
    fn a_torn_batch_lasts_until_its_files_are_gone_for_good() {
        let mut sim = torn_batch();
        owned(&mut sim, A, async {
            moonpool_buggify::record::unit(|| BATCH);
        });
        assert_eq!(exposed(&sim, NOW), HINTS, "the same bytes again");

        let mut sim = torn_batch();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            for (path, _) in BATCH {
                provider.delete(path).await.expect("delete");
            }
        });
        write_in(&mut sim, "d/old.data", 9, 512, true);
        assert_eq!(units(&sim), 1, "a crash can bring the files back");
    }

    /// A crash took every byte of a batch: the next sync forgets it.
    #[test]
    fn a_batch_that_a_crash_took_whole_is_forgotten() {
        let (sim, book) = world();
        let zeros = StorageConfiguration {
            clean_crash_probability: 0.0,
            crash_lost_probability: 1.0,
            garbage_fill_probability: 0.0,
            ..StorageConfiguration::fast_local()
        };
        sim.set_process_storage_config(ip(A), zeros);
        let mut sim = pairs_in((sim, book));
        batch(&mut sim, Stop::Entries, false);
        sim.simulate_crash_for_process(ip(A), true);
        assert_eq!(exposed(&sim, NOW), []);
        write_in(&mut sim, "d/old.data", 9, 512, true);
        assert_eq!(units(&sim), 0);
    }

    /// Half of the entries are written when the boot ends with its page
    /// cache: that end leaves the batch torn, so it pays for the damage in
    /// the hints. Damage that a crash itself leaves in the hints is no second
    /// fault: the code writes them after the entries.
    #[test]
    fn an_end_that_leaves_a_batch_torn_pays_for_the_damage_beside_it() {
        let mut sim = pairs_at_the_edge();
        batch(&mut sim, Stop::Entries, true);
        let left = Hypothesis {
            crash: true,
            ..Hypothesis::damage("d/hint", 600..601)
        };
        let allowed = |sim: &SimWorld, fault| {
            let world = sim.inner.read();
            world.storage.state.fault_allowed(ip(A), fault, true)
        };
        assert!(allowed(&sim, &left), "the crash leaves it");

        for rotted in [false, true] {
            let mut sim = pairs_at_the_edge();
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let hint = provider
                    .open("d/hint", options.clone())
                    .await
                    .expect("open");
                hint.write_at(512, &[0; 1024]).await.expect("grow");
                hint.sync_all().await.expect("sync");
                let data = provider.open("d/data", options).await.expect("open");
                moonpool_buggify::record::unit(|| BATCH);
                data.write_at(1024, &[7; 512]).await.expect("one sector");
                std::mem::forget((hint, data));
            });
            if rotted {
                assert!(
                    sim.corrupt_process_file_bytes_gated(ip(A), "d/hint", 600..601)
                        .expect("the hints"),
                    "the store runs"
                );
            }
            assert_eq!(sim.exit_allowed(ip(A), false), !rotted, "rotted {rotted}");
        }
    }

    /// A pair of files that holds no record, only its headers and then a
    /// batch: a journal opens it with damage in one of the files, and refuses
    /// it with damage in both once it holds the batch.
    #[test]
    fn damage_in_both_files_of_a_unit_costs_also_when_no_part_is_torn() {
        for with_batch in [false, true] {
            let mut sim = pairs_at_the_edge();
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let paths = ["d/new.data", "d/new.hint"];
                let mut files = Vec::new();
                for path in paths {
                    let options = OpenOptions::create_write();
                    let file = provider.open(path, options).await.expect("open");
                    let mut bytes = [0; 1024];
                    bytes[..512].fill(9);
                    file.write_at(0, &bytes).await.expect("write");
                    file.sync_all().await.expect("sync");
                    files.push(file);
                }
                provider.sync_dir("d").await.expect("sync dir");
                if with_batch {
                    moonpool_buggify::record::unit(|| paths.map(|path| (path, 512..1024)));
                    files[0].write_at(512, &[7; 512]).await.expect("entries");
                    files[0].sync_all().await.expect("sync");
                }
                std::mem::forget(files);
            });
            sim.refresh_shard_copies(None);
            let at = if with_batch { 600 } else { 100 };
            let rot = |path: &str| {
                sim.corrupt_process_file_bytes_gated(ip(A), path, at..at + 1)
                    .expect("a file of the pair")
            };
            assert!(rot("d/new.hint"), "with a batch {with_batch}");
            assert_eq!(rot("d/new.data"), !with_batch, "with a batch {with_batch}");
        }
    }

    /// The code writes a part again that a crash left as garbage: once that
    /// is durable, the batch is whole and costs nothing.
    #[test]
    fn a_part_of_garbage_written_again_is_whole() {
        let mut written_again = 0;
        for seed in 0..24 {
            let mut sim = pairs();
            let config = StorageConfiguration {
                clean_crash_probability: 0.0,
                garbage_fill_probability: 1.0,
                ..StorageConfiguration::fast_local()
            };
            sim.set_process_storage_config(ip(A), config);
            crate::sim::rng::set_sim_seed(seed);
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let data = provider.open("d/data", options).await.expect("open");
                data.sync_all().await.expect("sync");
            });
            batch(&mut sim, Stop::Hints, true);
            sim.simulate_crash_for_process(ip(A), true);
            if exposed(&sim, NOW) != ENTRIES {
                continue;
            }
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let hint = provider.open("d/hint", options).await.expect("open");
                hint.write_at(512, &[7; 1024]).await.expect("hints");
                hint.sync_all().await.expect("sync");
            });
            assert_eq!(exposed(&sim, CRASH), [], "seed {seed}");
            assert_eq!(units(&sim), 0, "seed {seed}");
            written_again += 1;
        }
        assert!(written_again > 0);
    }

    /// A crash tore the entries of a batch. The next boot writes the hints
    /// again, and a second crash can tear them too: a store that repairs
    /// nothing refuses that. The second crash pays for it, so the copy is
    /// never lost for free (issue #908). When the code says that it read the
    /// entries whole, and keeps them, the tear costs nothing.
    #[test]
    fn a_second_crash_pays_for_the_hints_beside_torn_entries() {
        let mut lost = 0;
        for seed in 0..48 {
            for keeps in [false, true] {
                let mut sim = pairs();
                let config = StorageConfiguration {
                    clean_crash_probability: 0.0,
                    crash_lost_probability: 0.5,
                    ..StorageConfiguration::fast_local()
                };
                sim.set_process_storage_config(ip(A), config);
                crate::sim::rng::set_sim_seed(seed);
                batch(&mut sim, Stop::Entries, false);
                sim.simulate_crash_for_process(ip(A), true);
                if exposed(&sim, NOW) != HINTS {
                    continue;
                }
                let provider = sim.storage_provider(ip(A));
                owned(&mut sim, A, async move {
                    let options = OpenOptions::read_write();
                    let hint = provider.open("d/hint", options).await.expect("open");
                    if keeps {
                        let [(data, entries), hints] = BATCH;
                        moonpool_buggify::record::unit(|| {
                            let entries = moonpool_buggify::record::Location::kept(data, entries);
                            [entries, hints.into()]
                        });
                    }
                    hint.write_at(512, &[6; 1024]).await.expect("hints");
                    hint.sync_all().await.expect("sync");
                    hint.write_at(512, &[7; 1024]).await.expect("hints again");
                    std::mem::forget(hint);
                });
                sim.refresh_shard_copies(None);
                let case = format!("seed {seed}, keeps {keeps}");
                let marks = |sim: &SimWorld| sim.inner.read().storage.state.copy_marks(ip(A));
                assert!(marks(&sim).damaged.is_empty(), "{case}");
                assert!(sim.admit_fault(&Fault::Wipe(ip(C))).is_ok(), "A and B stay");
                let paid = sim.admit_fault(&Fault::Reboot(ip(A))).is_ok();
                assert_eq!(paid, keeps, "{case}: the price of the second crash");
                sim.simulate_crash_for_process(ip(A), true);
                let torn = !marks(&sim).damaged.is_empty();
                assert!(!(keeps && torn), "{case}: the entries are whole");
                lost += u32::from(torn);
            }
        }
        assert!(lost > 0, "some second crash loses the copy");
    }

    /// A crash tore the hints of a batch, and the next boot says the batch
    /// again with the entries that it keeps. The hints stay torn until the
    /// write that puts them back lands, so damage on the entries costs.
    #[test]
    fn hints_stay_torn_until_the_write_beside_kept_entries_lands() {
        let mut seen = 0;
        for seed in 0..24 {
            let config = StorageConfiguration {
                clean_crash_probability: 0.0,
                crash_lost_probability: 0.5,
                ..StorageConfiguration::fast_local()
            };
            let mut sim = pairs();
            sim.set_process_storage_config(ip(A), config);
            crate::sim::rng::set_sim_seed(seed);
            batch(&mut sim, Stop::Hints, true);
            sim.simulate_crash_for_process(ip(A), true);
            if exposed(&sim, NOW) != ENTRIES {
                continue;
            }
            for lands in [false, true] {
                let provider = sim.storage_provider(ip(A));
                owned(&mut sim, A, async move {
                    let options = OpenOptions::read_write();
                    let hint = provider.open("d/hint", options).await.expect("open");
                    let [(data, entries), hints] = BATCH;
                    moonpool_buggify::record::unit(|| {
                        let entries = moonpool_buggify::record::Location::kept(data, entries);
                        [entries, hints.into()]
                    });
                    if lands {
                        hint.write_at(512, &[7; 1024]).await.expect("hints");
                        hint.sync_all().await.expect("sync");
                    }
                });
                let left: &[(&str, u64)] = if lands { &[] } else { &ENTRIES };
                assert_eq!(exposed(&sim, NOW), left, "seed {seed}, lands {lands}");
            }
            seen += 1;
        }
        assert!(seen > 0, "some crash tears the hints");
    }

    /// The code cuts the hint file beside entries that a crash tore, as a
    /// journal does when it drops the batch. A crash takes the cut back or
    /// keeps it, and tears no byte: it costs nothing.
    #[test]
    fn a_cut_of_the_hints_beside_torn_entries_costs_no_crash() {
        let mut sim = torn_batch();
        assert_eq!(exposed(&sim, NOW), HINTS);
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let options = OpenOptions::read_write();
            let hint = provider.open("d/hint", options).await.expect("open");
            let mut cut = Box::pin(async move { hint.set_len(512).await });
            std::future::poll_fn(|context| {
                assert!(cut.as_mut().poll(context).is_pending(), "in flight");
                std::task::Poll::Ready(())
            })
            .await;
            std::mem::forget(cut);
        });
        sim.refresh_shard_copies(None);
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        assert!(
            marks.damaged.is_empty() && marks.dirty.is_empty(),
            "{marks:?}"
        );
        sim.simulate_crash_for_process(ip(A), true);
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        assert!(marks.damaged.is_empty(), "{marks:?}");
    }

    /// Every crash leaves a latent fault on each new sector that the engine
    /// allows, and takes back a length with no sync.
    fn latent_crash() -> StorageConfiguration {
        StorageConfiguration {
            clean_crash_probability: 0.0,
            correlated_rollback_probability: 0.0,
            crash_lost_probability: 0.0,
            crash_latent_fault_probability: 1.0,
            length_survives_crash_probability: 0.0,
            ..StorageConfiguration::fast_local()
        }
    }

    /// Whether the rule allows a latent fault on the new sectors of A, and then
    /// the shards that count their copy lost after a paid crash of A.
    fn crash_with_latent_faults(sim: &mut SimWorld) -> (bool, BTreeSet<String>) {
        sim.refresh_shard_copies(None);
        let allowed = {
            let world = sim.inner.read();
            let state = &world.storage.state;
            let fresh = state.fresh_sectors(ip(A));
            assert!(!fresh.is_empty(), "a write that is not durable");
            state.fresh_latent_allowed(ip(A), &latent_crash(), &fresh)
        };
        assert!(sim.admit_fault(&Fault::Reboot(ip(A))).is_ok());
        sim.simulate_crash_for_process(ip(A), true);
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        (allowed, marks.damaged.into_iter().collect())
    }

    /// A later boot writes the hints again beside entries that a crash tore.
    /// The next crash can leave a latent fault on these hints: a second fault
    /// in the batch, which costs the copy, so the rule refuses it. It is free
    /// when the code says that the entries are whole.
    #[test]
    fn a_latent_fault_on_new_hints_beside_torn_entries_costs() {
        use moonpool_buggify::record::{Location, unit};
        for keeps in [false, true] {
            let mut sim = torn_batch();
            sim.set_process_storage_config(ip(A), latent_crash());
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let hint = provider.open("d/hint", options).await.expect("open");
                if keeps {
                    let [(data, entries), hints] = BATCH;
                    unit(|| [Location::kept(data, entries), hints.into()]);
                }
                hint.write_at(512, &[7; 1024]).await.expect("hints");
                std::mem::forget(hint);
            });
            let after = crash_with_latent_faults(&mut sim);
            assert_eq!(after, (keeps, BTreeSet::new()));
        }
    }

    /// The latent fault costs a shard whose last record of the directory the
    /// code cut with no sync: the crash undoes the cut.
    #[test]
    fn a_latent_fault_beside_torn_entries_costs_the_records_that_a_crash_brings_back() {
        let mut seen = 0;
        for seed in 0..32 {
            let (mut sim, book) = world();
            for (owner, path, id) in [(A, "d/t", 1), (A, "e/t", 2), (B, "d/t", 1)] {
                let provider = sim.storage_provider(ip(owner));
                owned(&mut sim, owner, async move {
                    let directory = super::directory_of(path);
                    provider.create_dir_all(directory).await.expect("mkdir");
                    put_synced(&provider, path, Some(("t", id))).await;
                });
            }
            let mut sim = pairs_in((sim, book.clone()));
            book.declare(
                Some(ip(A)),
                Duration::ZERO,
                Declaration {
                    name: "t".to_string(),
                    keep: Some(Keep::Majority),
                    sets: Some(vec![replicas([A, B])]),
                    epoch: None,
                    site: "test:t",
                    repairs: Some(false),
                },
            );
            sim.refresh_shard_copies(None);
            crate::sim::rng::set_sim_seed(seed);
            let tears = StorageConfiguration {
                clean_crash_probability: 0.0,
                ..StorageConfiguration::fast_local()
            };
            sim.set_process_storage_config(ip(A), tears);
            batch(&mut sim, Stop::Entries, true);
            sim.simulate_crash_for_process(ip(A), true);
            if batch_torn(&sim) != [true, false] {
                continue;
            }
            seen += 1;
            sim.set_process_storage_config(ip(A), latent_crash());
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let old = provider.open("d/t", options.clone()).await.expect("open");
                old.set_len(0).await.expect("cut");
                let hint = provider.open("d/hint", options).await.expect("open");
                hint.write_at(512, &[7; 1024]).await.expect("hints");
                std::mem::forget((old, hint));
            });
            let after = crash_with_latent_faults(&mut sim);
            assert_eq!(after, (false, BTreeSet::new()), "seed {seed}");
        }
        assert!(seen > 0, "some crash tears the entries");
    }

    /// The end of a boot that can tear the batch pays for the damage that is
    /// there already in the other file, and a fault that lands while a crash
    /// is decided pays too. With no damage there, the crash is free: it
    /// takes back a write nobody was told of.
    #[test]
    fn a_crash_that_can_tear_a_batch_with_no_record_pays_for_the_damage_beside_it() {
        for stop in STOPS {
            for rotted in [None, Some("d/old.hint"), Some("d/hint"), Some("d/data")] {
                // Entries that a crash can tear need the hints, and hints
                // that it can tear need the entries.
                let costs = match rotted {
                    Some("d/hint") => stop == Stop::Entries,
                    Some("d/data") => stop == Stop::Hints,
                    _ => false,
                };
                for rot_first in [true, false] {
                    let mut sim = pairs_at_the_edge();
                    batch(&mut sim, stop, true);
                    let rot = |sim: &SimWorld| {
                        rotted.is_none_or(|path| {
                            let at = if path == "d/data" { 1024 } else { 600 };
                            sim.corrupt_process_file_bytes_gated(ip(A), path, at..at + 1)
                                .expect("a file of A")
                        })
                    };
                    let crash = |sim: &SimWorld| sim.admit_fault(&Fault::Reboot(ip(A))).is_ok();
                    let second = if rot_first {
                        assert!(rot(&sim), "the store runs: it reads around it");
                        crash(&sim)
                    } else {
                        assert!(crash(&sim), "no damage yet");
                        rot(&sim)
                    };
                    let case = format!("{stop:?}, {rotted:?}, rot first {rot_first}");
                    assert_eq!(second, !costs, "{case}");
                }
            }
        }
    }

    /// The next entry header of A's journal, and its free hint slots.
    const HEADER: (&str, Range<u64>) = ("d/data", 1024..1096);
    const SLOTS: (&str, Range<u64>) = ("d/hint", 512..1536);

    /// A grows a file with zeros, as a journal does before a batch, and
    /// syncs nothing: garbage at `zeros` costs beside damage at `beside`.
    /// The other file holds durable zeros up to 2048.
    fn growth(
        sim: &mut SimWorld,
        zeros: (&'static str, Range<u64>),
        beside: (&'static str, Range<u64>),
    ) {
        let provider = sim.storage_provider(ip(A));
        owned(sim, A, async move {
            let options = OpenOptions::read_write();
            let other = provider.open(beside.0, options.clone()).await;
            let other = other.expect("open");
            let held = vec![0; usize::try_from(2048 - beside.1.start).expect("small")];
            other.write_at(beside.1.start, &held).await.expect("zeros");
            other.sync_all().await.expect("sync");
            let file = provider.open(zeros.0, options).await.expect("open");
            let start = zeros.1.start;
            moonpool_buggify::record::grow(|| [zeros, beside]);
            file.write_at(start, &[0; 4096]).await.expect("grow");
            std::mem::forget((other, file));
        });
        sim.refresh_shard_copies(None);
    }

    /// The two growths of a journal: `(zeros, beside)`.
    fn growths() -> [[(&'static str, Range<u64>); 2]; 2] {
        [[("d/hint", 512..4608), HEADER], [HEADER, SLOTS]]
    }

    /// Whether the rule allows one wrong byte of A at `at` of `path`.
    fn byte_rot_allowed(sim: &SimWorld, path: &str, at: u64) -> bool {
        let world = sim.inner.read();
        let rot = Hypothesis::damage(path, at..at + 1);
        world.storage.state.fault_allowed(ip(A), &rot, true)
    }

    /// A crash cuts a growth. An open of a journal refuses garbage in the
    /// zeros beside damage where the next batch starts, because the two look
    /// like an acknowledged batch. It reads on when the zeros are there in
    /// part, and beside damage anywhere else. (Issue #835.)
    #[test]
    fn garbage_where_a_file_grew_has_a_price_beside_the_next_batch() {
        let mut seen = BTreeSet::new();
        for [zeros, beside] in growths() {
            for (fill, seed) in (0..24).flat_map(|seed| [(0.0, seed), (1.0, seed)]) {
                let config = StorageConfiguration {
                    clean_crash_probability: 0.0,
                    correlated_rollback_probability: 0.0,
                    crash_lost_probability: 0.5,
                    length_survives_crash_probability: 0.5,
                    garbage_fill_probability: fill,
                    ..StorageConfiguration::fast_local()
                };
                let (sim, book) = world();
                sim.set_process_storage_config(ip(A), config);
                let mut sim = pairs_in((sim, book));
                sim.refresh_shard_copies(None);
                assert!(sim.admit_fault(&Fault::Wipe(ip(C))).is_ok(), "A and B stay");
                crate::sim::rng::set_sim_seed(seed);
                growth(&mut sim, zeros.clone(), beside.clone());
                assert!(byte_rot_allowed(&sim, beside.0, beside.1.start), "it runs");
                sim.simulate_crash_for_process(ip(A), true);
                let disk = sim.process_file_durable_bytes(ip(A), zeros.0);
                let disk = disk.expect("a file");
                let garbage = (0u64..)
                    .zip(&disk)
                    .any(|(at, byte)| zeros.1.contains(&at) && *byte != 0);
                let case = format!("{zeros:?}, fill {fill}, seed {seed}");
                let [first, last, past] = [beside.1.start, beside.1.end - 1, beside.1.end]
                    .map(|at| byte_rot_allowed(&sim, beside.0, at));
                assert_eq!([first, last, past], [!garbage, !garbage, true], "{case}");
                seen.insert((zeros.0, garbage));
            }
        }
        assert_eq!(seen.len(), 4, "each growth with garbage and without");
    }

    /// A crash that can leave garbage where a file grew pays for the damage
    /// where the next batch starts, and that damage pays for a crash that is
    /// decided. An exit that keeps the cache leaves zeros.
    #[test]
    fn a_crash_that_can_cut_a_growth_pays_for_the_damage_beside_it() {
        for [zeros, beside] in growths() {
            for (at, costs) in [(beside.1.start, true), (beside.1.end, false)] {
                let rot = |sim: &SimWorld| {
                    sim.corrupt_process_file_bytes_gated(ip(A), beside.0, at..at + 1)
                        .expect("a file of A")
                };
                let case = format!("{zeros:?}, rot at {at}");
                let mut sim = pairs_at_the_edge();
                growth(&mut sim, zeros.clone(), beside.clone());
                assert!(rot(&sim), "{case}: the store runs");
                assert!(sim.exit_allowed(ip(A), false), "{case}");
                let crash = sim.admit_fault(&Fault::Reboot(ip(A)));
                assert_eq!(crash.is_err(), costs, "{case}");

                let mut sim = pairs_at_the_edge();
                growth(&mut sim, zeros.clone(), beside.clone());
                assert!(sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(), "{case}");
                assert_eq!(rot(&sim), !costs, "{case}: a crash is decided");
            }
        }
    }

    /// A writeback of the zeros fails, a later sync makes the new length
    /// durable, and the program drops its cache: the file shows its fill
    /// pattern where it grew, with no crash. A crash decided later changes
    /// nothing.
    #[test]
    fn a_growth_the_device_took_back_leaves_garbage_with_no_crash() {
        for (fill, garbage) in [(0.0, false), (1.0, true)] {
            let sound = StorageConfiguration {
                garbage_fill_probability: fill,
                ..StorageConfiguration::fast_local()
            };
            let failing = StorageConfiguration {
                writeback_error_probability: 1.0,
                writeback_error_revert_probability: 0.0,
                ..sound.clone()
            };
            let (sim, book) = world();
            sim.set_process_storage_config(ip(A), sound.clone());
            let mut sim = pairs_in((sim, book));
            sim.set_process_storage_config(ip(A), failing);
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let hint = provider.open("d/hint", options).await.expect("open");
                moonpool_buggify::record::grow(|| [("d/hint", 512..4608), HEADER]);
                hint.write_at(512, &[0; 4096]).await.expect("grow");
                hint.sync_all().await.expect_err("the writeback fails");
            });
            sim.set_process_storage_config(ip(A), sound);
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let hint = provider.open("d/hint", options).await.expect("open");
                hint.sync_all().await.expect("the length");
                hint.drop_cache().await.expect("drop the cache");
            });
            let disk = sim.process_file_durable_bytes(ip(A), "d/hint");
            let disk = disk.expect("a file");
            assert_eq!(disk[512..].iter().any(|byte| *byte != 0), garbage);
            let costs: &[_] = if garbage { &[("d/data", 1024)] } else { &[] };
            assert_eq!(exposed(&sim, NOW), costs, "fill {fill}");
        }
    }

    /// The end of a boot that keeps the page cache keeps each write: the
    /// batch is there as far as the program came, and no part is torn.
    #[test]
    fn a_kill_that_keeps_the_cache_tears_no_batch() {
        for stop in STOPS {
            for rotted in ["d/data", "d/hint"] {
                let mut sim = pairs_at_the_edge();
                batch(&mut sim, stop, true);
                let placed = sim
                    .corrupt_process_file_bytes_gated(ip(A), rotted, 1535..1536)
                    .expect("a file of the batch");
                assert!(placed, "{stop:?}, {rotted}: the store runs");
                assert!(sim.exit_allowed(ip(A), false), "{stop:?}, {rotted}");
            }
            let mut sim = pairs_at_the_edge();
            batch(&mut sim, stop, true);
            sim.simulate_exit_for_process(ip(A));
            assert_eq!(batch_rot_allowed(&sim), [true; 2], "{stop:?}");
        }
    }

    /// A writeback fails, and the program drops the cache that still held a
    /// part of the batch: torn with no crash, and the boot goes on. A crash
    /// decided later changes nothing.
    #[test]
    fn a_batch_the_device_took_back_in_part_is_torn_before_any_crash() {
        let mut sim = pairs();
        let failing = StorageConfiguration {
            writeback_error_probability: 1.0,
            writeback_error_revert_probability: 0.0,
            ..StorageConfiguration::fast_local()
        };
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let options = OpenOptions::read_write();
            let data = provider.open("d/data", options).await.expect("open");
            data.write_at(1024, &[0; 1024]).await.expect("grow");
            data.sync_all().await.expect("sync");
            moonpool_buggify::record::unit(|| BATCH);
            data.write_at(1024, &[7; 512]).await.expect("one sector");
            data.sync_all().await.expect("sync");
            std::mem::forget(data);
        });
        sim.set_process_storage_config(ip(A), failing);
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let options = OpenOptions::read_write();
            let data = provider.open("d/data", options).await.expect("open");
            data.write_at(1536, &[7; 512]).await.expect("the other one");
            data.sync_all().await.expect_err("the writeback fails");
            std::mem::forget(data);
        });
        // The failed sync paid for a crash of A, so the rule judges nothing
        // on it: read the price itself.
        assert_eq!(exposed(&sim, NOW), [], "the cache holds it");
        sim.set_process_storage_config(ip(A), StorageConfiguration::fast_local());
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let options = OpenOptions::read_write();
            let data = provider.open("d/data", options).await.expect("open");
            data.drop_cache().await.expect("drop the cache");
            std::mem::forget(data);
        });
        assert_eq!(exposed(&sim, NOW), HINTS, "one sector is gone");
    }

    /// The disk is full, and the program cuts the batch away again: nothing
    /// is left that a crash can tear, and the next batch in the files
    /// replaces the unit.
    #[test]
    fn a_batch_that_the_program_cuts_away_costs_nothing() {
        let mut sim = pairs_at_the_edge();
        batch(&mut sim, Stop::EntriesDurable, false);
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            for (path, bytes) in BATCH {
                let options = OpenOptions::read_write();
                let file = provider.open(path, options).await.expect("open");
                file.set_len(bytes.start).await.expect("cut");
                file.sync_all().await.expect("sync");
                std::mem::forget(file);
            }
        });
        let placed = sim
            .corrupt_process_file_bytes_gated(ip(A), "d/old.hint", 600..601)
            .expect("the older pair");
        assert!(placed);
        assert!(sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(), "no batch");
        assert_eq!(units(&sim), 1, "nobody said that it is over");
        let next =
            || moonpool_buggify::record::unit(|| [("d/data", 4096..4608), ("d/hint", 4096..4608)]);
        owned(&mut sim, A, async move { next() });
        assert_eq!(units(&sim), 1, "the next batch in the files ends it");
    }

    /// A batch that the code writes again on the same bytes is one unit, and
    /// one on other bytes does not end a batch that is there.
    #[test]
    fn a_batch_written_again_is_one_unit() {
        let mut sim = pairs();
        batch(&mut sim, Stop::Entries, true);
        batch(&mut sim, Stop::Entries, false);
        assert_eq!(units(&sim), 1, "the same bytes");
        let next =
            || moonpool_buggify::record::unit(|| [("d/data", 4096..4608), ("d/hint", 4096..4608)]);
        owned(&mut sim, A, async move { next() });
        assert_eq!(units(&sim), 2, "other bytes");
    }

    /// A boot leaves the entries of a batch in a file that ends inside their
    /// padding. The next boot reads them whole, says so, and writes the hints
    /// again. A crash that tears these hints tears no entry: the file is as
    /// short as it was when the code read it, and wrong bytes in the hints
    /// cost nothing.
    #[test]
    fn entries_kept_in_a_short_file_stay_whole_after_a_crash() {
        use moonpool_buggify::record::{Location, unit};
        let mut torn = 0;
        for seed in 0..24 {
            let mut sim = pairs_at_the_edge();
            crate::sim::rng::set_sim_seed(seed);
            batch(&mut sim, Stop::EntriesDurable, false);
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let data = provider.open("d/data", options).await.expect("open");
                data.set_len(1536).await.expect("cut the padding");
                data.sync_all().await.expect("sync");
                let options = OpenOptions::read_write();
                let hint = provider.open("d/hint", options).await.expect("open");
                hint.write_at(512, &[6; 1024]).await.expect("wrong hints");
                hint.sync_all().await.expect("sync");
            });
            assert_eq!(exposed(&sim, NOW), HINTS, "nobody read the entries");
            let config = StorageConfiguration {
                clean_crash_probability: 0.0,
                correlated_rollback_probability: 0.0,
                crash_lost_probability: 0.5,
                length_survives_crash_probability: 1.0,
                ..StorageConfiguration::fast_local()
            };
            sim.set_process_storage_config(ip(A), config);
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let hint = provider.open("d/hint", options).await.expect("open");
                unit(|| {
                    let [(data, entries), (hint, hints)] = BATCH;
                    [Location::kept(data, entries), Location::new(hint, hints)]
                });
                hint.write_at(512, &[7; 1024]).await.expect("hints");
                std::mem::forget(hint);
            });
            assert_eq!(exposed(&sim, NOW), [], "seed {seed}: the code read them");
            assert_eq!(exposed(&sim, CRASH), ENTRIES, "seed {seed}: torn hints");
            sim.refresh_shard_copies(None);
            assert!(sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(), "no copy");
            sim.simulate_crash_for_process(ip(A), true);
            let left = exposed(&sim, NOW);
            assert!(left.is_empty() || left == ENTRIES, "seed {seed}: {left:?}");
            torn += left.len();
            let marks = sim.inner.read().storage.state.copy_marks(ip(A));
            assert!(marks.damaged.is_empty(), "seed {seed}: the store opens");
        }
        assert!(torn > 0, "no crash tore the hints");
    }

    /// The code cuts the entries of a batch in the middle, with no sync, and
    /// a kill leaves the cache on the disk. The cut is durable then, as after
    /// a sync: the entries are torn.
    #[test]
    fn a_kill_that_keeps_a_cut_tears_the_batch() {
        for kills in [false, true] {
            let mut sim = pairs_at_the_edge();
            batch(&mut sim, Stop::Hints, false);
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let data = provider.open("d/data", options).await.expect("open");
                data.set_len(1536).await.expect("cut");
                if !kills {
                    data.sync_all().await.expect("sync");
                }
                std::mem::forget(data);
            });
            if kills {
                sim.simulate_kill_keep_cache_for_process(ip(A));
            } else {
                sim.simulate_exit_for_process(ip(A));
            }
            assert_eq!(exposed(&sim, NOW), HINTS, "{kills}");
        }
    }

    /// Why the code writes no more of a batch that it wrote in part.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum End {
        /// It still writes it.
        No,
        /// The disk refused the next write.
        Refused,
        /// The file closed.
        Closed,
        /// The boot ended, and the page cache stayed.
        Exit,
    }

    /// Half of the entries are written. While the code still writes them the
    /// part is not torn, because no open reads it. Once the code writes no
    /// more it is torn, and so is it for a fault that ends the boot.
    #[test]
    fn a_batch_written_in_part_is_torn_once_the_code_stops() {
        for end in [End::No, End::Refused, End::Closed, End::Exit] {
            let mut sim = pairs();
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let data = provider.open("d/data", options).await.expect("open");
                moonpool_buggify::record::unit(|| BATCH);
                data.write_at(1024, &[7; 512]).await.expect("one sector");
                if end != End::Closed {
                    std::mem::forget(data);
                }
            });
            if end == End::Refused {
                let failing = StorageConfiguration {
                    write_eio_probability: 1.0,
                    ..StorageConfiguration::fast_local()
                };
                sim.set_process_storage_config(ip(A), failing);
                let provider = sim.storage_provider(ip(A));
                owned(&mut sim, A, async move {
                    let options = OpenOptions::read_write();
                    let data = provider.open("d/data", options).await.expect("open");
                    let refused = data.write_at(1536, &[7; 512]).await;
                    assert!(refused.is_err(), "the disk refuses it");
                    std::mem::forget(data);
                });
            }
            if end == End::Exit {
                sim.simulate_exit_for_process(ip(A));
            }
            let now: &[(&str, u64)] = if end == End::No { &[] } else { &HINTS };
            assert_eq!(exposed(&sim, NOW), now, "{end:?}");
            assert_eq!(exposed(&sim, EXIT), HINTS, "{end:?}");
        }
    }

    /// A write still in flight when the machine crashes can land in part. A
    /// boot that ends with its cache leaves the write whole or absent, unless
    /// the disk moves only a part of it.
    #[test]
    fn a_batch_with_a_write_in_flight_can_be_torn_by_a_crash() {
        for short in [false, true] {
            let mut sim = pairs();
            batch(&mut sim, Stop::EntriesDurable, true);
            assert_eq!(exposed(&sim, CRASH), [], "no hint is on its way");
            let config = StorageConfiguration {
                short_transfer_probability: if short { 1.0 } else { 0.0 },
                ..StorageConfiguration::fast_local()
            };
            sim.set_process_storage_config(ip(A), config);
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let hint = provider.open("d/hint", options).await.expect("open");
                let mut write = Box::pin(async move { hint.write_at(512, &[7; 1024]).await });
                std::future::poll_fn(|context| {
                    assert!(write.as_mut().poll(context).is_pending(), "in flight");
                    std::task::Poll::Ready(())
                })
                .await;
                std::mem::forget(write);
            });
            assert_eq!(exposed(&sim, NOW), [], "the store runs");
            let exit: &[(&str, u64)] = if short { &ENTRIES } else { &[] };
            assert_eq!(exposed(&sim, EXIT), exit, "short {short}");
            assert_eq!(exposed(&sim, CRASH), ENTRIES, "torn hints");
        }
    }

    /// The price goes with the files and not with their names: another file
    /// that takes the name of the torn one holds no part of the batch, and
    /// what the code writes there makes nothing whole.
    #[test]
    fn a_new_file_under_the_name_of_a_torn_one_holds_no_part_of_the_batch() {
        for path in ["d/data", "d/hint"] {
            let mut sim = torn_batch();
            assert_eq!(exposed(&sim, NOW), HINTS);
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                provider.rename(path, "d/aside").await.expect("rename");
                let options = OpenOptions::create_write();
                let file = provider.open(path, options).await.expect("open");
                file.write_at(0, &[7; 2048]).await.expect("write");
            });
            assert_eq!(exposed(&sim, CRASH), [], "another file as {path}");
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                provider.rename("d/aside", path).await.expect("back");
            });
            assert_eq!(exposed(&sim, NOW), HINTS, "{path} is back");
        }
    }

    /// Both files of the batch are deleted and made again: the unit is over.
    #[test]
    fn a_store_made_again_forgets_a_torn_batch() {
        let mut sim = torn_batch();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            for (path, _) in BATCH {
                provider.delete(path).await.expect("delete");
                let options = OpenOptions::create_write();
                provider.open(path, options).await.expect("open");
            }
            provider.sync_dir("d").await.expect("sync dir");
        });
        assert_eq!(units(&sim), 0);
    }

    /// The same two faults in the other order: the crash that would cut the
    /// write pays for the damage that is there already.
    #[test]
    fn a_crash_that_cuts_a_write_pays_for_the_damage_beside_it() {
        for (rotted, allowed) in [("d/old.hint", true), ("d/hint", false)] {
            let sim = cut_store();
            let placed = sim
                .corrupt_process_file_bytes_gated(ip(A), rotted, 600..601)
                .expect("the hint file");
            assert!(placed, "the store runs: it reads around the damage");
            assert_eq!(
                sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(),
                allowed,
                "damage in {rotted}"
            );
        }
    }

    /// The end of a boot with no crash physics (a kill that keeps the page
    /// cache, which is what a refused crash becomes, a graceful reboot)
    /// abandons every declaration still being written, and damage on the
    /// bytes one already holds then costs the whole copy. The engine judges
    /// that end like any fault. (Seed 8322219399636098278 of the helix: a
    /// phantom write hit a batch still being written, a kill that keeps
    /// the cache ended the boot, and the copy was lost whole with no fault
    /// the engine judged.)
    #[test]
    fn the_end_of_a_boot_is_judged_for_the_records_it_abandons() {
        let (mut sim, _book) = world();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.create_dir_all("d").await.expect("mkdir");
            let file = provider
                .open("d/f", OpenOptions::create_write())
                .await
                .expect("open");
            // Two sectors declared, one written: the declaration waits for
            // the second.
            moonpool_buggify::record!("s", 1, [("d/f", 0..1024)]);
            file.write_at(0, &[7; 512]).await.expect("write");
            file.sync_all().await.expect("sync");
            provider.sync_dir("d").await.expect("sync dir");
        });
        // B and C hold records of `s` too: their copies are whole.
        write_record(&mut sim, B, "d/base", Some(3), true);
        write_record(&mut sim, C, "d/base", Some(3), true);
        sim.corrupt_process_file_bytes(ip(A), "d/f", 0..512)
            .expect("corrupt");
        let state =
            |sim: &SimWorld, count| sim.inner.read().storage.state.exit_allowed(ip(A), count);
        assert!(
            !sim.record_damage(ip(A)).costs_copy_of("s"),
            "while the boot runs, the record is damaged, not the copy"
        );
        assert!(state(&sim, false), "B and C are whole: A may lose its copy");
        write_record(&mut sim, B, "d/other", Some(2), true);
        sim.corrupt_process_file_bytes(ip(B), "d/other", 0..512)
            .expect("corrupt");
        assert!(
            !state(&sim, false),
            "B lost record 2: an end of A's boot would leave one copy of it"
        );
        sim.simulate_exit_for_process(ip(A));
        assert!(
            sim.record_damage(ip(A)).costs_copy_of("s"),
            "the end came: the copy is lost whole, as priced"
        );
    }

    /// Write record 1 of `s` again in place on A, from byte `from` of its
    /// sector on, and give back how many bytes the disk moved. The start of
    /// the write declares the record.
    fn write_again(sim: &mut SimWorld, from: usize, short_transfers: f64) -> usize {
        sim.set_process_storage_config(
            ip(A),
            StorageConfiguration {
                short_transfer_probability: short_transfers,
                ..StorageConfiguration::fast_local()
            },
        );
        let provider = sim.storage_provider(ip(A));
        let moved = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let result = std::sync::Arc::clone(&moved);
        owned(sim, A, async move {
            let file = provider
                .open("d/f", OpenOptions::read_write())
                .await
                .expect("open");
            if from == 0 {
                moonpool_buggify::record!("s", 1, [("d/f", 0..512)]);
            }
            let n = file.write_at(from as u64, &[9; 512][from..]).await;
            result.store(n.expect("write"), std::sync::atomic::Ordering::Relaxed);
        });
        moved.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Three whole copies of record 1 of `s`, one sector of `d/f` each,
    /// synced. Then A writes it again, and the disk moves the first bytes
    /// only. Gives back how many.
    fn half_a_record() -> (SimWorld, ShardBook, usize) {
        let (mut sim, book) = world();
        for machine in [A, B, C] {
            write_record(&mut sim, machine, "d/f", Some(1), true);
        }
        let moved = write_again(&mut sim, 0, 1.0);
        assert!(moved < 512, "the disk made the write short");
        (sim, book, moved)
    }

    /// What A's disk shows now.
    fn shown(sim: &SimWorld) -> super::RecordView {
        let inner = sim.inner.read();
        let state = &inner.storage.state;
        state.record_view(ip(A), &state.disk_now(ip(A)))
    }

    fn exit_ok(sim: &SimWorld) -> bool {
        sim.inner.read().storage.state.exit_allowed(ip(A), false)
    }

    /// The end of a boot between a short write and its rest leaves a record
    /// that does not read. The engine judges the end with that record, and
    /// the disk shows it afterwards. (Seed 5035008453455683835 of the
    /// `sim-shards` campaign.)
    #[test]
    fn the_end_of_a_boot_pays_for_a_record_a_short_write_left_half_written() {
        for keeps_cache in [false, true] {
            let (mut sim, _book, _) = half_a_record();
            assert!(shown(&sim).is_clean(), "the boot runs: it writes the rest");
            assert!(exit_ok(&sim), "B and C are whole");
            sim.corrupt_process_file_bytes(ip(B), "d/f", 0..512)
                .expect("corrupt");
            assert!(!exit_ok(&sim), "C would hold the one copy of record 1");
            if keeps_cache {
                sim.simulate_kill_keep_cache_for_process(ip(A));
            } else {
                sim.simulate_exit_for_process(ip(A));
            }
            let damage = shown(&sim);
            assert!(
                damage.damaged.contains(&("s".into(), 1)),
                "{keeps_cache}: {damage:?}"
            );
            assert!(
                damage.whole.is_empty() && !damage.machine,
                "one record, not the copy"
            );
            write_record(&mut sim, A, "d/f", Some(1), true);
            assert!(
                shown(&sim).is_clean(),
                "the next boot wrote the record again"
            );
        }
    }

    /// A half record that is synced stays after a crash, though the crash
    /// tears nothing: the engine must know before that a crash costs it.
    #[test]
    fn a_crash_pays_for_a_half_written_record_that_is_synced() {
        let (mut sim, _book, _) = half_a_record();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let file = provider
                .open("d/f", OpenOptions::read_write())
                .await
                .expect("open");
            file.sync_all().await.expect("sync");
        });
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        assert!(
            marks.records.get("s").is_some_and(|s| s.dirty.contains(&1)),
            "{marks:?}"
        );
        sim.simulate_crash_for_process(ip(A), true);
        assert!(shown(&sim).damaged.contains(&("s".into(), 1)));
    }

    /// A crash that takes a short write back leaves no half record: once the
    /// next boot wrote the damaged sector, nothing is left.
    #[test]
    fn a_crash_that_takes_a_short_write_back_ends_it() {
        let (sim, _book, _) = half_a_record();
        sim.simulate_crash_for_process(ip(A), true);
        let inner = sim.inner.read();
        let mut files = inner.storage.state.files.values();
        assert!(files.all(|file| file.short_writes.is_empty()));
    }

    /// The first bytes are durable, and the rest is only in the page cache,
    /// where a failed writeback stranded it. The next open drops the cache:
    /// the record is half written again.
    #[test]
    fn a_dropped_cache_brings_a_half_written_record_back() {
        let sync = |sim: &mut SimWorld, drop_cache: bool| {
            let provider = sim.storage_provider(ip(A));
            owned(sim, A, async move {
                let file = provider
                    .open("d/f", OpenOptions::read_write())
                    .await
                    .expect("open");
                if drop_cache {
                    file.drop_cache().await.expect("drop the cache");
                } else {
                    file.sync_all().await.expect("sync");
                }
            });
        };
        for rest_is_durable in [false, true] {
            let (mut sim, _book, moved) = half_a_record();
            sync(&mut sim, false);
            write_again(&mut sim, moved, 0.0);
            if rest_is_durable {
                sync(&mut sim, false);
            } else {
                let mut inner = sim.inner.write();
                for file in inner.storage.state.files.values_mut() {
                    file.image.fail_writeback(false, &|_| 1.0);
                }
            }
            sync(&mut sim, true);
            sim.simulate_exit_for_process(ip(A));
            assert_eq!(
                shown(&sim).damaged.contains(&("s".into(), 1)),
                !rest_is_durable
            );
        }
    }

    /// The rest came: the record is whole, and the end of the boot is free.
    #[test]
    fn a_short_write_that_the_program_finished_costs_nothing() {
        let (mut sim, _book, moved) = half_a_record();
        assert_eq!(write_again(&mut sim, moved, 0.0), 512 - moved, "the rest");
        sim.corrupt_process_file_bytes(ip(B), "d/f", 0..512)
            .expect("corrupt");
        assert!(exit_ok(&sim), "A holds a whole copy");
        sim.simulate_exit_for_process(ip(A));
        assert!(shown(&sim).is_clean());
    }

    /// Write records 1 and 2 of `s` in place on A with one write, as a
    /// journal does: after a short one, again from the start of the sector
    /// where the disk stopped. Then sync them. Gives back how many bytes the
    /// program wrote more than one time.
    fn write_in_blocks(sim: &mut SimWorld) -> usize {
        sim.set_process_storage_config(
            ip(A),
            StorageConfiguration {
                short_transfer_probability: 0.7,
                ..StorageConfiguration::fast_local()
            },
        );
        let provider = sim.storage_provider(ip(A));
        let twice = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let result = std::sync::Arc::clone(&twice);
        owned(sim, A, async move {
            let options = OpenOptions::read_write().create(true);
            let file = provider.open("d/two", options).await.expect("open");
            moonpool_buggify::record!("s", 1, [("d/two", 0..700)]);
            moonpool_buggify::record!("s", 2, [("d/two", 700..2048)]);
            let mut at = 0;
            while at < 2048 {
                let bytes = vec![9; 2048 - at];
                let stop = at + file.write_at(at as u64, &bytes).await.expect("write");
                at = stop / 512 * 512;
                result.fetch_add(stop - at, std::sync::atomic::Ordering::Relaxed);
            }
            file.sync_all().await.expect("sync");
            provider.sync_dir("d").await.expect("sync dir");
        });
        twice.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The program finishes a short write from an earlier byte, so it writes
    /// some bytes two times. Every record of the write is whole after it: a
    /// crash tears none, and later damage on one costs that record. (Seed
    /// 8861661472964538298 of the paros cell, level rot.)
    #[test]
    fn a_short_write_finished_from_an_earlier_byte_keeps_its_records() {
        let (mut sim, _book) = world();
        for machine in [A, B, C] {
            write_record(&mut sim, machine, "d/f", Some(3), true);
        }
        let mut twice = 0;
        for _ in 0..20 {
            twice += write_in_blocks(&mut sim);
            sim.simulate_crash_for_process(ip(A), true);
            assert!(shown(&sim).is_clean());
            for (at, id) in [(0, 1), (600, 1), (800, 2), (1100, 2), (2000, 2)] {
                let hit = Hypothesis::damage("d/two", at..at + 1);
                let view = sim.inner.read().storage.state.record_view(ip(A), &hit);
                assert_eq!(view.damaged, BTreeSet::from([("s".into(), id)]), "{at}");
                assert!(view.whole.is_empty(), "byte {at} has a record");
            }
        }
        assert!(twice > 0, "some bytes were written two times");
    }

    /// A write that does not go on with the short one takes its place: of a
    /// later boot, or one that ends somewhere else. The bytes hold the record
    /// no more.
    #[test]
    fn another_write_over_a_short_one_takes_its_record_away() {
        for (new_boot, len) in [(true, 512), (false, 300)] {
            let (mut sim, _book, moved) = half_a_record();
            if new_boot {
                sim.simulate_exit_for_process(ip(A));
            }
            sim.set_process_storage_config(ip(A), StorageConfiguration::fast_local());
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                let options = OpenOptions::read_write();
                let file = provider.open("d/f", options).await.expect("open");
                file.write_at(0, &vec![4; len]).await.expect("write");
            });
            let inner = sim.inner.read();
            let state = &inner.storage.state;
            let image = &state.files[&state.path_to_file[&(ip(A), "d/f".to_string())]].image;
            let left = image.keys().overlapping(0..len.min(moved) as u64).count();
            assert_eq!(left, 0, "a new boot: {new_boot}");
        }
    }

    /// Once the end of a boot is decided, the disk makes no write of it
    /// short, and the half record it had counts at once.
    #[test]
    fn a_boot_that_drains_gets_no_short_write() {
        let (mut sim, _book, _) = half_a_record();
        sim.decide_drain(ip(A));
        assert!(shown(&sim).damaged.contains(&("s".into(), 1)));
        assert_eq!(write_again(&mut sim, 0, 1.0), 512, "the write is whole");
        assert!(shown(&sim).is_clean());
        sim.simulate_exit_for_process(ip(A));
        assert!(write_again(&mut sim, 0, 1.0) < 512, "the next boot");
    }

    /// A fault that lands while a crash of its machine is decided is
    /// priced with that crash: the crash will abandon the declarations
    /// still being written, so damage on their bytes costs the whole copy.
    /// (Seed 6721095750019589181 of the helix: a phantom write landed
    /// between a crash's decision and its kill, priced as one record.)
    #[test]
    fn a_fault_before_a_decided_crash_lands_is_priced_with_it() {
        let (mut sim, _book) = world();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.create_dir_all("d").await.expect("mkdir");
            let file = provider
                .open("d/f", OpenOptions::create_write())
                .await
                .expect("open");
            moonpool_buggify::record!("s", 1, [("d/f", 0..1024)]);
            file.write_at(0, &[7; 512]).await.expect("write");
            file.sync_all().await.expect("sync");
            provider.sync_dir("d").await.expect("sync dir");
        });
        // B and C hold records of `s` too: their copies are whole.
        write_record(&mut sim, B, "d/base", Some(3), true);
        write_record(&mut sim, C, "d/base", Some(3), true);
        write_record(&mut sim, B, "d/other", Some(2), true);
        sim.corrupt_process_file_bytes(ip(B), "d/other", 0..512)
            .expect("corrupt");
        let damage = Hypothesis {
            damage: vec![("d/f".to_string(), 0..512)],
            ..Hypothesis::default()
        };
        let allowed = |sim: &SimWorld| {
            sim.inner
                .read()
                .storage
                .state
                .fault_allowed(ip(A), &damage, false)
        };
        assert!(allowed(&sim), "with no crash coming it damages record 1");
        sim.admit_fault(&Fault::Reboot(ip(A)))
            .expect("A's copy is clean: its crash is allowed");
        assert!(
            !allowed(&sim),
            "the crash will abandon record 1: its damage would cost A's copy, and B lost record 2"
        );
    }

    const D: &str = "10.0.1.4";

    /// [`world`] with a machine D that no declaration named: its group's
    /// guard holds it.
    fn guarded_world() -> (SimWorld, ShardBook) {
        let (sim, book) = world();
        book.add_group(
            "spares",
            &[ip(D)],
            &GroupConfig {
                faults: GroupFaults::Dynamic,
                only: None,
            },
        );
        (sim, book)
    }

    fn allowed(sim: &SimWorld, owner: &str, fault: &Hypothesis) -> bool {
        sim.inner
            .read()
            .storage
            .state
            .fault_allowed(ip(owner), fault, false)
    }

    /// The store of a machine no declaration named yet already keys its
    /// records with the shard that will name it. The guard must keep the
    /// whole disk, so damage there is not free. (Seed 3827999246300850949
    /// of paros's journal-sim at Rot: three free read corruptions, the last
    /// one on the second copy of a header, made a spare refuse its store.)
    #[test]
    fn a_guarded_machine_pays_for_a_record_of_a_shard_it_is_not_in() {
        let (mut sim, book) = guarded_world();
        write_record(&mut sim, D, "d/f", Some(1), true);
        let fault = Hypothesis::damage("d/f", 0..512);
        assert!(!allowed(&sim, D, &fault), "the guard keeps every copy");

        // Damage nobody judged turns the rule red.
        sim.refresh_shard_copies(None);
        assert!(
            book.tick(Duration::from_millis(1)).is_empty(),
            "a whole copy is no breach"
        );
        sim.corrupt_process_file_bytes(ip(D), "d/f", 0..512)
            .expect("corrupt");
        sim.refresh_shard_copies(None);
        assert_eq!(
            book.tick(Duration::from_millis(2)).len(),
            1,
            "a loss with no fault to explain it is a breach"
        );
    }

    /// A declares record 1 again while a write of its hint is on its way.
    /// The bytes stay those of the last declaration when the write lands, so
    /// a disk that loses the write costs record 1. B lost it before.
    #[test]
    fn a_lost_write_is_priced_with_the_keys_that_its_bytes_take_when_it_lands() {
        let (mut sim, _book) = world();
        for machine in [B, C] {
            write_record(&mut sim, machine, "d/hint", Some(1), true);
        }
        let honest = StorageConfiguration::fast_local();
        sim.set_storage_config(honest.clone());
        let provider = sim.storage_provider(ip(A));
        let world = sim.downgrade();
        owned(&mut sim, A, async move {
            provider.create_dir_all("d").await.expect("mkdir");
            let hint = provider.open("d/hint", OpenOptions::create_write());
            let hint = hint.await.expect("open");
            let data = provider.open("d/data", OpenOptions::create_write());
            let data = data.await.expect("open");
            let declare =
                || moonpool_buggify::record!("s", 1, [("d/hint", 0..512), ("d/data", 0..512)]);
            declare();
            for file in [&hint, &data] {
                file.write_at(0, &[7; 512]).await.expect("write");
                file.sync_all().await.expect("sync");
            }
            provider.sync_dir("d").await.expect("sync dir");
            let mut world = world.upgrade().expect("the world runs");
            world.refresh_shard_copies(None);
            let first = world.corrupt_process_file_bytes_gated(ip(B), "d/hint", 0..512);
            assert!(first.expect("the hint of B"), "one copy of three");
            declare();
            let mut late = Box::pin(hint.write_at(0, &[8; 512]));
            std::future::poll_fn(|context| {
                assert!(late.as_mut().poll(context).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            declare();
            world.set_storage_config(StorageConfiguration {
                phantom_write_probability: 1.0,
                ..honest
            });
            late.await.expect("write");
            hint.sync_all().await.expect("sync");
        });
        let held = sim.process_file_durable_bytes(ip(A), "d/hint");
        let held = held.expect("the hint of A");
        assert!(held == [8; 512], "a second lost copy of three");
    }

    /// A machine a declaration named holds no guard: a record of a shard
    /// that left the machine costs nothing there.
    #[test]
    fn a_named_machine_pays_nothing_for_a_record_of_another_shard() {
        let (mut sim, book) = guarded_world();
        write_record(&mut sim, D, "d/f", Some(1), true);
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: "t".to_string(),
                keep: Some(Keep::All),
                sets: Some(vec![replicas([D])]),
                epoch: None,
                site: "test:2",
                repairs: None,
            },
        );
        assert!(allowed(&sim, D, &Hypothesis::damage("d/f", 0..512)));
    }

    /// The hold does not cost the reboots: with nothing unsynced on the
    /// disk, a crash of a held machine loses nothing.
    #[test]
    fn a_clean_guarded_machine_still_takes_a_reboot() {
        let (mut sim, _book) = guarded_world();
        write_record(&mut sim, D, "d/f", Some(1), true);
        assert!(sim.admit_fault(&Fault::Reboot(ip(D))).is_ok());
    }

    /// What the code said of a file.
    #[derive(Clone, Copy)]
    enum Said {
        /// Nothing: no key and no claim.
        Nothing,
        /// It holds this record of `s`.
        Record(u64),
        /// It holds this record of `t`.
        OtherRecord(u64),
        /// It holds a record that names no shard.
        Nameless,
        /// It is claimed for `s`.
        Claim,
        /// It is claimed for `t`.
        OtherClaim,
        /// It is claimed for the family `fam`.
        Family,
    }

    /// A file of the test, and what the code said of it.
    type TestFile = (&'static str, Said);

    /// Declares the shard `name`, which must keep its one copy, on A;
    /// `repairs`: as `shard!(.., repairs = ..)` says.
    fn declare_on_a(book: &ShardBook, name: &str, repairs: Option<bool>) {
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: name.to_string(),
                keep: Some(Keep::All),
                sets: Some(vec![replicas([A])]),
                epoch: None,
                site: "test:3",
                repairs,
            },
        );
    }

    fn write_on_a(sim: &mut SimWorld, files: &'static [TestFile], named: bool) {
        write_on(sim, A, files, named);
    }

    /// The code of `owner` writes and syncs each file; it syncs their
    /// directories when `named`.
    fn write_on(sim: &mut SimWorld, owner: &'static str, files: &'static [TestFile], named: bool) {
        let provider = sim.storage_provider(ip(owner));
        owned(sim, owner, async move {
            for directory in ["d", "e"] {
                provider.create_dir_all(directory).await.expect("mkdir");
            }
            provider.sync_dir(".").await.expect("sync dir");
            write_files(&provider, files, named).await;
        });
    }

    /// Create the directories `dirs` on A, and write and sync each file. No
    /// directory is synced: a crash can take them all.
    fn write_in_new(sim: &mut SimWorld, dirs: &'static [&'static str], files: &'static [TestFile]) {
        let provider = sim.storage_provider(ip(A));
        owned(sim, A, async move {
            for directory in dirs {
                provider.create_dir_all(directory).await.expect("mkdir");
            }
            write_files(&provider, files, false).await;
        });
    }

    /// The code of A syncs the directories `dirs`.
    fn sync_dirs(sim: &mut SimWorld, dirs: &'static [&'static str]) {
        let provider = sim.storage_provider(ip(A));
        owned(sim, A, async move {
            for directory in dirs {
                provider.sync_dir(directory).await.expect("sync dir");
            }
        });
    }

    async fn write_files<P: StorageProvider>(provider: &P, files: &[TestFile], named: bool) {
        for (path, said) in files {
            let file = provider
                .open(path, OpenOptions::create_write())
                .await
                .expect("open");
            match said {
                Said::Nothing => {}
                Said::Record(id) => {
                    moonpool_buggify::record!("s", *id, [(*path, 0..512)]);
                }
                Said::Nameless => {
                    moonpool_buggify::record!("", 1, [(*path, 0..512)]);
                }
                Said::OtherRecord(id) => {
                    moonpool_buggify::record!("t", *id, [(*path, 0..512)]);
                }
                Said::Claim => moonpool_buggify::record::claim("s", path),
                Said::OtherClaim => moonpool_buggify::record::claim("t", path),
                Said::Family => moonpool_buggify::record::claim_family("fam", path),
            }
            file.write_at(0, &[7; 512]).await.expect("write");
            file.sync_all().await.expect("sync");
            if named {
                provider
                    .sync_dir(parent_directory(path))
                    .await
                    .expect("sync dir");
            }
        }
    }

    fn crash_a(sim: &mut SimWorld, book: &ShardBook) {
        crash(sim, book, A);
    }

    /// `owner` loses power, with every directory entry it did not sync.
    fn crash(sim: &mut SimWorld, book: &ShardBook, owner: &str) {
        sim.record_fault(&Fault::Reboot(ip(owner)));
        sim.simulate_crash_for_process(ip(owner), true);
        sim.crash_landed_in_shards(ip(owner));
        book.restarted(ip(owner));
        sim.refresh_shard_copies(None);
    }

    /// The shard `t`, which must keep its one copy, has a record on A in
    /// `t/f`. Then A loses the directory entries of the files `unsynced` in
    /// a crash, and keeps the files `durable`.
    fn lost_entries_on_a(
        unsynced: &'static [TestFile],
        durable: &'static [TestFile],
    ) -> (SimWorld, ShardBook) {
        let (mut sim, book) = world();
        sim.set_storage_config(StorageConfiguration {
            unsynced_dir_entry_loss_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.create_dir_all("t").await.expect("mkdir");
            provider.sync_dir(".").await.expect("sync dir");
            let other = provider
                .open("t/f", OpenOptions::create_write())
                .await
                .expect("open");
            moonpool_buggify::record!("t", 1, [("t/f", 0..512)]);
            other.write_at(0, &[5; 512]).await.expect("write");
            other.sync_all().await.expect("sync");
            provider.sync_dir("t").await.expect("sync dir");
        });
        write_on_a(&mut sim, durable, true);
        write_on_a(&mut sim, unsynced, false);
        declare_on_a(&book, "t", None);
        crash_a(&mut sim, &book);
        assert!(
            book.knows_damaged(ip(A), "s"),
            "the lost entry damages A's copy of `s`"
        );
        (sim, book)
    }

    /// A file that says nothing of the store it is for.
    const LATE: &[TestFile] = &[("d/late", Said::Nothing)];

    /// The code of A deletes `path` and, when `sync`, syncs its directory;
    /// then the book reads the disks.
    fn delete_on_a(sim: &mut SimWorld, path: &'static str, sync: bool) {
        let provider = sim.storage_provider(ip(A));
        owned(sim, A, async move {
            provider.delete(path).await.expect("delete");
            if sync {
                provider
                    .sync_dir(parent_directory(path))
                    .await
                    .expect("sync dir");
            }
        });
        sim.refresh_shard_copies(None);
    }

    /// `t` lost nothing, and no shard is below its rule without a fault.
    fn only_s_pays(book: &ShardBook) {
        assert!(!book.knows_damaged(ip(A), "t"), "`t` lost nothing");
        assert!(
            book.tick(Duration::from_millis(1)).is_empty(),
            "no shard goes below its rule with no fault to blame"
        );
        assert!(book.lost("s").contains(&ip(A)), "A lost its copy of `s`");
    }

    /// The code deletes a whole store that lost a directory entry in a
    /// crash. The price of the entry is the one of the crash at each step:
    /// it never costs `t`, though the directory holds no key any more. Once
    /// the directory is synced the entry is gone, and the copy of the
    /// store's own shard is still lost: it is empty, not damaged. A socket
    /// in the directory is no file of the store.
    #[test]
    fn a_deleted_store_takes_its_lost_entries_with_it() {
        for socket in [false, true] {
            let (mut sim, book) = lost_entries_on_a(LATE, &[("d/f", Said::Record(1))]);
            if socket {
                bind_on_a(&sim, "d/sock");
            }
            only_s_pays(&book);
            delete_on_a(&mut sim, "d/f", false);
            only_s_pays(&book);
            assert!(
                book.knows_damaged(ip(A), "s"),
                "a crash may undo the delete"
            );
            sync_dirs(&mut sim, &["d"]);
            sim.refresh_shard_copies(None);
            only_s_pays(&book);
            assert!(!book.knows_damaged(ip(A), "s"), "the store is gone");
        }
    }

    /// The copy counts as repaired where a crash took a name once a file is
    /// there again. The file of a socket brings nothing back, bound there or
    /// moved there.
    #[test]
    fn a_socket_at_a_lost_name_repairs_nothing() {
        for (put, repairs) in [("bind", false), ("rename", false), ("write", true)] {
            let (mut sim, book) = lost_entries_on_a(LATE, &[("d/f", Said::Record(1))]);
            match put {
                "bind" => bind_on_a(&sim, "d/late"),
                "rename" => {
                    bind_on_a(&sim, "d/sock");
                    let provider = sim.storage_provider(ip(A));
                    owned(&mut sim, A, async move {
                        let moved = provider.rename("d/sock", "d/late").await;
                        moved.expect("rename");
                    });
                }
                _ => write_on_a(&mut sim, LATE, true),
            }
            sim.refresh_shard_copies(None);
            assert_eq!(book.knows_damaged(ip(A), "s"), !repairs, "{put}");
            assert!(!book.knows_damaged(ip(A), "t"), "{put}");
        }
    }

    /// How the code of A puts a store in `d` again after it gave one up.
    #[derive(Debug, Clone, Copy)]
    enum Again {
        Claim,
        Family,
        Record,
        Rename,
        Wipe,
    }

    /// On A, a whole copy of `s` in `d`, and a store for the shard `t`, which
    /// no declaration names yet, in `u`: `u/index` synced, `u/data` not, and
    /// neither name. With `keyed`, the record of `t` spans both files, else
    /// it is in `u/data` alone. C is wiped, so `s` needs A.
    fn unfinished_build(keyed: bool) -> SimWorld {
        let (mut sim, _book) = world();
        for owner in [A, B, C] {
            write_record(&mut sim, owner, "d/f", Some(1), true);
        }
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.create_dir_all("u").await.expect("mkdir");
            provider.sync_dir(".").await.expect("sync dir");
            let mut locations = vec![("u/data", 0..512)];
            if keyed {
                locations.push(("u/index", 0..512));
            }
            moonpool_buggify::record!("t", 1, locations);
            for path in ["u/index", "u/data"] {
                let options = OpenOptions::create_write();
                let file = provider.open(path, options).await.expect("open");
                file.write_at(0, &[7; 512]).await.expect("write");
                if path == "u/index" {
                    file.sync_all().await.expect("sync");
                }
            }
        });
        sim.refresh_shard_copies(None);
        assert!(sim.admit_fault(&Fault::Wipe(ip(C))).is_ok(), "A and B stay");
        sim
    }

    /// Rot in `u/index` of [`unfinished_build`]: whether it landed.
    fn rot_the_index(sim: &SimWorld) -> bool {
        sim.corrupt_process_file_bytes_gated(ip(A), "u/index", 0..1)
            .expect("the index")
    }

    /// The crash of a build tears its records, and the rot that landed there
    /// before costs only the shard that the store is for: the torn records
    /// still say whose it is. (#801, seed 14602396058742187483 of
    /// `sim-shards`.)
    #[test]
    fn rot_in_a_build_that_a_crash_cut_costs_no_other_shard() {
        let sim = unfinished_build(true);
        assert!(rot_the_index(&sim), "no shard counts on the store of `t`");
        assert!(
            sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(),
            "`d` is whole"
        );
        sim.simulate_crash_for_process(ip(A), true);
        let world = sim.inner.read();
        let state = &world.storage.state;
        let view = state.record_view(ip(A), &state.disk_now(ip(A)));
        assert!(!view.machine, "{view:?}");
    }

    /// The same build with no record in the rotted file: when the crash
    /// keeps the name of that file and drops the other one's bytes, nothing
    /// says whose store it is, and the damage costs the whole machine. The
    /// crash pays for that, also while the names are not durable.
    #[test]
    fn a_crash_pays_for_rot_in_a_file_whose_new_name_stays() {
        let sim = unfinished_build(false);
        assert!(rot_the_index(&sim), "no shard counts on the store of `t`");
        assert!(sim.admit_fault(&Fault::Reboot(ip(A))).is_err());
    }

    /// The two in the other order: the crash is decided first, and the rot
    /// and the loss of the file's name pay for what it leaves.
    #[test]
    fn a_fault_under_a_decided_crash_pays_for_the_keys_the_crash_drops() {
        let sim = unfinished_build(false);
        let lost = Hypothesis {
            damage: vec![("u/index".to_string(), 0..u64::MAX)],
            lost: ["u/index".to_string()].into_iter().collect(),
            ..Hypothesis::default()
        };
        let allowed = |sim: &SimWorld| {
            let world = sim.inner.read();
            world.storage.state.fault_allowed(ip(A), &lost, true)
        };
        assert!(!allowed(&sim), "only a crash loses a name");
        assert!(
            sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(),
            "nothing is damaged"
        );
        assert!(!rot_the_index(&sim), "the crash drops the keys of `t`");
        assert!(!allowed(&sim));
    }

    /// A crash cuts the build of a store, and loses the name of a file with
    /// no record there. The code deletes the rest: the store is gone, and
    /// its lost file costs no shard of the machine.
    #[test]
    fn a_deleted_build_takes_the_name_that_a_crash_lost_with_it() {
        let mut sim = unfinished_build(true);
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.sync_dir("u").await.expect("sync dir");
            let options = OpenOptions::create_write();
            provider.open("u/lock", options).await.expect("open");
        });
        sim.set_storage_config(StorageConfiguration {
            unsynced_dir_entry_loss_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        sim.simulate_crash_for_process(ip(A), true);
        let costs_machine = |sim: &SimWorld| {
            let world = sim.inner.read();
            let state = &world.storage.state;
            state.record_view(ip(A), &state.disk_now(ip(A))).machine
        };
        let lost = sim.inner.read().storage.state.lost_entries.len();
        assert_eq!(lost, 1, "the crash lost the name of the lock");
        assert!(!costs_machine(&sim), "the build says whose file it was");
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            for path in ["u/index", "u/data"] {
                provider.delete(path).await.expect("delete");
            }
            provider.sync_dir("u").await.expect("sync dir");
        });
        assert!(!costs_machine(&sim), "the build is gone");
    }

    /// The same when the crash loses the name of a file that held a part of
    /// the record: the shard's copy is lost until the code deletes the part
    /// that is left.
    #[test]
    fn a_deleted_build_takes_the_record_that_a_crash_cut_with_it() {
        let (mut sim, _book) = world();
        for owner in [A, B, C] {
            write_record(&mut sim, owner, "d/f", Some(1), true);
        }
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.create_dir_all("u").await.expect("mkdir");
            provider.sync_dir(".").await.expect("sync dir");
            moonpool_buggify::record!("t", 1, [("u/index", 0..512), ("u/data", 0..512)]);
            for path in ["u/index", "u/data"] {
                let options = OpenOptions::create_write();
                let file = provider.open(path, options).await.expect("open");
                file.write_at(0, &[7; 512]).await.expect("write");
                if path == "u/index" {
                    file.sync_all().await.expect("sync");
                    provider.sync_dir("u").await.expect("sync dir");
                }
            }
        });
        sim.set_storage_config(StorageConfiguration {
            unsynced_dir_entry_loss_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        sim.simulate_crash_for_process(ip(A), true);
        let lost = |sim: &SimWorld| sim.inner.read().storage.state.lost_entries.len();
        assert_eq!(lost(&sim), 1, "the crash lost the name of the data");
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.delete("u/index").await.expect("delete");
            provider.sync_dir("u").await.expect("sync dir");
        });
        assert_eq!(lost(&sim), 0, "the store of `t` is gone");
    }

    /// The code gives up a damaged store and deletes its files; a crash cuts
    /// that after the damaged one. The rest shows no damage and still has a
    /// claimed file, and the copy stays lost: until the code puts a store
    /// there again. A give-up of another directory changes nothing.
    #[test]
    fn a_store_given_up_is_lost_while_a_part_of_it_is_left() {
        let ways = [
            Again::Claim,
            Again::Family,
            Again::Record,
            Again::Rename,
            Again::Wipe,
        ];
        for (directory, again) in ways.map(|way| ("./d", way)).into_iter().chain([
            ("d/", Again::Claim),
            ("e", Again::Claim),
            ("/", Again::Claim),
        ]) {
            let (mut sim, book) = world();
            write_on_a(
                &mut sim,
                &[("d/a", Said::Nothing), ("d/meta", Said::Claim)],
                true,
            );
            sim.corrupt_process_file_bytes(ip(A), "d/a", 0..512)
                .expect("corrupt");
            sim.refresh_shard_copies(None);
            assert!(book.lost("s").contains(&ip(A)), "the damage costs the copy");
            owned(&mut sim, A, async move {
                moonpool_buggify::record::give_up(directory);
            });
            delete_on_a(&mut sim, "d/a", true);
            crash_a(&mut sim, &book);
            assert_eq!(
                book.lost("s").contains(&ip(A)),
                directory.contains('d'),
                "a part of a store is a copy only while the code did not give {directory} up"
            );
            match again {
                Again::Claim => owned(&mut sim, A, async {
                    moonpool_buggify::record::claim("s", "d/meta");
                }),
                Again::Family => owned(&mut sim, A, async {
                    moonpool_buggify::record::claim_family("s", "d/meta");
                }),
                Again::Record => write_on_a(&mut sim, &[("d/b", Said::Record(2))], true),
                Again::Rename => {
                    // In the same directory it is a part of the old store.
                    let provider = sim.storage_provider(ip(A));
                    owned(&mut sim, A, async move {
                        provider.rename("d/meta", "d/m").await.expect("rename");
                        provider.rename("d/m", "d/meta").await.expect("rename");
                    });
                    write_on_a(&mut sim, &[("e/b", Said::Record(2))], true);
                    delete_on_a(&mut sim, "d/meta", true);
                    let provider = sim.storage_provider(ip(A));
                    owned(&mut sim, A, async move {
                        provider.rename("e/b", "d/b").await.expect("rename");
                    });
                }
                Again::Wipe => {
                    assert!(sim.admit_fault(&Fault::Wipe(ip(A))).is_ok());
                    sim.simulate_crash_for_process(ip(A), false);
                    sim.wipe_storage_for_process(ip(A));
                    book.crash_landed(ip(A));
                    book.restarted(ip(A));
                    let inner = sim.inner.read();
                    assert!(
                        inner.storage.state.given_up.is_empty(),
                        "a wipe forgets the give-up with the store"
                    );
                    continue;
                }
            }
            sim.refresh_shard_copies(None);
            assert!(
                !book.lost("s").contains(&ip(A)),
                "A holds a store again: {again:?}"
            );
        }
    }

    /// The code gives up a damaged store and deletes first the only file
    /// that names its shard. The damage in the rest costs no other store of
    /// the machine: the copy there is lost already. (Seed
    /// 5474375525945574333 of the cell simulation of paros, level rot.)
    #[test]
    fn damage_in_a_store_given_up_costs_no_other_store() {
        for (damaged, give_up) in [
            (&["d/b"][..], true),
            (&["d/b"], false),
            (&["d/a"], true),
            (&["d/a"], false),
            (&["d/one", "d/two"], true),
            (&["d/one", "d/two"], false),
        ] {
            let (mut sim, book) = world();
            write_on_a(
                &mut sim,
                &[
                    ("e/meta", Said::OtherClaim),
                    ("d/meta", Said::Claim),
                    ("d/b", Said::Nothing),
                    ("d/a", Said::Nameless),
                    ("d/one", Said::Nothing),
                    ("d/two", Said::Nothing),
                ],
                true,
            );
            let provider = sim.storage_provider(ip(A));
            owned(&mut sim, A, async move {
                moonpool_buggify::record!("", 2, [("d/one", 0..512), ("d/two", 0..512)]);
                for path in ["d/one", "d/two"] {
                    let options = OpenOptions::read_write();
                    let file = provider.open(path, options).await.expect("open");
                    file.write_at(0, &[3; 512]).await.expect("write");
                    file.sync_all().await.expect("sync");
                }
            });
            declare_on_a(&book, "t", None);
            for path in damaged {
                sim.corrupt_process_file_bytes(ip(A), path, 0..512)
                    .expect("corrupt");
            }
            sim.refresh_shard_copies(None);
            assert!(
                !book.knows_damaged(ip(A), "t"),
                "the claim says whose it is"
            );
            if give_up {
                owned(&mut sim, A, async {
                    moonpool_buggify::record::give_up("d");
                });
            }
            delete_on_a(&mut sim, "d/meta", true);
            sim.refresh_shard_copies(None);
            if give_up {
                assert!(book.lost("s").contains(&ip(A)), "{damaged:?}");
            }
            let costs = book.knows_damaged(ip(A), "t");
            assert_eq!(costs, !give_up, "{damaged:?}, given up {give_up}");
        }
    }

    /// The code starts a new store in the directory of the one it gave up.
    /// The damage that is left in the old files still costs no other store.
    /// Damage in a new file does, as before any claim: the engine must not
    /// place it for free and find it when the new store is there.
    #[test]
    fn a_new_store_in_a_directory_given_up_pays_for_its_own_files() {
        let (mut sim, book) = world();
        write_on_a(&mut sim, &[("e/meta", Said::OtherClaim)], true);
        write_on_a(
            &mut sim,
            &[("d/meta", Said::Claim), ("d/old", Said::Nothing)],
            true,
        );
        declare_on_a(&book, "t", None);
        owned(&mut sim, A, async {
            moonpool_buggify::record::give_up("d");
        });
        delete_on_a(&mut sim, "d/meta", true);
        write_on_a(&mut sim, &[("d/reserve", Said::Nothing)], true);
        sim.refresh_shard_copies(None);
        let free = |path: &str| {
            sim.corrupt_process_file_bytes_gated(ip(A), path, 0..512)
                .expect("a file of A")
        };
        assert!(free("d/old"), "the rest of the old store");
        assert!(!free("d/reserve"), "`t` has no room");
        write_on_a(&mut sim, &[("d/new", Said::Nameless)], true);
        sim.refresh_shard_copies(None);
        assert!(!book.knows_damaged(ip(A), "t"), "the damage is in `d/old`");
        assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
    }

    /// A crash cuts the deletion of a store, and the code opens a file of it
    /// again without a word: the file is in use, so damage in it has a price
    /// again. The damage that was there before stays free.
    #[test]
    fn a_file_of_a_store_given_up_that_the_code_opens_is_in_use() {
        const FILES: &[TestFile] = &[("d/bad", Said::Nothing), ("d/good", Said::Nothing)];
        let (mut sim, book) = world();
        write_on_a(&mut sim, &[("e/meta", Said::OtherClaim)], true);
        write_on_a(&mut sim, FILES, true);
        declare_on_a(&book, "t", None);
        owned(&mut sim, A, async {
            moonpool_buggify::record::give_up("d");
        });
        let free = |sim: &SimWorld, path: &str| {
            sim.corrupt_process_file_bytes_gated(ip(A), path, 0..256)
                .expect("a file of A")
        };
        assert!(free(&sim, "d/bad"), "the rest of the old store");
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            for path in ["d/bad", "d/good"] {
                let options = OpenOptions::read_only();
                drop(provider.open(path, options).await.expect("open"));
            }
        });
        assert!(!free(&sim, "d/good"), "`t` has no room");
        sim.refresh_shard_copies(None);
        assert!(!book.knows_damaged(ip(A), "t"), "the damage in `d/bad`");
        assert_eq!(book.tick(Duration::from_millis(1)), Vec::new());
    }

    /// The same for a file of the store whose name a crash takes: `t`, which
    /// has no room, does not stand in the way of the loss, and loses nothing
    /// with it. The file holds no record, or one that names no shard.
    #[test]
    fn a_file_lost_from_a_store_given_up_costs_no_other_store() {
        const BARE: &[TestFile] = &[("d/f", Said::Nothing)];
        const NAMELESS: &[TestFile] = &[("d/f", Said::Nameless)];
        for (file, repairs, give_up) in [
            (BARE, None, true),
            (BARE, None, false),
            (NAMELESS, Some(false), true),
            (NAMELESS, Some(false), false),
        ] {
            let (mut sim, book) = losing_names(1.0);
            write_on_a(&mut sim, &[("e/meta", Said::OtherClaim)], true);
            write_on_a(&mut sim, file, false);
            declare_on_a(&book, "t", repairs);
            if give_up {
                owned(&mut sim, A, async {
                    moonpool_buggify::record::give_up("d");
                });
            }
            crash_judged(&mut sim);
            let name = (ip(A), "d/f".to_string());
            let kept = sim
                .inner
                .read()
                .storage
                .state
                .path_to_file
                .contains_key(&name);
            assert_eq!(kept, !give_up);
            assert!(!book.knows_damaged(ip(A), "t"), "given up {give_up}");
        }
    }

    /// The crash comes first: it takes the name of a file that says nothing
    /// about its store, or the whole directory, and every copy on the machine
    /// pays for it. Then the code gives the store up, so the loss costs `t`
    /// nothing any more. A directory in there may be another store, and a file
    /// in another directory is one: these still cost `t`. A file that named
    /// `s` costs `s` as before. (Seeds 5901192322362000314 and
    /// 7591153863178140672 of `sim-shards`.)
    #[test]
    fn a_give_up_ends_the_cost_of_a_name_lost_before_it() {
        const FILE: &[TestFile] = &[("d/f", Said::Nothing)];
        const NEW: &[TestFile] = &[("new/f", Said::Nothing)];
        const NESTED: &[TestFile] = &[("new/f", Said::Nothing), ("new/x/f", Said::Nothing)];
        /// The directories and the files of the store, the directory that
        /// the code gives up, and the shards that pay in the end.
        type Case = (
            &'static [&'static str],
            &'static [TestFile],
            Option<&'static str>,
            &'static [&'static str],
        );
        let cases: &[Case] = &[
            (&[], FILE, Some("d"), &[]),
            (&[], &[("d/f", Said::Nameless)], Some("d"), &[]),
            (&[], FILE, None, &["t"]),
            (&[], FILE, Some("e"), &["t"]),
            (&["new"], NEW, Some("new"), &[]),
            (&["new"], &[("new/f", Said::Nameless)], Some("new"), &[]),
            (&["new"], NEW, None, &["t"]),
            (&["new"], NEW, Some(""), &["t"]),
            (&["new", "new/x"], NESTED, Some("new"), &["t"]),
            (&[], &[("d/f", Said::Claim)], Some("d"), &["s"]),
            (&[], &[("d/f", Said::Record(1))], Some("d"), &["s"]),
        ];
        for (number, (dirs, files, give_up, pays)) in cases.iter().enumerate() {
            let (mut sim, book) = losing_names(1.0);
            write_on_a(&mut sim, &[("e/meta", Said::OtherClaim)], true);
            write_in_new(&mut sim, dirs, files);
            crash_judged(&mut sim);
            declare_on_a(&book, "t", None);
            if let Some(directory) = *give_up {
                owned(&mut sim, A, async move {
                    moonpool_buggify::record::give_up(directory);
                });
            }
            sim.refresh_shard_copies(None);
            let costs = book.knows_damaged(ip(A), "t");
            assert_eq!(costs, pays.contains(&"t"), "case {number}: `t`");
            let world = sim.inner.read();
            let lost = &world.storage.state.lost_entries;
            assert_eq!(lost.is_empty(), pays.is_empty(), "case {number}: {lost:?}");
        }
    }

    /// A store at the root of the disk can be given up as any other.
    #[test]
    fn a_store_at_the_root_can_be_given_up() {
        let (mut sim, book) = world();
        write_on_a(&mut sim, &[("/meta", Said::Claim)], true);
        sim.refresh_shard_copies(None);
        assert!(!book.lost("s").contains(&ip(A)));
        owned(&mut sim, A, async {
            moonpool_buggify::record::give_up("/");
        });
        sim.refresh_shard_copies(None);
        assert!(book.lost("s").contains(&ip(A)));
    }

    /// A file with no key that stays in the directory does not move the
    /// price of the lost entry to the other shards of the machine.
    #[test]
    fn a_lost_entry_costs_only_its_store_while_a_lock_file_stays() {
        let (mut sim, book) =
            lost_entries_on_a(LATE, &[("d/f", Said::Record(1)), ("d/lock", Said::Nothing)]);
        delete_on_a(&mut sim, "d/f", true);
        only_s_pays(&book);
        assert!(book.knows_damaged(ip(A), "s"), "the directory is not empty");
    }

    /// The store spans two directories: the delete of one of them does not
    /// make the copy whole.
    #[test]
    fn a_store_with_records_elsewhere_keeps_its_lost_entry() {
        let (mut sim, book) =
            lost_entries_on_a(LATE, &[("d/f", Said::Record(1)), ("e/f", Said::Record(2))]);
        delete_on_a(&mut sim, "d/f", true);
        only_s_pays(&book);
        assert!(book.knows_damaged(ip(A), "s"));
    }

    /// The lost file stood beside a file with no key: nothing says whose
    /// store it was, so it costs every shard, and the delete of the other
    /// file does not show that the code dropped its copy.
    #[test]
    fn a_lost_entry_of_no_known_store_stays() {
        let (mut sim, book) = lost_entries_on_a(LATE, &[("d/tmp", Said::Nothing)]);
        assert!(book.knows_damaged(ip(A), "t"));
        delete_on_a(&mut sim, "d/tmp", true);
        assert!(book.knows_damaged(ip(A), "t"));
    }

    /// A crash that lost the only file of a store is a real loss: the code
    /// that clears its own temporary file there does not hide it.
    #[test]
    fn a_store_lost_whole_stays_lost() {
        let (mut sim, book) = lost_entries_on_a(&[("d/late", Said::Record(2))], &[]);
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider
                .open("d/tmp", OpenOptions::create_write())
                .await
                .expect("open");
        });
        delete_on_a(&mut sim, "d/tmp", true);
        only_s_pays(&book);
        assert!(book.knows_damaged(ip(A), "s"));
    }

    /// One crash loses two files of a store, one with a record: the other
    /// one belongs to the same store.
    #[test]
    fn entries_lost_together_belong_to_one_store() {
        let (mut sim, book) =
            lost_entries_on_a(&[("d/a", Said::Record(1)), ("d/late", Said::Nothing)], &[]);
        only_s_pays(&book);
        // The first name is in use again, and says nothing any more.
        write_on_a(&mut sim, &[("d/a", Said::Nothing)], true);
        sim.refresh_shard_copies(None);
        only_s_pays(&book);
    }

    /// A lost file that the code had claimed belongs to the shard of its
    /// claim.
    #[test]
    fn a_lost_claimed_file_costs_the_shard_of_its_claim() {
        let (_sim, book) = lost_entries_on_a(&[("d/a", Said::Claim)], &[]);
        only_s_pays(&book);
    }

    /// Nothing says whose store the lost file was until the code writes a
    /// record of `s` beside it. From then on the loss is one of `s`, also
    /// after a second crash and after the code deletes that record: the
    /// crash that lost the entry left no store to delete.
    #[test]
    fn a_lost_entry_keeps_the_owner_it_got_later() {
        for second_crash in [false, true] {
            let (mut sim, book) = lost_entries_on_a(LATE, &[]);
            assert!(book.knows_damaged(ip(A), "t"));
            write_on_a(&mut sim, &[("d/f", Said::Record(1))], true);
            if second_crash {
                crash_a(&mut sim, &book);
            }
            sim.refresh_shard_copies(None);
            only_s_pays(&book);
            delete_on_a(&mut sim, "d/f", true);
            only_s_pays(&book);
            assert!(book.knows_damaged(ip(A), "s"));
        }
    }

    /// A family's claim covers a shard declared later: a loss in the
    /// store costs it too, also once the claimed file is gone.
    #[test]
    fn a_lost_entry_costs_a_shard_of_the_family_declared_later() {
        let (mut sim, book) =
            lost_entries_on_a(LATE, &[("d/f", Said::Record(1)), ("d/meta", Said::Family)]);
        declare_on_a(&book, "fam-1", None);
        sim.refresh_shard_copies(None);
        assert!(book.knows_damaged(ip(A), "fam-1"));
        assert!(!book.knows_damaged(ip(A), "t"));
        delete_on_a(&mut sim, "d/meta", true);
        assert!(book.knows_damaged(ip(A), "fam-1"));
        assert!(!book.knows_damaged(ip(A), "t"));
    }

    /// A crash that loses a file of the records of `s` ruins `s` only: the
    /// other shard with a record in the directory keeps it, though an
    /// earlier entry lost there costs both.
    #[test]
    fn a_lost_record_ruins_no_shard_that_keeps_its_own() {
        let (mut sim, book) = lost_entries_on_a(
            LATE,
            &[("d/f", Said::Record(1)), ("d/g", Said::OtherRecord(9))],
        );
        // B and C can rebuild `s`, so the rule lets a crash ruin A's copy.
        for other in [B, C] {
            write_on(&mut sim, other, &[("d/f", Said::Record(1))], true);
        }
        // A copy of `t` that no code repairs is lost once it is ruined, and
        // reads around a lost file with no record.
        declare_on_a(&book, "t", Some(false));
        sim.refresh_shard_copies(None);
        assert!(!book.knows_damaged(ip(A), "t"));
        write_on_a(&mut sim, &[("d/x", Said::Record(2))], false);
        crash_a(&mut sim, &book);
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        assert!(marks.ruined.contains("s"), "record 2 is gone for good");
        assert!(!marks.ruined.contains("t"), "`t` keeps its record");
    }

    /// A family that has no shard on the machine yet owns nothing: the lost
    /// entry costs the whole machine, and so the guard that holds it.
    #[test]
    fn a_guard_pays_for_a_lost_entry_beside_a_family_with_no_shard() {
        let (mut sim, book) = guarded_world();
        sim.set_storage_config(StorageConfiguration {
            unsynced_dir_entry_loss_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        write_on(&mut sim, D, &[("d/meta", Said::Family)], true);
        write_on(&mut sim, D, LATE, false);
        crash(&mut sim, &book, D);
        assert!(
            !sim.inner
                .read()
                .storage
                .state
                .copy_marks(ip(D))
                .damaged
                .is_empty(),
            "the guard lost the copy it keeps"
        );
    }

    /// The whole machine paid for an entry that no shard owns: the delete
    /// of a file claimed for a family with no shard there does not end it.
    #[test]
    fn a_lost_entry_with_no_owner_outlives_a_deleted_claim() {
        let (mut sim, book) = lost_entries_on_a(LATE, &[("d/meta", Said::Family)]);
        assert!(book.knows_damaged(ip(A), "t"));
        delete_on_a(&mut sim, "d/meta", true);
        assert!(book.knows_damaged(ip(A), "t"));
    }

    /// A crash that brings back a deleted file brings back its claim: the
    /// shard it is claimed for is a part of the price, so a crash the rule
    /// does not allow for that shard restores nothing.
    #[test]
    fn a_crash_pays_for_the_claim_it_brings_back() {
        let (mut sim, book) = lost_entries_on_a(&[("e/late", Said::Record(1))], &[]);
        write_on_a(&mut sim, &[("d/z", Said::OtherClaim)], true);
        delete_on_a(&mut sim, "d/z", false);
        write_on_a(&mut sim, &[("d/a", Said::Record(2))], false);
        crash_a(&mut sim, &book);
        only_s_pays(&book);
    }

    /// A write through the open handle of a deleted file puts no record in
    /// the directory: the entry keeps its price.
    #[test]
    fn a_write_to_a_deleted_file_owns_no_lost_entry() {
        let (mut sim, book) = lost_entries_on_a(LATE, &[]);
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let file = provider
                .open("d/tmp", OpenOptions::create_write())
                .await
                .expect("open");
            provider.delete("d/tmp").await.expect("delete");
            moonpool_buggify::record!("s", 3, [("d/tmp", 0..512)]);
            file.write_at(0, &[7; 512]).await.expect("write");
            file.sync_all().await.expect("sync");
        });
        sim.refresh_shard_copies(None);
        assert!(book.knows_damaged(ip(A), "t"));
    }

    /// A crash the code causes is judged on the disk as it is with the
    /// crash still to come, all the way through the crash. The crash
    /// judges each directory entry it may lose; the boot must not end
    /// (abandoning the declarations still being written) before those
    /// judgements, or the cache's bytes past the durable end of such a
    /// declaration, which the crash drops, read as damage with no key: the
    /// copy reads lost whole, a lost entry then costs it nothing, and the
    /// crash ruins a copy the rule still needs with no fault to blame.
    /// (Seed 2842179011884775148 of paros's journal-sim at Top: a failed
    /// writeback stranded a batch still being written, the journal crashed
    /// itself on the failed sync, and its crash brought back the files a
    /// merge had deleted.)
    #[test]
    fn a_crash_judges_its_lost_entries_before_the_boot_ends() {
        let (mut sim, book) = world();
        sim.set_storage_config(StorageConfiguration {
            clean_crash_probability: 0.0,
            correlated_rollback_probability: 0.0,
            crash_lost_probability: 1.0,
            length_survives_crash_probability: 0.0,
            unsynced_dir_entry_loss_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.create_dir_all("d").await.expect("mkdir");
            provider.sync_dir(".").await.expect("sync dir");
            let file = provider
                .open("d/f", OpenOptions::create_write())
                .await
                .expect("open");
            moonpool_buggify::record!("s", 1, [("d/f", 0..512)]);
            file.write_at(0, &[7; 512]).await.expect("write");
            file.sync_all().await.expect("sync");
            let old = provider
                .open("d/old", OpenOptions::create_write())
                .await
                .expect("open");
            old.sync_all().await.expect("sync");
            drop(old);
            provider.sync_dir("d").await.expect("sync dir");
            // A merge deletes `d/old` and does not sync the directory: a
            // crash may bring it back.
            provider.delete("d/old").await.expect("delete");
            // Record 2 waits for its second sector; its first is unsynced
            // growth.
            moonpool_buggify::record!("s", 2, [("d/f", 512..1536)]);
            file.write_at(512, &[8; 512]).await.expect("write");
        });
        {
            // The writeback of that growth fails: it lives only in the
            // cache, and a crash drops it.
            let mut inner = sim.inner.write();
            let state = &mut inner.storage.state;
            let id = *state
                .path_to_file
                .get(&(ip(A), "d/f".to_string()))
                .expect("the file");
            let image = &mut state.files.get_mut(&id).expect("the file").image;
            assert_eq!(image.fail_writeback(false, &|_| 1.0), vec![1]);
        }
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        assert!(
            marks.damaged.is_empty() && marks.dirty.is_empty(),
            "the stranded write costs record 2 only, and a crash drops it: {marks:?}"
        );
        write_record(&mut sim, B, "d/other", Some(1), true);
        sim.corrupt_process_file_bytes(ip(B), "d/other", 0..512)
            .expect("corrupt");
        sim.record_fault(&Fault::Reboot(ip(A)));
        assert!(
            book.tick(Duration::from_millis(1)).is_empty(),
            "A's copy survives its crash"
        );

        sim.simulate_crash_for_process(ip(A), true);
        sim.crash_landed_in_shards(ip(A));
        let back = sim
            .inner
            .read()
            .storage
            .state
            .path_to_file
            .contains_key(&(ip(A), "d/old".to_string()));
        assert!(
            !back,
            "the crash may not bring `d/old` back: that loss costs A's copy, the second of record 1"
        );
        sim.refresh_shard_copies(None);
        assert!(
            !sim.record_damage(ip(A)).costs_copy_of("s"),
            "A's copy survives its crash"
        );
        assert!(
            book.tick(Duration::from_millis(2)).is_empty(),
            "no shard goes below its rule with no fault to blame"
        );
    }

    /// A crash can keep an unsynced length, and a sector it keeps new
    /// keeps the marks a fault left on it: the crash's price reads the
    /// marks past the durable end too. (Seed 6721095750019589181 of the
    /// helix: a phantom write marked the unsynced growth of a batch still
    /// being written; the crash kept the length and abandoned the batch,
    /// and the marks on bytes with no key cost the whole copy.)
    #[test]
    fn a_crash_is_priced_with_the_marks_past_the_durable_end() {
        let (mut sim, _book) = world();
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            provider.create_dir_all("d").await.expect("mkdir");
            let file = provider
                .open("d/f", OpenOptions::create_write())
                .await
                .expect("open");
            moonpool_buggify::record!("s", 1, [("d/f", 0..512)]);
            file.write_at(0, &[7; 512]).await.expect("write");
            file.sync_all().await.expect("sync");
            provider.sync_dir("d").await.expect("sync dir");
            // Record 2 waits for its second sector; its first is unsynced
            // growth.
            moonpool_buggify::record!("s", 2, [("d/f", 512..1536)]);
            file.write_at(512, &[8; 512]).await.expect("write");
        });
        let dirty = |sim: &SimWorld| sim.inner.read().storage.state.copy_marks(ip(A)).dirty;
        assert!(dirty(&sim).is_empty(), "a crash only drops the growth");
        {
            let mut inner = sim.inner.write();
            let state = &mut inner.storage.state;
            let id = *state
                .path_to_file
                .get(&(ip(A), "d/f".to_string()))
                .expect("the file");
            state
                .files
                .get_mut(&id)
                .expect("the file")
                .image
                .mark_damaged(1..2);
        }
        assert!(
            dirty(&sim).contains("s"),
            "the crash may keep the marked sector with no key: it costs the copy"
        );
    }

    #[test]
    fn a_crash_leaves_a_torn_tail_past_the_durable_end_undamaged() {
        let (mut sim, _book) = world();
        let provider = sim.storage_provider(ip(A));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let file = provider
                .open("tail", OpenOptions::create_write())
                .await
                .expect("open");
            file.write_at(0, &[1; 512]).await.expect("write");
            file.sync_all().await.expect("sync");
            provider.sync_dir(".").await.expect("sync dir");
            file.write_at(512, &[2; 1024])
                .await
                .expect("unsynced growth");
        }));
        sim.simulate_crash_for_process(ip(A), true);
        let inner = sim.inner.read();
        let state = &inner.storage.state;
        let file = state
            .path_to_file
            .get(&(ip(A), "tail".to_string()))
            .and_then(|id| state.files.get(id))
            .expect("the file");
        assert_eq!(file.image.size(), 1536, "the growth's length survived");
        assert!(
            file.image.damaged_sectors().is_empty(),
            "no durable byte was there: the lost sectors are a torn tail"
        );
    }

    #[test]
    fn an_exit_ends_the_declarations_that_wait_for_their_writes() {
        let (sim, _book) = world();
        let record = moonpool_buggify::record::Record {
            shard: "s".into(),
            id: 7,
            locations: vec![moonpool_buggify::record::Location::new("d/one", 0..512)],
            stands: moonpool_buggify::record::Stands::Itself,
            site: "test",
        };
        sim.inner
            .write()
            .storage
            .declare_record(Some(ip(A)), record);
        sim.simulate_exit_for_process(ip(A));
        assert!(
            sim.inner
                .write()
                .storage
                .state
                .records
                .keys_for_write(Some(ip(A)), "d/one", 0..512)
                .is_empty(),
            "the next boot's write has no key"
        );
    }

    /// The disk puts a write over other records and corrupts the sector it
    /// landed on: two faults on one write, each with its price. The second
    /// price reads the disk, where the bytes that the write missed carry the
    /// key of its record already. Damage there costs the record, and not the
    /// whole copy, as it would on bytes with no key.
    #[test]
    fn a_misdirected_write_that_is_corrupted_too_costs_records_and_no_copy() {
        const OLD: [std::ops::Range<u64>; 4] = [0..128, 128..256, 256..384, 384..512];
        let (mut sim, book) = world();
        for machine in [A, B, C] {
            let provider = sim.storage_provider(ip(machine));
            owned(&mut sim, machine, async move {
                provider.create_dir_all("d").await.expect("mkdir");
                let file = provider
                    .open("d/f", OpenOptions::create_write())
                    .await
                    .expect("open");
                for (id, bytes) in (0..).zip(OLD) {
                    moonpool_buggify::record!("s", id, [("d/f", bytes.clone())]);
                    file.write_at(bytes.start, &[7; 128]).await.expect("write");
                }
                file.sync_all().await.expect("sync");
                provider.sync_dir("d").await.expect("sync dir");
            });
        }
        sim.set_storage_config(StorageConfiguration {
            misdirect_write_probability: 1.0,
            write_corruption_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        drop(sim.take_storage_fault_records());
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let file = provider
                .open("d/f", OpenOptions::read_write())
                .await
                .expect("open");
            // Each other place it fits at is over two of the old records at
            // most, so the corruption of their sector costs the others.
            moonpool_buggify::record!("s", 4, [("d/f", 512..640)]);
            file.write_at(512, &[9; 128]).await.expect("write");
        });
        let faults: Vec<_> = (sim.take_storage_fault_records().into_iter())
            .map(|fault| fault.kind)
            .collect();
        assert_eq!(
            faults,
            [
                StorageFaultKind::MisdirectedWrite,
                StorageFaultKind::WriteCorruption
            ],
            "both faults struck the one write"
        );
        assert!(
            !book.knows_damaged(ip(A), "s"),
            "the price of the corruption read A's copy as lost whole"
        );
        sim.refresh_shard_copies(None);
        assert!(!book.knows_damaged(ip(A), "s"), "A keeps its copy");
        let marks = sim.inner.read().storage.state.copy_marks(ip(A));
        assert!(
            marks.records["s"].damaged.contains(&4),
            "the record that the write missed is lost"
        );
    }

    /// The same two faults on a write of a manifest, a file of no store: the
    /// first one costs each shard that repairs nothing its copy, and the price
    /// of the second one reads that loss.
    #[test]
    fn a_misdirected_write_that_is_corrupted_too_strikes_a_file_of_no_store() {
        let (mut sim, book) = world();
        declare_no_repairs(&book);
        for machine in [A, B, C] {
            write_record(&mut sim, machine, "d/f", Some(1), true);
            write_unsynced(&mut sim, machine, "manifest");
            sync(&mut sim, machine, "manifest");
        }
        sim.refresh_shard_copies(None);
        assert!(!book.knows_damaged(ip(A), "s"), "A's copy reads");
        sim.set_storage_config(StorageConfiguration {
            misdirect_write_probability: 1.0,
            write_corruption_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, A, async move {
            let file = provider
                .open("manifest", OpenOptions::read_write())
                .await
                .expect("open");
            // It grows the file, so every other place it fits at is not this one.
            file.write_at(4096, &[9; 512]).await.expect("write");
        });
        assert!(
            book.knows_damaged(ip(A), "s"),
            "the price of the corruption missed the strike before it"
        );
    }

    /// Three machines of a `Static(Majority)` group, each with a synced
    /// file and no layout. Damage `B`'s disk out of band when `damage_b`,
    /// then write `A`'s file with every write corrupted. Returns whether
    /// the corruption landed on `A`.
    fn corrupt_a_static_copy(damage_b: bool) -> bool {
        let mut sim = SimWorld::new();
        sim.set_storage_config(StorageConfiguration::fast_local());
        let book = ShardBook::new();
        book.add_group(
            "tb",
            &[ip(A), ip(B), ip(C)],
            &GroupConfig {
                faults: GroupFaults::Static(Keep::Majority),
                only: None,
            },
        );
        sim.set_shard_book(Some(book));
        for node in [A, B, C] {
            write_unsynced(&mut sim, node, "data");
            sync(&mut sim, node, "data");
        }
        if damage_b {
            sim.corrupt_process_file_bytes(ip(B), "data", 0..512)
                .expect("corrupt");
        }
        sim.set_storage_config(StorageConfiguration {
            write_corruption_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        drop(sim.take_storage_fault_records());
        write_unsynced(&mut sim, A, "data");
        !sim.take_storage_fault_records().is_empty()
    }

    #[test]
    fn a_disk_is_read_again_only_when_it_or_the_book_changed() {
        let (mut sim, book) = world();
        write_unsynced(&mut sim, A, "data");
        write_unsynced(&mut sim, B, "data");
        let read = |sim: &SimWorld, machine| {
            let inner = sim.inner.read();
            let state = &inner.storage.state;
            let marks = || state.copy_marks(ip(machine));
            (state.kept).get(state, ip(machine), |disk| &mut disk.marks, marks)
        };
        let one = BTreeSet::from(["s".to_string()]);
        let first = [A, B].map(|machine| read(&sim, machine));
        assert_eq!(first[0].dirty, one, "the first read");
        assert!(Arc::ptr_eq(&first[0], &read(&sim, A)), "nothing changed");
        sync(&mut sim, A, "data");
        let synced = read(&sim, A);
        assert_eq!(synced.dirty, BTreeSet::new(), "A's disk changed");
        assert!(Arc::ptr_eq(&first[1], &read(&sim, B)), "B's disk did not");
        write_unsynced(&mut sim, A, "data");
        // A second shard on the same disk: what was read no longer holds.
        assert_eq!(read(&sim, A).dirty, one, "a new write");
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: "t".to_string(),
                keep: Some(Keep::Majority),
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "test:2",
                repairs: None,
            },
        );
        let both = BTreeSet::from(["s".to_string(), "t".to_string()]);
        assert_eq!(read(&sim, A).dirty, both, "the book changed");
    }

    /// A batch is torn, and damage is beside it. The store reads on while
    /// the code still writes the batch. Once the code closes a file of it,
    /// the batch stays torn, and no byte of the disk changed.
    #[test]
    fn a_disk_is_read_again_when_the_code_leaves_a_torn_batch() {
        let mut sim = pairs();
        let open = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (files, provider) = (Arc::clone(&open), sim.storage_provider(ip(A)));
        owned(&mut sim, A, async move {
            for (path, bytes) in BATCH {
                let options = OpenOptions::read_write();
                let file = provider.open(path, options).await.expect("open");
                file.write_at(bytes.start, &[0; 1024]).await.expect("grow");
                file.sync_all().await.expect("sync");
                files.lock().expect("one thread").push(file);
            }
            moonpool_buggify::record::unit(|| BATCH);
            let data = files.lock().expect("one thread").remove(0);
            data.write_at(1024, &[7; 512]).await.expect("half of it");
            data.sync_all().await.expect("sync");
            files.lock().expect("one thread").push(data);
        });
        sim.corrupt_process_file_bytes(ip(A), "d/hint", 512..513)
            .expect("a file of A");
        let damaged = |sim: &SimWorld| kept_marks(sim).damaged.contains("s");
        assert!(!damaged(&sim), "the code still writes the batch");
        open.lock().expect("one thread").clear();
        assert!(damaged(&sim), "the batch stays torn");
    }

    /// The marks of A's disk, as the engine keeps them.
    fn kept_marks(sim: &SimWorld) -> crate::runner::shard::CopyMarks {
        let inner = sim.inner.read();
        let state = &inner.storage.state;
        let marks = || state.copy_marks(ip(A));
        (state.kept)
            .get(state, ip(A), |disk| &mut disk.marks, marks)
            .as_ref()
            .clone()
    }

    /// A task of B writes half of a record on the disk of A, and A's copy
    /// shows damage. The end of B's boot abandons the record, so the damage
    /// is on bytes of no record, though nothing of A changed.
    #[test]
    fn a_disk_is_read_again_when_the_task_of_another_machine_ends() {
        let (mut sim, _) = world();
        write_unsynced(&mut sim, A, "data");
        let provider = sim.storage_provider(ip(A));
        owned(&mut sim, B, async move {
            let file = provider.open("data", OpenOptions::read_write()).await;
            let file = file.expect("open");
            moonpool_buggify::record!("s", 1, [("data", 0..1024)]);
            file.write_at(0, &[7; 512]).await.expect("half of it");
            file.sync_all().await.expect("sync");
            std::mem::forget(file);
        });
        sim.corrupt_process_file_bytes(ip(A), "data", 0..1)
            .expect("a file of A");
        let before = kept_marks(&sim);
        assert!(!before.damaged.contains("s"), "one record is damaged");
        sim.simulate_exit_for_process(ip(B));
        let after = kept_marks(&sim);
        assert!(after.damaged.contains("s"), "bytes of no record");
    }

    /// What a disk shows can change with no file, name or record that does:
    /// the engine reads the disk again also then.
    #[test]
    fn a_disk_is_read_again_when_only_its_machine_changed() {
        type Change = fn(&mut crate::storage::sim::StorageEngine);
        let changes: [(&str, bool, Change); 5] = [
            ("the disk fails", false, |storage| {
                drop(storage.fail_disk(ip(A)));
            }),
            ("a claim", false, |storage| {
                storage.claim_file(ip(A), "s", "data");
            }),
            ("a claim of a family", false, |storage| {
                storage.claim_family(ip(A), "s", "data");
            }),
            ("a kill is decided", true, |storage| {
                storage.decide_kill(ip(A));
            }),
            ("a drain is decided", true, |storage| {
                storage.decide_drain(ip(A));
            }),
        ];
        for (name, half_written, change) in changes {
            let sim = if half_written {
                half_a_record().0
            } else {
                let (mut sim, _) = world();
                write_unsynced(&mut sim, A, "data");
                sim
            };
            let before = kept_marks(&sim);
            change(&mut sim.inner.write().storage);
            assert_ne!(kept_marks(&sim), before, "{name}");
        }
    }

    #[test]
    fn a_static_groups_copy_is_the_whole_disk() {
        assert!(corrupt_a_static_copy(false), "two other copies: it lands");
        assert!(
            !corrupt_a_static_copy(true),
            "B's disk holds damage: A's copy must stay whole"
        );
    }

    /// Declare `name` on the three machines.
    fn declare_on_all(book: &ShardBook, name: &str, keep: Keep, repairs: Option<bool>) {
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: name.to_string(),
                keep: Some(keep),
                sets: Some(vec![replicas([A, B, C])]),
                epoch: None,
                site: "test:all",
                repairs,
            },
        );
    }

    fn at(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn judged_damage_that_shows_for_a_later_shard_stays_judged() {
        let (mut sim, book) = world();
        declare_on_all(&book, "t", Keep::Majority, None);
        for machine in [A, B, C] {
            write_on(&mut sim, machine, &[("d/a", Said::Claim)], true);
        }
        sim.refresh_shard_copies(None);
        assert!(
            sim.corrupt_process_file_bytes_gated(ip(A), "d/a", 0..512)
                .expect("the file is there")
        );
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("t"), BTreeSet::new(), "t names nothing yet");
        for machine in [A, B, C] {
            sim.inner
                .write()
                .storage
                .claim_file(ip(machine), "t", "d/a");
        }
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("t"), BTreeSet::from([ip(A)]));
        declare_on_all(&book, "t", Keep::All, None);
        assert_eq!(book.tick(at(1)), Vec::new(), "the call did it");
    }

    #[test]
    fn judged_damage_that_shows_once_the_code_repairs_stays_judged() {
        let (mut sim, book) = world();
        declare_on_all(&book, "s", Keep::Majority, Some(false));
        let files = &[("d/a", Said::Record(1)), ("d/b", Said::Nothing)];
        for machine in [A, B, C] {
            write_on(&mut sim, machine, files, true);
        }
        sim.refresh_shard_copies(None);
        assert!(
            sim.corrupt_process_file_bytes_gated(ip(A), "d/b", 0..512)
                .expect("the file is there")
        );
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::new(), "no record is there");
        declare_on_all(&book, "s", Keep::Majority, Some(true));
        sim.refresh_shard_copies(None);
        assert_eq!(book.lost("s"), BTreeSet::from([ip(A)]));
        declare_on_all(&book, "s", Keep::All, Some(true));
        assert_eq!(book.tick(at(1)), Vec::new(), "the call did it");
    }

    #[test]
    fn unjudged_damage_does_not_hide_behind_a_crash_of_the_code() {
        let (mut sim, book) = world();
        for machine in [A, B, C] {
            write_on(&mut sim, machine, &[("d/a", Said::Nothing)], true);
        }
        assert!(
            sim.corrupt_process_file_bytes_gated(ip(A), "d/a", 0..512)
                .expect("the file is there")
        );
        sim.record_fault(&Fault::Reboot(ip(B)));
        sim.simulate_crash_for_process(ip(B), true);
        sim.crash_landed_in_shards(ip(B));
        assert_eq!(book.tick(at(1)), Vec::new(), "nothing was torn");
        sim.corrupt_process_file_bytes(ip(B), "d/a", 0..512)
            .expect("the file is there");
        assert_eq!(book.tick(at(2)).len(), 1, "nobody judged it");
    }
}

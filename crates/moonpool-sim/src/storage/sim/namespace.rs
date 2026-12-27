//! Namespace resolution: path lookup and what a crash does to unsynced directory entries.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
};

use super::kept::Versioned;
use super::records::{RecordView, directory_of};
use super::state::{LostEntry, LostName, Name, StorageState, Unsaid};

use super::FileId;
use super::engine::{StorageEngine, parent_directory};
use crate::{
    assert_reachable,
    sim::rng::sim_random,
    storage::{StorageError, StorageFaultKind, StorageFaultRecord},
};

/// The complete type at one namespace name. A crash resolves a name as one
/// entry, so a file and directory can never both occupy it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NamespaceEntry {
    Missing,
    File(FileId),
    /// The file of a Unix socket: a name with no bytes.
    Socket(FileId),
    Directory,
}

/// The names of every disk, and those that a crash lost.
pub(super) struct Names {
    files: Versioned<BTreeMap<Name, FileId>>,
    directories: Versioned<BTreeSet<Name>>,
    lost: Versioned<BTreeMap<Name, LostEntry>>,
}

impl Names {
    fn copy_of(state: &StorageState) -> Self {
        Self {
            files: state.path_to_file.clone().into(),
            directories: state.directories.clone().into(),
            lost: state.lost_entries.clone().into(),
        }
    }

    /// Change places with the names of `state`. Each value keeps its version, so
    /// what was read of a disk is still good when the same names come back.
    fn swap(&mut self, state: &mut StorageState) {
        std::mem::swap(&mut self.files, &mut state.path_to_file);
        std::mem::swap(&mut self.directories, &mut state.directories);
        std::mem::swap(&mut self.lost, &mut state.lost_entries);
    }
}

/// The disk of a machine between two losses of its crash.
pub(super) struct Settled {
    /// The names as they are if the crash takes no other one.
    names: Names,
    /// What that disk shows ([`StorageState::views_in_crash`]).
    views: [RecordView; 4],
}

/// What a crash leaves at a name that it takes.
enum RolledBack {
    /// Nothing, or what the disk had there, with no damage.
    Entry,
    /// Nothing, and the name held nothing.
    Blank,
    /// An older file, damaged.
    Older(Box<Returned>),
}

/// An older file that a crash brings back at `name`, damaged.
pub(super) struct Returned {
    name: Name,
    file_id: FileId,
    /// What the name costs when it is lost with nothing in its place. The disk
    /// shows the older file and not this loss, so the price counts it: the older
    /// file took the place of another one, or it has no byte to damage.
    unseen: Option<LostEntry>,
}

/// The loss of some names in a crash.
pub(super) struct Loss {
    /// What it costs.
    pub(super) price: RecordView,
    /// The names after it.
    after: Names,
    returned: Vec<Returned>,
    /// Whether it took a name that held nothing.
    blank: bool,
    /// Whether the disk shows nothing of it.
    free: bool,
}

impl StorageEngine {
    /// Resolve a path against one process's virtual filesystem. The relative
    /// root (`.`) and absolute root (`/`) are separate and have no host path.
    /// Intermediate components are checked before `..` is folded, so a name
    /// cannot skip a missing directory or pass through a regular file.
    pub(super) fn resolve_path(
        &self,
        owner_ip: IpAddr,
        raw: &str,
        create_dirs: bool,
    ) -> Result<(String, Vec<String>), StorageError> {
        if raw.contains('\0') {
            return Err(StorageError::InvalidPath {
                path: raw.to_string(),
            });
        }
        if raw.is_empty() {
            if create_dirs {
                return Ok((".".to_string(), Vec::new()));
            }
            return Err(StorageError::NotFound {
                path: raw.to_string(),
            });
        }
        let mut current = if raw.starts_with('/') {
            "/".to_string()
        } else {
            ".".to_string()
        };
        let components: Vec<&str> = raw.split('/').filter(|part| !part.is_empty()).collect();
        let mut missing = Vec::new();
        for (index, component) in components.iter().enumerate() {
            let last = index + 1 == components.len();
            match *component {
                "." => {
                    if last && !create_dirs {
                        self.require_directory(owner_ip, &current)?;
                    }
                }
                ".." => {
                    if current == "." {
                        return Err(StorageError::NotFound {
                            path: raw.to_string(),
                        });
                    }
                    if current != "/" {
                        current = parent_directory(&current).to_string();
                    }
                }
                name => {
                    let next = if current == "." {
                        name.to_string()
                    } else if current == "/" {
                        format!("/{name}")
                    } else {
                        format!("{current}/{name}")
                    };
                    if create_dirs {
                        if self
                            .state
                            .path_to_file
                            .contains_key(&(owner_ip, next.clone()))
                        {
                            return Err(if last {
                                StorageError::AlreadyExists { path: next }
                            } else {
                                StorageError::NotADirectory { path: next }
                            });
                        }
                        if !self.is_directory(owner_ip, &next) && !missing.contains(&next) {
                            missing.push(next.clone());
                        }
                    } else if !last {
                        self.require_directory(owner_ip, &next)?;
                    }
                    current = next;
                }
            }
        }
        if raw.ends_with('/') && !create_dirs {
            self.require_directory(owner_ip, &current)?;
        }
        Ok((current, missing))
    }

    /// Resolve the namespace a crash leaves behind.
    ///
    /// Every divergence between the visible namespace and the durable one is
    /// an unsynced directory operation, and each is resolved independently: a
    /// name created since the last directory sync may not be there, and a name
    /// deleted or renamed away since then may still be. Contents are dropped
    /// once no surviving name reaches them.
    ///
    /// The coin is drawn only while `unsynced_dir_entry_loss_probability` is
    /// positive, so a configuration with the family off consumes no
    /// randomness — and then the visible namespace survives whole, which is
    /// what every test that does not care about entry durability expects.
    pub(super) fn resolve_namespace_crash(&mut self, ip: IpAddr, keep_cache: bool) {
        // A strike that the code repaired ends before the crash damages more.
        self.state.settle_strikes(ip);
        // A kill that keeps the page cache keeps every unsynced entry too.
        let probability = if keep_cache {
            0.0
        } else {
            self.state
                .config_for(ip)
                .unsynced_dir_entry_loss_probability
        };
        if probability > 0.0 {
            self.resolve_unsynced_entries(ip, probability);
        }

        self.settle_names(ip);

        self.refresh_file_paths(ip);

        // Whatever survived is what is on the disk now — for this process's
        // names only. Another process's unsynced entries are not made durable
        // by this crash.
        let surviving = self.state.names_of(ip);
        self.state
            .durable_paths
            .retain(|(owner, _), _| *owner != ip);
        self.state.durable_paths.extend(surviving.files);
        self.state
            .durable_directories
            .retain(|(owner, _)| *owner != ip);
        self.state.durable_directories.extend(surviving.directories);
    }

    /// Resolve each unsynced name as one complete entry type. A file replaced
    /// by a directory can roll back to the file or keep the directory, but a
    /// crash cannot leave both at that name.
    ///
    /// Names that reach one file, visible or durable, resolve as one unit
    /// with one coin: a rename is one journal transaction on ext4, XFS and
    /// btrfs, so a crash keeps it whole or loses it whole. It never loses
    /// both the old and the new name of a renamed file.
    fn resolve_unsynced_entries(&mut self, ip: IpAddr, probability: f64) {
        let mut names: Vec<Name> = self
            .state
            .directories
            .iter()
            .chain(self.state.durable_directories.iter())
            .chain(self.state.path_to_file.keys())
            .chain(self.state.durable_paths.keys())
            .filter(|(owner, _)| *owner == ip)
            .cloned()
            .collect();
        names.sort_unstable();
        names.dedup();
        let diverged: Vec<Name> = names
            .into_iter()
            .filter(|name| self.namespace_entry(name, false) != self.namespace_entry(name, true))
            .collect();
        // Asked once, before the crash takes a name: what it takes first
        // does not change the price of the next one.
        let names_stores = self.state.names_stores(ip);
        let is_judged = !self.state.machine_shards(ip).is_empty();
        let mut settled = None;
        for unit in self.rename_units(diverged) {
            if sim_random::<f64>() >= probability {
                continue;
            }
            // The coin is drawn first, so immunity never shifts the stream.
            if self.state.immune(ip) {
                assert_reachable!("storage immunity: a directory-entry loss is refused");
                continue;
            }
            // The fault engine: a lost entry damages the copy its file
            // holds, so a loss the rule does not allow is not made.
            if is_judged && settled.is_none() {
                settled = Some(self.settled(ip));
            }
            if !self.lose_unit(ip, &unit, names_stores, settled.as_mut()) {
                assert_reachable!("fault engine: a directory-entry loss is refused");
                continue;
            }
            settled = None;
            assert_reachable!("disk: crash lost an unsynced directory entry");
            if unit.len() > 1 {
                assert_reachable!("disk: crash rolled back a rename as one unit");
            }
            for (ip, path) in unit {
                self.state.record_fault(StorageFaultRecord {
                    path: path.clone(),
                    kind: StorageFaultKind::DirEntryLost,
                    sectors: None,
                });
                let ip = ip.to_string();
                let lost = crate::SimFaultEvent::StorageDirEntryLost { ip, path };
                self.state.loose_faults.push(lost);
            }
        }
    }

    /// The crash of `ip` loses the `unit` of names, when the rule allows it on
    /// the `settled` disk, or with no question on a machine with no shard.
    /// Answers whether the names are lost.
    fn lose_unit(
        &mut self,
        ip: IpAddr,
        unit: &[Name],
        names_stores: bool,
        mut settled: Option<&mut Settled>,
    ) -> bool {
        let mut loss = self.try_loss(ip, unit, names_stores, settled.as_deref());
        if let Some(now) = settled.as_mut().filter(|_| !loss.free) {
            let machine = self.state.machine_shards(ip);
            now.names.swap(&mut self.state);
            let prices = (&loss.price, &now.views[0]);
            let allowed = self.state.price_allowed(ip, prices, &machine, true);
            now.names.swap(&mut self.state);
            if !allowed {
                return false;
            }
        }
        if loss.blank {
            assert_reachable!("disk: a crash took back a name that held nothing");
        }
        loss.after.swap(&mut self.state);
        for older in loss.returned {
            if let Some(file) = self.state.files.get_mut(&older.file_id) {
                let sectors = file.image.sectors();
                file.image.mark_damaged(0..sectors);
            }
        }
        true
    }

    /// The disk of `ip` as it is now, while a crash takes its names.
    pub(super) fn settled(&mut self, ip: IpAddr) -> Settled {
        let mut names = Names::copy_of(&self.state);
        names.swap(&mut self.state);
        self.settle_names(ip);
        let views = self.state.views_in_crash(ip, &[]);
        names.swap(&mut self.state);
        Settled { names, views }
    }

    /// What the crash of `ip` costs when it loses the `unit` of names: what the
    /// disk shows after the loss and does not show on the `settled` disk. The
    /// names stay. With no `settled` disk nobody asks for the price.
    /// `names_stores`: whether the code said whose its files are
    /// ([`StorageState::names_stores`]); a name that
    /// [held nothing](Self::held_nothing) is then free to lose.
    pub(super) fn try_loss(
        &mut self,
        ip: IpAddr,
        unit: &[Name],
        names_stores: bool,
        settled: Option<&Settled>,
    ) -> Loss {
        // The names of the disk wait in `after` while the state holds the copy.
        let mut after = Names::copy_of(&self.state);
        after.swap(&mut self.state);
        let mut returned = Vec::new();
        let mut blank = false;
        for name in unit {
            match self.roll_back_entry(name.clone(), names_stores) {
                RolledBack::Entry => {}
                RolledBack::Blank => blank = true,
                RolledBack::Older(older) => returned.push(*older),
            }
        }
        after.swap(&mut self.state);
        let mut price = RecordView::default();
        if let Some(settled) = settled {
            let paths: Vec<String> = returned.iter().map(|older| older.name.1.clone()).collect();
            let has_unseen = returned.iter().any(|older| older.unseen.is_some());
            for with_unseen in [false, true] {
                if with_unseen && !has_unseen {
                    continue;
                }
                after.swap(&mut self.state);
                let mut trial = Names::copy_of(&self.state);
                after.swap(&mut self.state);
                for older in returned.iter().filter(|_| with_unseen) {
                    if let Some(entry) = &older.unseen {
                        trial.files.remove(&older.name);
                        trial.lost.insert(older.name.clone(), entry.clone());
                    }
                }
                trial.swap(&mut self.state);
                self.settle_names(ip);
                let lost = self.state.views_in_crash(ip, &paths);
                trial.swap(&mut self.state);
                for (lost, base) in lost.iter().zip(&settled.views) {
                    price = RecordView::join(price, &lost.beyond(base));
                }
            }
        }
        let is_seen = unit.iter().any(|name| after.lost.contains_key(name));
        let free = price.is_clean() && returned.is_empty() && !is_seen;
        Loss {
            price,
            after,
            returned,
            blank,
            free,
        }
    }

    /// The names of `ip` as they are when the crash that takes them is done: no
    /// file without its directory, and each lost entry with its owners.
    fn settle_names(&mut self, ip: IpAddr) {
        self.prune_entries_without_parents(ip);
        self.state.note_owners_in_crash(ip, false);
    }

    /// Whether `name` is a directory whose files are all left of stores that
    /// the code gave up, or [blank](Self::is_blank).
    fn held_only_given_up(&self, name: &Name) -> bool {
        let inside = format!("{}/", name.1);
        let start = (name.0, inside.clone());
        let is_inside = |(owner, path): &Name| *owner == name.0 && path.starts_with(&inside);
        let mut given_up = false;
        let mut files = (self.state.path_to_file.range(start.clone()..))
            .take_while(|(name, _)| is_inside(name));
        let mut lost = (self.state.lost_entries.range(start..)).take_while(|(n, _)| is_inside(n));
        self.state.directories.contains(name)
            && files.all(|(name, file_id)| {
                let file = self.state.files.get(file_id);
                let left = file.is_some_and(|file| file.given_up);
                given_up |= left;
                left || self.is_blank(name, *file_id)
            })
            && lost.all(|(_, entry)| entry.empty)
            && given_up
    }

    /// Whether the crash lost a directory that `name` is in, at any depth.
    fn in_lost_directory(&self, name: &Name) -> bool {
        let mut directory = parent_directory(&name.1);
        while directory != "." && directory != "/" {
            if !self.is_directory(name.0, directory) {
                return true;
            }
            directory = parent_directory(directory);
        }
        false
    }

    /// Whether `name` stands for nothing that the code wrote: an empty
    /// directory, or a new file with no byte in it, in a directory that is
    /// empty but for such files. The first files of a store are there before
    /// its first record, which says whose store it is. An empty file beside
    /// one with bytes, in the same directory or below it, may say something
    /// by its name alone, and so may one in the root, which every store
    /// shares.
    fn held_nothing(&self, name: &Name) -> bool {
        let file = self.state.path_to_file.get(name);
        file.map_or_else(
            || self.is_empty_directory(name),
            |file_id| {
                let directory = (name.0, directory_of(&name.1).to_string());
                self.is_blank(name, *file_id) && self.is_empty_directory(&directory)
            },
        )
    }

    /// Whether the file `name` has nothing to lose: the file of a socket, or
    /// one with no byte, now and on the disk, that the code did not claim.
    fn is_blank(&self, name: &Name, file_id: FileId) -> bool {
        let file = self.state.files.get(&file_id);
        let [claims, families] = self.state.claims_of(name.0, &name.1);
        self.state.sockets.contains_key(&file_id)
            || file.is_some_and(|file| file.image.size() == 0 && file.image.durable_size() == 0)
                && claims.is_empty()
                && families.is_empty()
    }

    /// Whether `name` is a directory with no file in it, at any depth, but
    /// [blank ones](Self::is_blank), and none that a crash lost there.
    fn is_empty_directory(&self, name: &Name) -> bool {
        let inside = format!("{}/", name.1);
        let start = (name.0, inside.clone());
        let is_inside = |(owner, path): &Name| *owner == name.0 && path.starts_with(&inside);
        let mut files = self
            .state
            .path_to_file
            .range(start.clone()..)
            .take_while(|(name, _)| is_inside(name));
        let mut lost = self
            .state
            .lost_entries
            .range(start..)
            .take_while(|(name, _)| is_inside(name));
        self.state.directories.contains(name)
            && files.all(|(name, file_id)| self.is_blank(name, *file_id))
            && lost.all(|(_, entry)| entry.empty)
    }

    /// What the name is that the disk loses.
    fn kind_of(&self, name: &Name) -> LostName {
        if !self.state.directories.contains(name) {
            return LostName::File;
        }
        let inside = format!("{}/", name.1);
        let start = (name.0, inside.clone());
        let is_inside = |(owner, path): &Name| *owner == name.0 && path.starts_with(&inside);
        let is_deeper = |found: &Name| directory_of(&found.1) != name.1;
        let state = &self.state;
        let directories = state.directories.range(start.clone()..);
        let files = state.path_to_file.range(start.clone()..);
        let lost = state.lost_entries.range(start..);
        let holds_another = directories.take_while(|name| is_inside(name)).count() > 0
            || files
                .map(|(name, _)| name)
                .take_while(|name| is_inside(name))
                .any(is_deeper)
            || lost
                .take_while(|(name, _)| is_inside(name))
                .any(|(name, entry)| entry.was != LostName::File || is_deeper(name));
        if holds_another {
            LostName::Tree
        } else {
            LostName::Directory
        }
    }

    /// What the disk loses with the directory `name`: every file in it, at
    /// any depth, and with them the entries lost there before. Each
    /// directory in it is a store: its keys and claims say whose. `None`
    /// when no file in it says anything: the entry is then lost as a file
    /// with no key is.
    fn taken_with(&self, name: &Name) -> Option<LostEntry> {
        if !self.state.directories.contains(name) {
            return None;
        }
        let inside = format!("{}/", name.1);
        let start = (name.0, inside.clone());
        let is_inside = |(owner, path): &Name| *owner == name.0 && path.starts_with(&inside);
        let mut taken = LostEntry {
            was: self.kind_of(name),
            ..LostEntry::default()
        };
        let mut unsaid = Unsaid::Nothing;
        let mut stores: BTreeMap<&str, LostEntry> = BTreeMap::new();
        for ((ip, path), file_id) in self
            .state
            .path_to_file
            .range(start.clone()..)
            .take_while(|(name, _)| is_inside(name))
            .filter(|(_, file_id)| !self.state.sockets.contains_key(file_id))
            // The copy in a store that the code gave up is lost already.
            .filter(|(_, id)| !self.state.files.get(id).is_some_and(|file| file.given_up))
        {
            let store = stores.entry(directory_of(path)).or_default();
            if let Some(file) = self.state.files.get(file_id) {
                let shards = self.state.records.shards_keyed_in(&file.image);
                store.shards.extend(shards);
            }
            let claims = self.state.claims_of(*ip, path);
            store.owners.extend(claims[0].iter().cloned());
            store.families.extend(claims[1].iter().cloned());
            taken.add_claims(&claims);
        }
        for ((_, path), entry) in self
            .state
            .lost_entries
            .range(start..)
            .take_while(|(name, _)| is_inside(name))
        {
            taken.add_claims(&entry.claims);
            let store = if let Some(before) = entry.directory {
                unsaid = unsaid.max(before);
                &mut taken
            } else {
                stores.entry(directory_of(path)).or_default()
            };
            store.shards.extend(entry.shards.iter().cloned());
            store.owners.extend(entry.owners.iter().cloned());
            store.families.extend(entry.families.iter().cloned());
        }
        for mut store in stores.into_values() {
            // A record with no shard names the shards claimed beside it.
            let nameless = store.shards.remove("");
            let claims = self
                .state
                .expand_families(name.0, store.owners.clone(), &store.families);
            // A family names its store too, also with no shard here yet.
            if store.shards.is_empty() && claims.is_empty() && store.families.is_empty() {
                unsaid = unsaid.max(if nameless {
                    Unsaid::Record
                } else {
                    Unsaid::Bytes
                });
            }
            store.owners.extend(store.shards.iter().cloned());
            // The store lost its records: each shard claimed there has
            // nothing to rebuild its copy from either.
            if nameless || !store.shards.is_empty() {
                store.shards.extend(claims);
            }
            taken.shards.extend(store.shards);
            taken.owners.extend(store.owners);
            taken.families.extend(store.families);
        }
        taken.directory = Some(unsaid);
        let says =
            unsaid == Unsaid::Record || !(taken.owners.is_empty() && taken.families.is_empty());
        says.then_some(taken)
    }

    /// Group diverged names into units: two names are in one unit when they
    /// reach one file, in the visible or the durable namespace. The units
    /// are in the order of their first name.
    fn rename_units(&self, diverged: Vec<Name>) -> Vec<Vec<Name>> {
        let files_of = |name: &Name| -> Vec<FileId> {
            [false, true]
                .into_iter()
                .filter_map(|durable| match self.namespace_entry(name, durable) {
                    NamespaceEntry::File(file_id) | NamespaceEntry::Socket(file_id) => {
                        Some(file_id)
                    }
                    NamespaceEntry::Missing | NamespaceEntry::Directory => None,
                })
                .collect()
        };
        let mut units: Vec<(Vec<FileId>, Vec<Name>)> = Vec::new();
        for name in diverged {
            let files = files_of(&name);
            let mut merged = (files.clone(), vec![name]);
            let mut index = 0;
            while index < units.len() {
                if units[index].0.iter().any(|file_id| files.contains(file_id)) {
                    let (unit_files, unit_names) = units.remove(index);
                    merged.0.extend(unit_files);
                    let mut combined = unit_names;
                    combined.append(&mut merged.1);
                    merged.1 = combined;
                } else {
                    index += 1;
                }
            }
            merged.1.sort_unstable();
            units.push(merged);
        }
        units.sort_by(|left, right| left.1.first().cmp(&right.1.first()));
        units.into_iter().map(|(_, names)| names).collect()
    }

    /// Put the durable entry back at `name`. A loss that costs nothing leaves
    /// no lost entry.
    fn roll_back_entry(&mut self, name: Name, names_stores: bool) -> RolledBack {
        let visible = self.namespace_entry(&name, false);
        let durable = self.namespace_entry(&name, true);
        let paid = self.in_lost_directory(&name);
        let taken = self.taken_with(&name);
        let holds_nothing = self.held_nothing(&name);
        let only_given_up = self.held_only_given_up(&name);
        let mut gone = LostEntry {
            was: self.kind_of(&name),
            ..LostEntry::default()
        };
        let mut given_up = false;
        if let Some(file_id) = self.state.path_to_file.get(&name) {
            // The shards its keys named: their copies lost it.
            if let Some(file) = self.state.files.get(file_id) {
                gone.shards = self.state.records.shards_keyed_in(&file.image);
                given_up = file.given_up;
            }
        }
        let is_file = |entry: &NamespaceEntry| matches!(entry, NamespaceEntry::File(_));
        if self.state.path_to_file.contains_key(&name) || is_file(&durable) {
            // Its claims name its store too, though the file that showed
            // them is gone.
            gone.claims = self.state.claims_of(name.0, &name.1);
            [gone.owners, gone.families] = gone.claims.clone();
            if !gone.shards.is_empty() {
                let claimed =
                    self.state
                        .expand_families(name.0, gone.owners.clone(), &gone.families);
                gone.shards.extend(claimed);
            }
        }
        if self.state.directories.contains(&name) {
            // The entry of the directory stands for each one lost in it.
            let inside = format!("{}/", name.1);
            self.state
                .lost_entries
                .retain(|(owner, path), _| *owner != name.0 || !path.starts_with(&inside));
        }
        self.state.path_to_file.remove(&name);
        self.state.directories.remove(&name);
        // What the disk shows for the copies it holds: an older file there
        // is damaged until rewritten, and no file there is damaged until a
        // file is there again. A store that no shard names yet loses its
        // records all the same, and so does one that names its shard only in
        // a file beside this one.
        let published = self.state.holds_copies(name.0) || self.state.is_store_of_shard(&name);
        let mut left = RolledBack::Entry;
        match durable {
            NamespaceEntry::File(file_id) => {
                let older = self.state.files.get(&file_id);
                let keyed = older.is_some_and(|file| {
                    !self.state.records.shards_keyed_in(&file.image).is_empty()
                });
                if published || keyed {
                    let is_empty =
                        older.is_some_and(|file| !file.given_up && file.image.size() == 0);
                    let replaces = is_file(&visible);
                    let costs = is_empty || (replaces && !holds_nothing);
                    let free = given_up && gone.names_no_shard();
                    let unseen = (costs && !free && !paid).then_some(gone);
                    left = RolledBack::Older(Box::new(Returned {
                        name: name.clone(),
                        file_id,
                        unseen,
                    }));
                }
                if let Some(taken) = taken.filter(|_| !paid) {
                    self.state.lost_entries.insert(name.clone(), taken);
                }
                self.state.path_to_file.insert(name, file_id);
            }
            NamespaceEntry::Directory => {
                self.state.directories.insert(name);
            }
            NamespaceEntry::Missing | NamespaceEntry::Socket(_) => {
                if let NamespaceEntry::Socket(file_id) = durable {
                    self.state.path_to_file.insert(name.clone(), file_id);
                }
                let had_bytes =
                    matches!(visible, NamespaceEntry::File(_) | NamespaceEntry::Directory);
                if had_bytes && !paid {
                    gone.empty = holds_nothing;
                    if holds_nothing && names_stores {
                        left = RolledBack::Blank;
                    } else if !(only_given_up || given_up && gone.names_no_shard()) {
                        self.state.lost_entries.insert(name, taken.unwrap_or(gone));
                    }
                }
            }
        }
        left
    }

    fn namespace_entry(&self, name: &Name, durable: bool) -> NamespaceEntry {
        let (files, directories) = if durable {
            (&self.state.durable_paths, &self.state.durable_directories)
        } else {
            (&self.state.path_to_file, &*self.state.directories)
        };
        if let Some(file_id) = files.get(name) {
            if self.state.sockets.contains_key(file_id) {
                NamespaceEntry::Socket(*file_id)
            } else {
                NamespaceEntry::File(*file_id)
            }
        } else if directories.contains(name) {
            NamespaceEntry::Directory
        } else {
            NamespaceEntry::Missing
        }
    }

    /// A synced child entry cannot survive when its parent directory's own
    /// name was lost. Prune directories from the top down, then file names.
    fn prune_entries_without_parents(&mut self, ip: IpAddr) {
        let names: Vec<Name> = self
            .state
            .directories
            .iter()
            .filter(|(owner, _)| *owner == ip)
            .cloned()
            .collect();
        for name in names {
            if !self.is_directory(ip, parent_directory(&name.1)) {
                self.state.directories.remove(&name);
            }
        }
        let orphaned: Vec<Name> = self
            .state
            .path_to_file
            .keys()
            .filter(|(owner, path)| *owner == ip && !self.is_directory(ip, parent_directory(path)))
            .cloned()
            .collect();
        for name in orphaned {
            self.state.path_to_file.remove(&name);
        }
    }

    /// Give each surviving image a stable fault coordinate after namespace
    /// rollback. Rare per-name outcomes can leave old and new rename aliases
    /// pointing to one image; the first surviving name in lexical order wins.
    /// An image with no surviving name keeps its last coordinate until the
    /// crash oracle has examined its bytes and it is discarded.
    fn refresh_file_paths(&mut self, ip: IpAddr) {
        let mut canonical = BTreeMap::<FileId, String>::new();
        for ((owner, path), file_id) in self.state.path_to_file.iter() {
            if *owner == ip {
                canonical.entry(*file_id).or_insert_with(|| path.clone());
            }
        }
        for (file_id, path) in canonical {
            if let Some(file) = self.state.files.get_mut(&file_id) {
                file.path = path;
            }
        }
    }

    /// Forget this process's images after the byte-crash oracle has checked
    /// even those whose last name was lost in the namespace crash.
    pub(super) fn collect_unreachable_files(&mut self, ip: IpAddr) {
        // Contents no surviving name reaches are gone with the name.
        let linked: Vec<FileId> = self
            .state
            .path_to_file
            .values()
            .chain(self.state.durable_paths.values())
            .copied()
            .collect();
        self.state
            .files
            .retain(|file_id, file| file.owner_ip != ip || linked.contains(file_id));
        self.state
            .sockets
            .retain(|file_id, owner| *owner != ip || linked.contains(file_id));
    }
}

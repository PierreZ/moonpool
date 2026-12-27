//! Writes that the code calls one unit (`moonpool_buggify::record::unit`).
//!
//! A journal writes a batch in two files: the entries, then the hints. An
//! open reads both and must decide whether the last batch was acknowledged.
//! When the end of a boot leaves a part of the batch torn, damage in the
//! other file looks like a second fault in an acknowledged batch, and even a
//! store that repairs nothing refuses to open. The keys do not show each
//! such tear: the batch may hold no record (a tombstone), or its entries may
//! be whole and its hints torn. So the disk follows the bytes of each unit
//! until all of them are durable, or until a later record fences the unit
//! ([`end_fenced_units`](StorageState::end_fenced_units)).
//!
//! The files of a unit stay linked after it
//! ([`linked_files`](StorageState::linked_files)), because an open reads them
//! together: wrong bytes in both cost the copy.
//!
//! A part of which nothing is there says that the batch was not finished,
//! so only a part that is there in part has a price. The price is on the
//! bytes from the start of the unit to the end of the other file: an open
//! reads there whether anything was written after the last whole batch.
//!
//! Before a batch, the code grows a file with zeros
//! (`moonpool_buggify::record::grow`). Such a growth is a unit too, with
//! another price: only garbage in the zeros costs, and only beside damage on
//! the bytes that the code names, because the zeros say nothing else.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::ops::Range;
use std::sync::Arc;

use super::kept::Versioned;
use super::records::{directory_of, subtract};
use super::state::{FileId, HandleId, PendingOpType, StorageState};
use crate::storage::faults::normalize_path;

/// The bytes of a sector.
const SECTOR: u64 = crate::storage::SECTOR_SIZE as u64;

/// The bytes of a unit in one file.
#[derive(Debug, Clone)]
struct Part {
    path: Arc<str>,
    bytes: Range<u64>,
    /// The bytes that hold no write of the unit.
    missing: Vec<Range<u64>>,
}

impl Part {
    /// Whether no write of the part is there.
    fn is_absent(&self) -> bool {
        let there = self
            .missing
            .iter()
            .fold(vec![self.bytes.clone()], |there, gap| {
                there.iter().flat_map(|run| subtract(run, gap)).collect()
            });
        there.is_empty()
    }

    fn meets(&self, bytes: &Range<u64>) -> bool {
        self.bytes.start < bytes.end && bytes.start < self.bytes.end
    }

    /// Leave out the bytes past `size`, when some of the part is before it.
    fn end_at(&mut self, size: u64) {
        if self.bytes.start < size {
            self.bytes.end = self.bytes.end.min(size);
        }
    }

    /// The bytes of the part in `sector`.
    fn in_sector(&self, sector: u64) -> Range<u64> {
        self.bytes.start.max(sector * SECTOR)..self.bytes.end.min((sector + 1) * SECTOR)
    }

    fn sectors(&self) -> Range<u64> {
        self.bytes.start / SECTOR..self.bytes.end.div_ceil(SECTOR)
    }
}

/// One unit of writes.
#[derive(Debug, Clone)]
pub(crate) struct Unit {
    owner: IpAddr,
    /// The parts of a batch, or the zeros of a growth and then the bytes
    /// that must be sound beside garbage in them.
    parts: Vec<Part>,
    /// The unit is a growth.
    grows: bool,
    /// The number of the next file: when the code declared the unit, and
    /// then when it left it.
    next: FileId,
    /// The code writes no more of it: its boot ended, a write of it failed
    /// or was taken back, or its file closed.
    left: bool,
}

impl Unit {
    /// The parts that cost something when they are torn.
    fn written(&self) -> &[Part] {
        if self.grows {
            &self.parts[..1]
        } else {
            &self.parts
        }
    }

    /// The bytes of `part` where damage costs beside another torn part. An
    /// open reads a torn batch to the end of the file.
    fn exposed_in(&self, part: &Part) -> Range<u64> {
        if self.grows {
            part.bytes.clone()
        } else {
            part.bytes.start..u64::MAX
        }
    }

    /// Whether the unit is on the disk of `ip`.
    pub(super) fn is_of(&self, ip: IpAddr) -> bool {
        self.owner == ip
    }

    fn leave(&mut self, next: FileId) {
        if !self.left {
            self.left = true;
            self.next = next;
        }
    }
}

impl StorageState {
    /// The code of `owner` writes `locations` next, as one unit, and reads
    /// their files together from now on ([`Self::linked_files`]). A unit
    /// still being written on the same bytes is over, and so is one in the
    /// same files that never put a byte there (the code cut it away). A part
    /// that the code keeps ([`moonpool_buggify::record::Location::kept`]) is
    /// whole, in the earlier units on it too: the code read it. Their other
    /// parts stay as they are until a write lands there.
    pub(crate) fn declare_unit(
        &mut self,
        owner: IpAddr,
        locations: &[moonpool_buggify::record::Location],
    ) {
        self.follow_unit(owner, locations.iter(), false);
    }

    /// The code of `owner` writes `zeros` next, and garbage there costs its
    /// copy together with damage at `beside`. It replaces a unit as
    /// [`declare_unit`](Self::declare_unit) does.
    pub(crate) fn declare_growth(
        &mut self,
        owner: IpAddr,
        zeros: &moonpool_buggify::record::Location,
        beside: &moonpool_buggify::record::Location,
    ) {
        if !zeros.bytes.is_empty() {
            self.follow_unit(owner, [zeros, beside].into_iter(), true);
        }
    }

    fn follow_unit<'a>(
        &mut self,
        owner: IpAddr,
        locations: impl Iterator<Item = &'a moonpool_buggify::record::Location>,
        grows: bool,
    ) {
        let mut parts = Vec::new();
        for at in locations.filter(|at| !at.bytes.is_empty()) {
            let mut part = Part {
                path: normalize_path(&at.path).into(),
                bytes: at.bytes.clone(),
                missing: Vec::new(),
            };
            if at.kept {
                self.keep_part(owner, &mut part);
            } else {
                part.missing.push(at.bytes.clone());
            }
            parts.push(part);
        }
        let files: Vec<Arc<str>> = parts.iter().map(|part| Arc::clone(&part.path)).collect();
        let link = (owner, files);
        if !self.linked.contains(&link) {
            self.linked.insert(link);
        }
        let mut units = std::mem::take(&mut self.units);
        units.retain(|unit| {
            let over = unit.owner == owner
                && !unit.left
                && unit.parts.iter().any(|old| {
                    let mut new = parts.iter().filter(|new| new.path == old.path);
                    new.any(|new| new.meets(&old.bytes) || !self.holds_any(unit))
                });
            !over
        });
        let next = FileId(self.next_file_id);
        units.push(Versioned::from(Unit {
            owner,
            parts,
            grows,
            next,
            left: false,
        }));
        self.units = units;
    }

    /// The code of `owner` read `kept` whole and writes no more of it: what
    /// an earlier unit misses there is no tear, and what a crash left in its
    /// whole sectors is no garbage. A file that ends inside `kept` lost only
    /// bytes that the code does not need (a padding): they are no part of a
    /// unit from now on, so no later crash takes them again
    /// ([`Self::clip_units`]).
    fn keep_part(&mut self, owner: IpAddr, kept: &mut Part) {
        let name = (owner, kept.path.to_string());
        let Some(file_id) = self.path_to_file.get(&name).copied() else {
            return;
        };
        self.unit_bytes_landed(file_id, &kept.bytes);
        let Some(file) = self.files.get_mut(&file_id) else {
            return;
        };
        let sectors = kept.bytes.start.div_ceil(SECTOR)..kept.bytes.end / SECTOR;
        file.garbage.retain(|sector, _| !sectors.contains(sector));
        let size = file.image.size();
        self.on_parts_in(file_id, |unit, at| {
            let part = &mut unit.parts[at];
            if part.bytes.end <= kept.bytes.end {
                part.end_at(size);
            }
        });
        kept.end_at(size);
    }

    /// Whether something of `unit` is on the disk or on its way there.
    fn holds_any(&self, unit: &Unit) -> bool {
        unit.parts.iter().any(|part| {
            !part.is_absent() || self.is_volatile(unit, part) || self.is_garbage(unit, part)
        })
    }

    /// A write put `moved` in the file `file_id`, or the code read these bytes
    /// whole and keeps them.
    pub(super) fn unit_bytes_landed(&mut self, file_id: FileId, moved: &Range<u64>) {
        self.on_parts_in(file_id, |unit, at| {
            let part = &mut unit.parts[at];
            part.missing = part
                .missing
                .iter()
                .flat_map(|gap| subtract(gap, moved))
                .collect();
        });
    }

    /// The device took back `sectors` of the file `file_id`.
    pub(super) fn unit_bytes_taken(&mut self, file_id: FileId, sectors: &BTreeSet<u64>) {
        let next = FileId(self.next_file_id);
        self.on_parts_in(file_id, |unit, at| {
            let part = &mut unit.parts[at];
            let taken: Vec<u64> = sectors.range(part.sectors()).copied().collect();
            if taken.is_empty() {
                return;
            }
            let bytes: Vec<Range<u64>> = taken.iter().map(|at| part.in_sector(*at)).collect();
            part.missing.extend(bytes);
            unit.leave(next);
        });
    }

    /// The length of the file `file_id` is durable: what a unit had past it
    /// is gone.
    pub(super) fn clip_units(&mut self, file_id: FileId) {
        let Some(size) = self.files.get(&file_id).map(|file| file.image.size()) else {
            return;
        };
        self.on_parts_in(file_id, |unit, at| {
            let part = &mut unit.parts[at];
            if part.bytes.end > size {
                part.missing
                    .push(part.bytes.start.max(size)..part.bytes.end);
            }
        });
    }

    /// Call `change` for each unit with a part in the file `file_id`, with
    /// the index of the part.
    fn on_parts_in(&mut self, file_id: FileId, mut change: impl FnMut(&mut Unit, usize)) {
        if self.units.is_empty() {
            return;
        }
        let Some(file) = self.files.get(&file_id) else {
            return;
        };
        let (owner, path) = (file.owner_ip, normalize_path(&file.path));
        for unit in &mut self.units {
            // A file made after the unit was left only took the name.
            if unit.owner != owner || (unit.left && file_id >= unit.next) {
                continue;
            }
            if let Some(at) = unit.parts.iter().position(|part| *part.path == *path) {
                change(unit, at);
            }
        }
    }

    /// The disk refused a write of `owner` in `bytes` of `path`.
    pub(super) fn unit_refused(&mut self, owner: IpAddr, path: &str, bytes: &Range<u64>) {
        let path = normalize_path(path);
        self.leave_units(|unit| {
            unit.owner == owner
                && unit
                    .parts
                    .iter()
                    .any(|part| *part.path == *path && part.meets(bytes))
        });
    }

    /// The program closed `handle_id`: a unit it was still writing there is
    /// over (a commit whose future was dropped halfway).
    pub(super) fn unit_file_closed(&mut self, handle_id: HandleId) {
        let file = self
            .handles
            .get(&handle_id)
            .and_then(|handle| self.files.get(&handle.file_id));
        if let Some((owner, path)) = file.map(|file| (file.owner_ip, normalize_path(&file.path))) {
            self.leave_units(|unit| {
                unit.owner == owner && unit.parts.iter().any(|part| *part.path == *path)
            });
        }
    }

    /// The boot of `owner` ends: it writes no more of its units.
    pub(super) fn leave_units_of(&mut self, owner: IpAddr) {
        self.leave_units(|unit| unit.owner == owner);
    }

    fn leave_units(&mut self, of: impl Fn(&Unit) -> bool) {
        let next = FileId(self.next_file_id);
        for unit in self.units.iter_mut().filter(|unit| of(unit)) {
            unit.leave(next);
        }
    }

    /// Forget the units of `owner` that can cost nothing any more: durable
    /// and whole, left with nothing on the disk, or in files that are gone.
    pub(super) fn settle_units(&mut self, owner: IpAddr) {
        let mut units = std::mem::take(&mut self.units);
        units.retain(|unit| {
            unit.owner != owner
                || (unit.parts.iter().any(|part| self.is_named(unit, part))
                    && (!unit.left || self.holds_any(unit))
                    && unit.written().iter().any(|part| {
                        !(part.missing.is_empty() || unit.grows && unit.left)
                            || self.is_garbage(unit, part)
                            || self.is_volatile(unit, part)
                    }))
        });
        self.units = units;
        self.unlink_gone(owner);
    }

    /// Forget the links of `owner` whose files are all gone. Only a change of
    /// the names or of the links can end one, and each sync asks, so the
    /// links are read again only after such a change.
    fn unlink_gone(&mut self, owner: IpAddr) {
        let version = |state: &Self| {
            [
                state.path_to_file.version(),
                state.durable_paths.version(),
                state.linked.version(),
            ]
        };
        if self.links_read.get(&owner) == Some(&version(self)) {
            if self.kept.is_checked() {
                let gone = self.gone_links(owner);
                assert!(
                    gone.is_empty(),
                    "the kept links of {owner} are old: {gone:?}"
                );
            }
            return;
        }
        for link in &self.gone_links(owner) {
            self.linked.remove(link);
        }
        self.links_read.insert(owner, version(self));
    }

    /// The links of `owner` whose files are all gone.
    fn gone_links(&self, owner: IpAddr) -> Vec<(IpAddr, Vec<Arc<str>>)> {
        // The first file of nearly every link has its name. The links and the
        // names stand in the same order, so one walk over both finds it.
        let mut names = self.names_from(owner).map(|(name, _)| &**name).peekable();
        let mut is_first_there = |files: &[Arc<str>]| {
            files.first().is_some_and(|first| {
                while names.next_if(|name| *name < &**first).is_some() {}
                names.peek().is_some_and(|name| *name == &**first)
            })
        };
        self.linked
            .iter()
            .filter(|(ip, files)| {
                *ip == owner
                    && !is_first_there(files)
                    && !files.iter().any(|path| {
                        let name = (owner, path.to_string());
                        self.path_to_file.contains_key(&name)
                            || self.durable_paths.contains_key(&name)
                    })
            })
            .cloned()
            .collect()
    }

    /// The disk of `ip` is empty: nothing is left of its units.
    pub(super) fn wipe_units(&mut self, ip: IpAddr) {
        self.units.retain(|unit| unit.owner != ip);
        self.linked.retain(|(owner, _)| *owner != ip);
    }

    /// The files of `owner` that the code reads together, because a unit
    /// spans them.
    pub(super) fn linked_files(&self, owner: IpAddr) -> Vec<BTreeSet<Arc<str>>> {
        self.linked
            .iter()
            .filter(|(ip, _)| *ip == owner)
            .map(|(_, files)| files.iter().cloned().collect())
            .collect()
    }

    /// Whether `part` of `unit` holds garbage from a crash. A write over it
    /// that is not durable makes the part volatile ([`Self::is_volatile`]).
    fn is_garbage(&self, unit: &Unit, part: &Part) -> bool {
        self.file_of(unit, part)
            .and_then(|file_id| self.files.get(&file_id))
            .is_some_and(|file| {
                let end = file.image.size();
                let mut garbage = file.garbage.range(part.sectors());
                garbage.any(|(sector, rewritten)| !rewritten && sector * SECTOR < end)
            })
    }

    /// Whether some of `part` of `unit` is there, and not all of it. Zeros
    /// that a growth put there in part read as no growth.
    fn is_torn(&self, unit: &Unit, part: &Part) -> bool {
        self.is_garbage(unit, part) || !(unit.grows || part.missing.is_empty() || part.is_absent())
    }

    /// Whether the file of `part` has a name, now or after a crash.
    fn is_named(&self, unit: &Unit, part: &Part) -> bool {
        let name = (unit.owner, part.path.to_string());
        [&self.path_to_file, &self.durable_paths]
            .iter()
            .any(|names| {
                names
                    .get(&name)
                    .is_some_and(|file_id| !unit.left || *file_id < unit.next)
            })
    }

    /// The file of `part` of `unit` as it is now, unless another file took
    /// its name after the unit was left.
    fn file_of(&self, unit: &Unit, part: &Part) -> Option<FileId> {
        self.path_to_file
            .get(&(unit.owner, part.path.to_string()))
            .copied()
            .filter(|file_id| !unit.left || *file_id < unit.next)
    }

    /// Whether a crash can take back bytes of `part` of `unit`.
    fn is_volatile(&self, unit: &Unit, part: &Part) -> bool {
        self.file_of(unit, part)
            .and_then(|file_id| self.files.get(&file_id))
            .is_some_and(|file| {
                let mut sectors = part.sectors();
                sectors.any(|sector| file.image.is_dirty(sector))
            })
    }

    /// Whether a write in flight may still put bytes of `part` there before
    /// the boot ends. With a `crash` any write can be torn then, and with no
    /// crash only a short one.
    fn may_land(&self, unit: &Unit, part: &Part, crash: bool) -> bool {
        self.pending_ops.values().any(|op| {
            op.owner_ip == unit.owner
                && op.op_type == PendingOpType::Write
                && (crash || !op.rest.is_empty())
                && part.meets(&(op.offset..op.offset.saturating_add(op.len as u64)))
                && self
                    .files
                    .get(&op.file_id)
                    .is_some_and(|file| normalize_path(&file.path) == *part.path)
        })
    }

    /// Where wrong bytes cost a store of `owner` that repairs nothing,
    /// because of a unit: in each file beside a part that is torn, on the
    /// bytes of [`Unit::exposed_in`]. A unit still being written counts only
    /// when the boot `ends`, and with a `crash` also a part that the crash
    /// can tear.
    pub(super) fn exposed_by_units(
        &self,
        owner: IpAddr,
        ends: bool,
        crash: bool,
    ) -> BTreeMap<Arc<str>, Vec<Range<u64>>> {
        let mut exposed: BTreeMap<Arc<str>, Vec<Range<u64>>> = BTreeMap::new();
        for unit in self.units.iter().filter(|unit| unit.owner == owner) {
            for torn in unit.written() {
                let costs = (self.is_torn(unit, torn) && (unit.left || ends))
                    || (crash && self.is_volatile(unit, torn))
                    // A growth cut with no crash leaves zeros, in part.
                    || (ends
                        && !unit.left
                        && (crash || !unit.grows)
                        && self.may_land(unit, torn, crash));
                if !costs || self.file_of(unit, torn).is_none() {
                    continue;
                }
                for part in unit.parts.iter().filter(|part| part.path != torn.path) {
                    if self.file_of(unit, part).is_none() {
                        continue;
                    }
                    let within = exposed.entry(Arc::clone(&part.path)).or_default();
                    within.push(unit.exposed_in(part));
                }
            }
        }
        exposed
    }

    /// Forget the units of `owner` that a later record fenced, as
    /// [`end_fenced_cuts`](Self::end_fenced_cuts) does for a cut record.
    pub(super) fn end_fenced_units(&mut self, owner: IpAddr) {
        let mut units = std::mem::take(&mut self.units);
        units.retain(|unit| {
            let mut parts = unit.parts.iter();
            unit.owner != owner
                || !parts.any(|part| self.is_fenced(owner, directory_of(&part.path), unit.next))
        });
        self.units = units;
        self.settle_units(owner);
    }
}

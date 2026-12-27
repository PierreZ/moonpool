//! The price of a fault against an oracle that tries every case.
//!
//! A small world: three machines, two shards (one with two stores on each
//! machine), three identifiers. A random
//! program declares records with `record!` and writes them (sometimes only
//! some locations land, and some writes fail; some records hold others too),
//! rewrites sectors with no key, damages sectors out of band, and in some runs
//! cuts the end of a file away. After each step, every candidate fault (one damaged sector,
//! or one file taken away) on every machine is judged twice: by the
//! simulator ([`StorageState::fault_allowed`]) and by a plain model of the
//! five rules of `record!` that shares no code with it, one key and one
//! damage flag for each sector. The two answers must agree on every case.
//!
//! The sectors that a file may lose together are checked too, against
//! a walk that asks for one sector at a time.
//!
//! Many seeds are judged; no seed is pinned.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::net::IpAddr;
use std::ops::Range;

use moonpool_buggify::record::Stands;
use moonpool_buggify::shard::Keep;
use moonpool_core::{OpenOptions, StorageFile, StorageProvider};

use super::records::Hypothesis;
use crate::SimWorld;
use crate::storage::EioTarget;

const SECTOR: u64 = crate::storage::SECTOR_SIZE as u64;
const SECTORS: u64 = 6;
const MACHINES: usize = 3;
const IDS: u64 = 3;
const STEPS: usize = 40;
/// The steps of a program that cuts files: each one does more, and a step
/// costs more the longer the program is.
const STEPS_WITH_CUTS: usize = 24;
/// The files of each machine: shard `s` keeps its records in two stores,
/// `a/x` (which shares its directory with `a/z`) and `c/w`; shard `t` keeps
/// its records in `b/y`.
const FILES: [&str; 4] = ["a/x", "a/z", "b/y", "c/w"];

/// A small seeded random stream (`SplitMix64`), private to the test.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

fn ip(m: usize) -> IpAddr {
    IpAddr::from([10, 0, 1, u8::try_from(m + 1).expect("few machines")])
}

/// The directory of a path, as the rules group stores.
fn dir(path: &str) -> &str {
    path.rfind('/').map_or("", |at| &path[..at])
}

// ---------------------------------------------------------------------------
// The model: per machine, one key and one damage flag for each sector.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Decl {
    shard: &'static str,
    id: u64,
    /// `(path, sector)` of each location.
    locations: Vec<(&'static str, u64)>,
    /// The machine that declared it.
    m: usize,
    /// The other records that it holds too.
    stands: Range<u64>,
}

#[derive(Debug, Clone, Default)]
struct Disk {
    /// `(path, sector)` -> `(declaration, location)`.
    keys: BTreeMap<(&'static str, u64), (usize, usize)>,
    damaged: BTreeSet<(&'static str, u64)>,
    /// `(declaration, location)` not landed yet, in the order of the calls.
    pending: Vec<(usize, usize)>,
    /// `(declaration, location)` whose key the code took off: a write over
    /// it, or a new declaration of the same record that adopted it.
    retired: BTreeSet<(usize, usize)>,
    /// `(declaration, location)` that adopted its sector and keeps its key
    /// at the machine's next write that lands there.
    adopted: Vec<(usize, usize)>,
    /// `(declaration, location)` whose bytes a later declaration took before
    /// they landed: the code never writes them, and does not hold the record
    /// there. It never held it either, so an older copy still counts.
    overtaken: BTreeSet<(usize, usize)>,
    /// `(declaration, location)` that carried its key at one time.
    landed: BTreeSet<(usize, usize)>,
}

/// What a disk shows, in the model's words.
#[derive(Debug, Default, PartialEq, Eq)]
struct View {
    machine: bool,
    whole: BTreeSet<&'static str>,
    /// Among `whole`, the shards with two bad locations of one declaration:
    /// the code has nothing to rebuild such a copy from.
    ruined: BTreeSet<&'static str>,
    /// The shards some disk showed a key of, with no key on this one: the
    /// copy holds nothing of the shard.
    empty: BTreeSet<&'static str>,
    damaged: BTreeSet<(&'static str, u64)>,
}

impl View {
    /// Whether the copy can come back from what the disk holds.
    fn heals(&self, shard: &str) -> bool {
        !self.empty.contains(shard) && !self.ruined.contains(shard)
    }

    fn lost(&self, shard: &str, id: Option<u64>) -> bool {
        self.machine
            || self.whole.contains(shard)
            || self.empty.contains(shard)
            || id.is_some_and(|id| self.damaged.iter().any(|(s, i)| *s == shard && *i == id))
    }
}

/// A candidate fault on one disk.
#[derive(Debug, Clone, Copy)]
enum Candidate {
    Sector(&'static str, u64),
    File(&'static str),
}

impl Candidate {
    fn hypothesis(self) -> Hypothesis {
        match self {
            Self::Sector(path, sector) => {
                Hypothesis::damage(path, sector * SECTOR..(sector + 1) * SECTOR)
            }
            Self::File(path) => Hypothesis {
                damage: vec![(path.to_string(), 0..u64::MAX)],
                lost: vec![path.to_string()],
                ..Hypothesis::default()
            },
        }
    }
}

fn view(
    decls: &[Decl],
    disk: &Disk,
    keyed: &BTreeSet<&'static str>,
    fault: Option<Candidate>,
) -> View {
    let damaged = |path: &'static str, sector: u64| {
        disk.damaged.contains(&(path, sector))
            || match fault {
                Some(Candidate::Sector(p, s)) => p == path && s == sector,
                Some(Candidate::File(p)) => p == path,
                None => false,
            }
    };
    let mut out = View {
        empty: keyed
            .iter()
            .copied()
            .filter(|shard| !disk.keys.values().any(|(n, _)| decls[*n].shard == *shard))
            .collect(),
        ..View::default()
    };
    let mut keyed_dirs: BTreeMap<&str, BTreeSet<&'static str>> = BTreeMap::new();
    let mut bare: BTreeSet<&str> = BTreeSet::new();
    if let Some(Candidate::File(path)) = fault {
        bare.insert(dir(path));
    }
    for path in FILES {
        for sector in 0..SECTORS {
            match disk.keys.get(&(path, sector)) {
                Some((number, _)) => {
                    keyed_dirs
                        .entry(dir(path))
                        .or_default()
                        .insert(decls[*number].shard);
                }
                None if damaged(path, sector) => {
                    bare.insert(dir(path));
                }
                None => {}
            }
        }
    }
    for directory in bare {
        match keyed_dirs.get(directory) {
            Some(shards) => out.whole.extend(shards),
            None => out.machine = true,
        }
    }
    let mut copies: BTreeMap<(&str, &str, u64), (usize, bool)> = BTreeMap::new();
    for (number, decl) in decls.iter().enumerate() {
        let carried: Vec<bool> = decl
            .locations
            .iter()
            .enumerate()
            .map(|(index, at)| disk.keys.get(at) == Some(&(number, index)))
            .collect();
        if !carried.iter().any(|c| *c) {
            continue;
        }
        let writing = disk.pending.iter().any(|(n, _)| *n == number);
        let bad = decl
            .locations
            .iter()
            .zip(&carried)
            .enumerate()
            .filter(|(index, ((path, sector), carried))| {
                // Damage counts where the record has its key. A location that
                // did not land is bad on its own.
                let at = (number, *index);
                let gone = disk.retired.contains(&at) || disk.overtaken.contains(&at);
                (**carried && damaged(path, *sector)) || !(**carried || writing || gone)
            })
            .count();
        if bad >= 2 {
            out.whole.insert(decl.shard);
            out.ruined.insert(decl.shard);
        }
        let complete = carried.iter().all(|c| *c);
        // The code deletes a record only where it wrote all of it one time.
        let whole = (0..carried.len()).all(|index| disk.landed.contains(&(number, index)));
        let mut parts = carried.iter().enumerate();
        let removed =
            whole && parts.any(|(index, c)| !*c && disk.retired.contains(&(number, index)));
        let any_hurt = decl
            .locations
            .iter()
            .zip(&carried)
            .any(|((path, sector), carried)| *carried && damaged(path, *sector));
        if complete || removed || (writing && any_hurt) {
            let hurt = (complete || writing) && any_hurt;
            let store = dir(decl.locations[0].0);
            let slot = copies
                .entry((decl.shard, store, decl.id))
                .or_insert((number, hurt));
            if number >= slot.0 {
                *slot = (number, hurt);
            }
        }
    }
    for ((shard, _, id), (number, hurt)) in copies {
        if hurt {
            out.damaged.insert((shard, id));
            let held = decls[number].stands.clone();
            out.damaged.extend(held.map(|id| (shard, id)));
        }
    }
    out
}

/// The shards, their members and what they keep.
fn shards() -> [(&'static str, Vec<usize>, Keep); 2] {
    [
        ("s", vec![0, 1, 2], Keep::Majority),
        ("t", vec![0, 1], Keep::AtLeast(1)),
    ]
}

/// Whether the model allows `fault` on machine `m`.
fn oracle_allows(
    decls: &[Decl],
    disks: &[Disk],
    keyed: &BTreeSet<&'static str>,
    m: usize,
    fault: Candidate,
) -> bool {
    let now: Vec<View> = disks
        .iter()
        .map(|disk| view(decls, disk, keyed, None))
        .collect();
    let after = view(decls, &disks[m], keyed, Some(fault));
    for (shard, members, keep) in shards() {
        if !members.contains(&m) {
            continue;
        }
        let whole_now = now[m].lost(shard, None);
        let whole_after = !whole_now && after.lost(shard, None);
        for id in std::iter::once(None).chain((0..IDS).map(Some)) {
            // A record counts on its own even on a copy lost whole: the
            // copy can come back with the record damaged.
            let (before, lost_after) = match id {
                None => (whole_now, after.lost(shard, None)),
                Some(id) => (
                    now[m].damaged.contains(&(shard, id)),
                    whole_after || after.damaged.contains(&(shard, id)),
                ),
            };
            if before || !lost_after {
                continue;
            }
            let others = members
                .iter()
                .filter(|member| **member != m && !now[**member].lost(shard, id))
                .count();
            if others < keep.needs(members.len()) {
                return false;
            }
        }
    }
    // More damage on a machine whose copy is damaged whole costs that copy
    // nothing new, but the copy must still heal: the other copies that can
    // heal (not empty, not ruined) keep the rule.
    for (shard, members, keep) in shards() {
        let damaged_whole = now[m].machine || now[m].whole.contains(shard);
        if !members.contains(&m) || !damaged_whole || !now[m].heals(shard) {
            continue;
        }
        let healers = members
            .iter()
            .filter(|member| **member != m && now[**member].heals(shard))
            .count();
        if healers < keep.needs(members.len()) {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// The simulator side.
// ---------------------------------------------------------------------------

fn world(seed: u64) -> SimWorld {
    let mut sim = SimWorld::new_with_seed(seed);
    sim.set_storage_config(crate::StorageConfiguration::fast_local());
    let machines: Vec<IpAddr> = (0..MACHINES).map(ip).collect();
    let _shards = sim.install_shard_book(&machines);
    for (shard, members, keep) in shards() {
        moonpool_buggify::shard!(
            shard,
            keep = keep,
            members = members.iter().map(|m| ip(*m).to_string())
        );
    }
    for m in 0..MACHINES {
        let provider = sim.storage_provider(ip(m));
        crate::executor::Executor::new(seed).block_on(sim.drive(async move {
            provider.create_dir_all("a").await.expect("dir a");
            provider.create_dir_all("b").await.expect("dir b");
            provider.create_dir_all("c").await.expect("dir c");
            for path in FILES {
                let file = provider
                    .open(path, OpenOptions::create_write())
                    .await
                    .expect("open");
                file.write_at(
                    0,
                    &vec![0; usize::try_from(SECTORS * SECTOR).expect("small")],
                )
                .await
                .expect("fill");
                file.sync_all().await.expect("sync");
            }
            provider.sync_dir("a").await.expect("sync a");
            provider.sync_dir("b").await.expect("sync b");
            provider.sync_dir("c").await.expect("sync c");
        }));
    }
    sim
}

/// What one owned task of a machine declares before its writes.
type Declared = Option<(&'static str, u64, Vec<(&'static str, Range<u64>)>, Stands)>;

/// On machine `m`, in a task the machine owns: declare `record` (if any),
/// then make each of `writes` with its own write, and sync: the out-of-band
/// damage strikes the durable bytes.
fn write(sim: &mut SimWorld, m: usize, record: Declared, writes: Vec<Write>) {
    let provider = sim.storage_provider(ip(m));
    let mut pending = Some(writer(sim.downgrade(), ip(m), provider, record, writes));
    let mut task = None;
    let mut polls = 0_u32;
    crate::executor::Executor::new(0)
        .block_on(std::future::poll_fn(|context| {
            // The writer runs as its own task, so the world is stepped here
            // and the driver polled again until the writer is done.
            let handle = task.get_or_insert_with(|| {
                let job = pending.take().expect("spawned once");
                crate::executor::spawn_owned("writer", ip(m), job)
            });
            if let std::task::Poll::Ready(done) = std::pin::Pin::new(handle).poll(context) {
                return std::task::Poll::Ready(done);
            }
            polls += 1;
            assert!(polls < 1_000_000, "the writer never ends");
            if sim.has_pending_events() {
                sim.step();
            }
            context.waker().wake_by_ref();
            std::task::Poll::Pending
        }))
        .expect("the writer ends");
}

/// A write of one sector of a file: whether the disk takes it, or answers
/// with an I/O error.
#[derive(Debug, Clone, Copy)]
struct Write {
    path: &'static str,
    sector: u64,
    lands: bool,
}

async fn writer(
    world: crate::sim::WeakSimWorld,
    machine: IpAddr,
    provider: crate::SimStorageProvider,
    record: Declared,
    writes: Vec<Write>,
) {
    let world = || world.upgrade().expect("the world runs");
    if let Some((shard, id, locations, stands)) = record {
        moonpool_buggify::record!(shard, id, locations, stands = stands);
    }
    for Write {
        path,
        sector,
        lands,
    } in writes
    {
        let file = provider
            .open(path, OpenOptions::read_write())
            .await
            .expect("open");
        if !lands {
            world()
                .fail_process_file_with_eio(machine, path, sector..sector + 1, EioTarget::Write)
                .expect("the file is there");
        }
        let done = file
            .write_at(sector * SECTOR, &[7; crate::storage::SECTOR_SIZE])
            .await;
        assert_eq!(done.is_ok(), lands, "{path} sector {sector}");
        if !lands {
            world()
                .clear_process_file_eio(machine, path, EioTarget::Write)
                .expect("the file is there");
        }
        file.sync_all().await.expect("sync");
    }
}

/// The model's side of a write of one sector that lands (one that fails
/// changes nothing): the last declaration that
/// covers it takes it, one that waits for a write or one that adopted the
/// sector. The earlier ones are overtaken, and the sector's damage is gone.
fn model_write(disk: &mut Disk, decls: &[Decl], path: &'static str, sector: u64) {
    disk.damaged.remove(&(path, sector));
    let covers =
        |(number, index): &(usize, usize)| decls[*number].locations[*index] == (path, sector);
    let winner = disk.pending.iter().rev().copied().find(covers);
    let adopted = disk.adopted.iter().rev().copied().find(covers);
    disk.adopted.retain(|at| !covers(at));
    let new = winner.max(adopted);
    if let Some(old) = disk.keys.get(&(path, sector)).copied()
        && Some(old) != new
    {
        disk.retired.insert(old);
    }
    match new {
        Some(at) => {
            disk.keys.insert((path, sector), at);
            disk.landed.insert(at);
            // The winner lands; an earlier declaration of the same sector is
            // overtaken, and no later write lands it.
            let covering = disk.pending.iter().copied().filter(covers);
            disk.overtaken.extend(covering.filter(|other| *other != at));
            disk.pending.retain(|at| !covers(at));
        }
        None => {
            disk.keys.remove(&(path, sector));
        }
    }
}

/// The records that a new declaration of the record `id` of `shard` holds
/// too, in the store of the file `home` on machine `m`: those it names, or
/// those of the last copy there that waits for no write and has a key on the
/// disk. No declaration of the test keeps a location (`Location::kept`).
fn model_stands(
    disk: &Disk,
    decls: &[Decl],
    (m, shard, home, id): (usize, &str, &str, u64),
    stands: &Stands,
) -> Range<u64> {
    match stands {
        Stands::Itself => 0..0,
        Stands::For(ids) => ids.clone(),
        Stands::AsBefore => decls
            .iter()
            .enumerate()
            .rev()
            .filter(|(number, _)| !disk.pending.iter().any(|(n, _)| n == number))
            .filter(|(number, _)| disk.keys.values().any(|(n, _)| n == number))
            .find(|(_, decl)| {
                (decl.m, decl.shard, decl.id) == (m, shard, id)
                    && dir(decl.locations[0].0) == dir(home)
            })
            .map_or(0..0, |(_, decl)| decl.stands.clone()),
    }
}

/// The model's side of a declaration: each location that an earlier
/// declaration of the same record, in the same store, keys takes the new
/// key, lands, and the earlier location is retired.
fn model_adopt(disk: &mut Disk, decls: &[Decl], number: usize) {
    let decl = &decls[number];
    let store = dir(decl.locations[0].0);
    for (index, at) in decl.locations.iter().enumerate() {
        let Some((old, j)) = disk.keys.get(at).copied() else {
            continue;
        };
        let earlier = &decls[old];
        if old < number
            && earlier.shard == decl.shard
            && earlier.id == decl.id
            && dir(earlier.locations[0].0) == store
        {
            disk.keys.insert(*at, (number, index));
            disk.landed.insert((number, index));
            disk.retired.insert((old, j));
            disk.pending.retain(|pending| *pending != (number, index));
            disk.adopted.push((number, index));
        }
    }
}

/// On machine `m`, cut `path` at a random sector and give it its length back,
/// so that the end of it is a hole with no key and no damage.
fn cut(sim: &mut SimWorld, rng: &mut Rng, disks: &mut [Disk]) {
    let m = usize::try_from(rng.below(MACHINES as u64)).expect("small");
    let path = FILES[usize::try_from(rng.below(4)).expect("small")];
    let first = rng.below(SECTORS);
    let provider = sim.storage_provider(ip(m));
    crate::executor::Executor::new(0).block_on(sim.drive(async move {
        let file = provider.open(path, OpenOptions::read_write());
        let file = file.await.expect("open");
        for sectors in [first, SECTORS] {
            file.set_len(sectors * SECTOR).await.expect("cut");
            file.sync_all().await.expect("sync");
        }
    }));
    let disk = &mut disks[m];
    for sector in first..SECTORS {
        disk.damaged.remove(&(path, sector));
        let old = disk.keys.remove(&(path, sector));
        disk.retired.extend(old);
    }
}

/// Write with no key over one location of a declaration that still waits for a
/// write elsewhere.
fn take_one_of_an_unfinished(
    sim: &mut SimWorld,
    rng: &mut Rng,
    decls: &[Decl],
    disks: &mut [Disk],
) {
    let m = usize::try_from(rng.below(MACHINES as u64)).expect("small");
    let waits = |number: usize| disks[m].pending.iter().any(|(n, _)| *n == number);
    let places: Vec<(&'static str, u64)> = (disks[m].keys.iter())
        .filter(|(_, (number, _))| waits(*number))
        .map(|(at, _)| *at)
        .collect();
    if places.is_empty() {
        return;
    }
    let (path, sector) = places[usize::try_from(rng.below(places.len() as u64)).expect("few")];
    let lands = Write {
        path,
        sector,
        lands: true,
    };
    write(sim, m, None, vec![lands]);
    model_write(&mut disks[m], decls, path, sector);
}

/// Damage one sector of machine `m` out of band.
fn rot(sim: &mut SimWorld, rng: &mut Rng, m: usize, disk: &mut Disk) {
    let path = FILES[usize::try_from(rng.below(4)).expect("small")];
    let sector = rng.below(SECTORS);
    sim.corrupt_process_file_bytes(ip(m), path, sector * SECTOR..(sector + 1) * SECTOR)
        .expect("corrupt");
    disk.damaged.insert((path, sector));
}

fn step(sim: &mut SimWorld, rng: &mut Rng, decls: &mut Vec<Decl>, disks: &mut [Disk], cuts: bool) {
    let m = usize::try_from(rng.below(MACHINES as u64)).expect("small");
    match rng.below(10) {
        0..=5 => {
            let (shard, mut home) = if m < 2 && rng.chance(40) {
                ("t", "b/y")
            } else if rng.chance(30) {
                ("s", "c/w")
            } else {
                ("s", "a/x")
            };
            let mut id = rng.below(IDS);
            let first = (home, rng.below(SECTORS));
            let mut locations = vec![first];
            let mut shard = shard;
            // Sometimes the code declares an earlier record again, where it
            // was: the new declaration adopts the locations that the earlier
            // one still keys.
            if !decls.is_empty() && rng.chance(25) {
                let again = &decls[usize::try_from(rng.below(decls.len() as u64)).expect("few")];
                shard = again.shard;
                id = again.id;
                locations.clone_from(&again.locations);
                home = locations[0].0;
            } else if rng.chance(50) {
                let other = if rng.chance(50) && home == "a/x" {
                    "a/z"
                } else {
                    home
                };
                let second = (other, rng.below(SECTORS));
                if second != first {
                    locations.push(second);
                }
                // With two locations, one that the code cut away and one that
                // carries the key are all of them. With a third one, a
                // declaration can lose one and wait for another.
                let third = if cuts {
                    (home, rng.below(SECTORS))
                } else {
                    first
                };
                if !locations.contains(&third) {
                    locations.push(third);
                }
            }
            // Sometimes the record holds others too, and sometimes it is
            // written again as it was.
            let stands = match rng.below(10) {
                0..=3 => {
                    let (one, other) = (rng.below(IDS + 1), rng.below(IDS + 1));
                    Stands::For(one.min(other)..one.max(other))
                }
                4 | 5 => Stands::AsBefore,
                _ => Stands::Itself,
            };
            let number = decls.len();
            let held = model_stands(&disks[m], decls, (m, shard, home, id), &stands);
            decls.push(Decl {
                shard,
                id,
                locations: locations.clone(),
                m,
                stands: held,
            });
            let declared: Vec<(&'static str, Range<u64>)> = locations
                .iter()
                .map(|(path, sector)| (*path, sector * SECTOR..(sector + 1) * SECTOR))
                .collect();
            for index in 0..locations.len() {
                disks[m].pending.push((number, index));
            }
            model_adopt(&mut disks[m], decls, number);
            // Sometimes a location never lands: the declaration stays
            // pending, and a later write of the machine that covers it
            // lands it. Sometimes a write fails, and the code may make it
            // again.
            let mut writes = Vec::new();
            for (path, sector) in locations {
                let write = |lands| Write {
                    path,
                    sector,
                    lands,
                };
                if rng.chance(15) {
                    writes.push(write(false));
                }
                if rng.chance(85) {
                    writes.push(write(true));
                }
            }
            for done in writes.iter().filter(|write| write.lands) {
                model_write(&mut disks[m], decls, done.path, done.sector);
            }
            write(sim, m, Some((shard, id, declared, stands)), writes);
        }
        6 | 7 => {
            let path = FILES[usize::try_from(rng.below(4)).expect("small")];
            let sector = rng.below(SECTORS);
            let lands = Write {
                path,
                sector,
                lands: true,
            };
            write(sim, m, None, vec![lands]);
            model_write(&mut disks[m], decls, path, sector);
        }
        _ => rot(sim, rng, m, &mut disks[m]),
    }
}

/// The sectors among `sectors` of a file that a fault may damage together
/// ([`StorageState::allowed_sectors`]) are those of a walk that takes each
/// sector in order while the rule allows it beside the ones taken.
fn check_sectors(sim: &SimWorld, m: usize, path: &'static str, sectors: &[u64], case: &str) {
    let inner = sim.inner.read();
    let state = &inner.storage.state;
    let mut walked = Hypothesis::default();
    let mut expected = BTreeSet::new();
    for &sector in sectors {
        let bytes = sector * SECTOR..(sector + 1) * SECTOR;
        walked.damage.push((path.to_string(), bytes));
        if state.fault_allowed(ip(m), &walked, false) {
            expected.insert(sector);
        } else {
            walked.damage.pop();
        }
    }
    let got = state.allowed_sectors(ip(m), path, sectors.iter().copied(), &|s| s..s + 1);
    assert_eq!(
        got, expected,
        "{case}: {sectors:?} of {path} on machine {m}"
    );
}

/// Judge each step of one random program. With `cuts`, the code cuts files
/// between the steps, and a record can have three locations.
fn run(seed: u64, cuts: bool) {
    let mut sim = world(seed);
    let mut rng = Rng(seed.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1);
    let mut cutter = Rng(seed);
    let mut hits = Rng(!seed);
    let mut decls = Vec::new();
    let mut disks = vec![Disk::default(); MACHINES];
    let mut refused = 0;
    // The shards that the disk of a member showed a key of: from then on a
    // copy with no key holds nothing.
    let mut keyed: BTreeSet<&'static str> = BTreeSet::new();
    for at in 0..if cuts { STEPS_WITH_CUTS } else { STEPS } {
        step(&mut sim, &mut rng, &mut decls, &mut disks, cuts);
        if cuts && cutter.chance(20) {
            cut(&mut sim, &mut cutter, &mut disks);
        }
        if cuts && cutter.chance(40) {
            take_one_of_an_unfinished(&mut sim, &mut cutter, &decls, &mut disks);
        }
        for (shard, members, _) in shards() {
            let mut keys = members.iter().flat_map(|m| disks[*m].keys.values());
            if keys.any(|(number, _)| decls[*number].shard == shard) {
                keyed.insert(shard);
            }
        }
        for m in 0..MACHINES {
            let candidates = FILES
                .iter()
                .flat_map(|path| (0..SECTORS).map(|s| Candidate::Sector(path, s)))
                .chain(FILES.iter().map(|path| Candidate::File(path)));
            for candidate in candidates {
                let expected = oracle_allows(&decls, &disks, &keyed, m, candidate);
                // Judged as a decision (`count`), which reads every copy of
                // the shards it judges: a copy that shows no key of a shard
                // another disk keys is empty, and a check that only steers
                // a draw may not have read that other disk yet.
                let got = sim.inner.read().storage.state.fault_allowed(
                    ip(m),
                    &candidate.hypothesis(),
                    true,
                );
                if got != expected && std::env::var_os("PRICE_TRACE").is_some() {
                    let state = &sim.inner.read().storage.state;
                    for mm in 0..MACHINES {
                        eprintln!(
                            "machine {mm}: marks {:?} holds {:?}",
                            state.copy_marks(ip(mm)),
                            state.shards.as_ref().map(|b| b.shards_of(ip(mm)))
                        );
                    }
                    eprintln!(
                        "view now {:?}",
                        state.record_view(ip(m), &Hypothesis::default())
                    );
                    eprintln!(
                        "view after {:?}",
                        state.record_view(ip(m), &candidate.hypothesis())
                    );
                }
                assert_eq!(
                    got, expected,
                    "seed {seed} step {at}: {candidate:?} on machine {m}\n\
                     decls {decls:?}\ndisks {disks:?}"
                );
                refused += usize::from(!got);
            }
        }
        let case = format!("seed {seed} step {at}");
        for path in FILES {
            let all: Vec<u64> = (0..SECTORS).collect();
            check_sectors(&sim, at % MACHINES, path, &all, &case);
            // A random fault hits some sectors of a transfer, and not a whole run.
            let some: Vec<u64> = (0..SECTORS).filter(|_| hits.chance(50)).collect();
            check_sectors(&sim, at % MACHINES, path, &some, &case);
        }
    }
    assert!(refused > 0, "seed {seed}: no case was refused");
    moonpool_buggify::shard::clear_sink();
}

/// One test per seed: a slow CI runner kills a test at 10 seconds, and two
/// seeds in one test came close to it. Every seed still runs.
macro_rules! seeds {
    ($cuts:literal: $($name:ident = $seed:literal),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                run($seed, $cuts);
            }
        )*
    };
}

seeds!(
    false:
    the_price_agrees_with_the_oracle_seed_0 = 0,
    the_price_agrees_with_the_oracle_seed_1 = 1,
    the_price_agrees_with_the_oracle_seed_2 = 2,
    the_price_agrees_with_the_oracle_seed_3 = 3,
    the_price_agrees_with_the_oracle_seed_4 = 4,
    the_price_agrees_with_the_oracle_seed_5 = 5,
    the_price_agrees_with_the_oracle_seed_6 = 6,
    the_price_agrees_with_the_oracle_seed_7 = 7,
    the_price_agrees_with_the_oracle_seed_8 = 8,
    the_price_agrees_with_the_oracle_seed_9 = 9,
    the_price_agrees_with_the_oracle_seed_10 = 10,
    the_price_agrees_with_the_oracle_seed_11 = 11,
    the_price_agrees_with_the_oracle_seed_12 = 12,
    the_price_agrees_with_the_oracle_seed_13 = 13,
    the_price_agrees_with_the_oracle_seed_14 = 14,
    the_price_agrees_with_the_oracle_seed_15 = 15,
    the_price_agrees_with_the_oracle_seed_16 = 16,
    the_price_agrees_with_the_oracle_seed_17 = 17,
    the_price_agrees_with_the_oracle_seed_18 = 18,
    the_price_agrees_with_the_oracle_seed_19 = 19,
    the_price_agrees_with_the_oracle_seed_20 = 20,
    the_price_agrees_with_the_oracle_seed_21 = 21,
    the_price_agrees_with_the_oracle_seed_22 = 22,
    the_price_agrees_with_the_oracle_seed_23 = 23,
    // A write where the last declaration of a sector adopted it, and an
    // earlier one still waits for a write there.
    the_price_agrees_with_the_oracle_seed_88 = 88,
    the_price_agrees_with_the_oracle_seed_127 = 127,
    // The seeds that showed the mistakes of this model: a ruined copy that
    // heals, a key on a machine outside the shard, and damage on a place that
    // the record does not hold.
    the_price_agrees_with_the_oracle_seed_30 = 30,
    the_price_agrees_with_the_oracle_seed_93 = 93,
    the_price_agrees_with_the_oracle_seed_110 = 110,
    the_price_agrees_with_the_oracle_seed_361 = 361,
);

seeds!(
    true:
    the_price_agrees_with_the_oracle_with_cuts_seed_0 = 0,
    the_price_agrees_with_the_oracle_with_cuts_seed_1 = 1,
    the_price_agrees_with_the_oracle_with_cuts_seed_2 = 2,
    the_price_agrees_with_the_oracle_with_cuts_seed_3 = 3,
    the_price_agrees_with_the_oracle_with_cuts_seed_4 = 4,
    the_price_agrees_with_the_oracle_with_cuts_seed_5 = 5,
    the_price_agrees_with_the_oracle_with_cuts_seed_6 = 6,
    the_price_agrees_with_the_oracle_with_cuts_seed_7 = 7,
    the_price_agrees_with_the_oracle_with_cuts_seed_8 = 8,
    the_price_agrees_with_the_oracle_with_cuts_seed_9 = 9,
    // Programs where the code cuts away a part of a record that it never
    // finished, beside an older copy: about one seed in 40 has one.
    the_price_agrees_with_the_oracle_with_cuts_seed_38 = 38,
    the_price_agrees_with_the_oracle_with_cuts_seed_86 = 86,
    the_price_agrees_with_the_oracle_with_cuts_seed_130 = 130,
    the_price_agrees_with_the_oracle_with_cuts_seed_151 = 151,
    the_price_agrees_with_the_oracle_with_cuts_seed_212 = 212,
    the_price_agrees_with_the_oracle_with_cuts_seed_285 = 285,
);

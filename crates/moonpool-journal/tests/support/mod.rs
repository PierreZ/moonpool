//! The crash loop: a writer commits random batches (positions in any order,
//! overwrites, tombstones, floor raises, metainfo), is cut off mid-commit by
//! a crash or a bare restart, and every reopen is judged against a ledger of
//! what was acknowledged and what was in flight.
//!
//! The disk here never changes bytes a sync made durable (no rot, no
//! misdirected write), so the judge is strict: every acknowledged entry
//! reads back whole, no position ever reads as damaged, and the batch in
//! flight is whole or absent.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Arc, Mutex};

use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_journal::{Batch, Id, Journal, OpenError, ReadError};
use moonpool_sim::{SimStorageProvider, SimWorld, StorageConfiguration, WritebackErrorReporting};

use super::{DIR, JOURNAL, config, id, ip, payload, run, runtime};

#[derive(Clone, Copy, Debug)]
pub(crate) enum CrashModel {
    /// The paper's: every unsynced sector ends up old or new, plus clean
    /// crashes and correlated rollbacks, failed syncs and failed writebacks.
    Paper,
    /// Moonpool's full physics on top: unsynced sectors lost to garbage,
    /// latent read faults, shorn writes.
    Harsh,
}

#[derive(Debug, Default)]
pub(crate) struct Tally {
    pub recoveries: usize,
    pub commits: usize,
    pub restarts: usize,
    /// Restarts without a power loss right after a commit failed: the page
    /// cache may hold that batch, marked clean, never on the device.
    pub restarts_after_failure: usize,
    pub open_retries: usize,
    /// Opens that dropped a torn last batch.
    pub torn: usize,
    /// Opens that found the batch in flight whole.
    pub landed: usize,
    pub rebuilt: u32,
    pub hints_rewritten: usize,
    pub meta_repaired: usize,
    pub files_removed: u32,
    /// Seeds whose oldest pair is no longer pair 1.
    pub prefix_dropped: usize,
    pub crashed_opens: usize,
    /// Hint records rotted out of band between rounds.
    pub hints_rotted: u32,
    /// The most pairs a journal had at once.
    pub most_pairs: usize,
    /// Merges that ran to the end, and the pairs they deleted.
    pub merges: usize,
    pub pairs_merged: u32,
    /// Scrub calls that ran to the end, passes they finished, and hint
    /// records they rewrote.
    pub scrubs: usize,
    pub scrub_passes: usize,
    pub hints_scrubbed: u32,
}

/// One step of a round: a commit, a merge or a scrub, each with its budget.
enum Step {
    Commit(Pending),
    Merge(u64),
    Scrub(u64),
}

/// A tiny deterministic generator.
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }
    fn pick<T: Copy>(&mut self, options: &[T]) -> T {
        options[usize::try_from(self.below(options.len() as u64)).expect("small")]
    }
}

fn storage(model: CrashModel, rng: &mut Rng) -> StorageConfiguration {
    let mut config = StorageConfiguration::fast_local();
    config.clean_crash_probability = rng.pick(&[0.0, 0.1]);
    config.correlated_rollback_probability = rng.pick(&[0.0, 0.2]);
    config.garbage_fill_probability = rng.pick(&[0.0, 0.5, 1.0]);
    config.crash_lost_probability = 0.0;
    config.crash_latent_fault_probability = 0.0;
    config.shorn_write_probability = 0.0;
    config.sync_failure_probability = rng.pick(&[0.0, 0.02, 0.05]);
    // fsyncgate: a writeback fails and the kernel marks the pages clean, so
    // a restart without a power loss still reads them. The commit fails;
    // its batch may read as absent, never as written nor as damage.
    config.writeback_error_probability = rng.pick(&[0.0, 0.02, 0.05]);
    config.writeback_error_revert_probability = rng.pick(&[0.0, 0.5, 1.0]);
    config.writeback_error_reporting = rng.pick(&[
        WritebackErrorReporting::Errseq,
        WritebackErrorReporting::OpenedBefore,
        WritebackErrorReporting::FirstCaller,
    ]);
    config.unsynced_dir_entry_loss_probability = rng.pick(&[0.0, 0.5, 1.0]);
    if matches!(model, CrashModel::Harsh) {
        config.crash_lost_probability = rng.pick(&[0.02, 0.1, 0.3]);
        config.crash_latent_fault_probability = rng.pick(&[0.0, 0.02, 0.1]);
        config.shorn_write_probability = rng.pick(&[0.0, 0.05, 0.2]);
    }
    config
}

/// A value at a position: its id and payload.
type Value = (Id, Vec<u8>);

/// What the writer knows.
#[derive(Debug, Default, Clone)]
struct Ledger {
    acked: BTreeMap<u64, Value>,
    floor: u64,
    meta: Vec<u8>,
    /// The batch in flight when the writer stopped.
    pending: Option<Pending>,
    commits: usize,
    merges: usize,
    pairs_merged: u32,
    scrubs: usize,
    scrub_passes: usize,
    hints_scrubbed: u32,
    /// Whether the last commit, merge or scrub failed.
    failed: bool,
}

#[derive(Debug, Default, Clone)]
struct Pending {
    puts: Vec<(u64, Value)>,
    clears: Vec<Range<u64>>,
    floor: Option<u64>,
    meta: Option<Vec<u8>>,
}

impl Ledger {
    /// Apply an acknowledged batch.
    fn ack(&mut self, pending: Pending) {
        for (position, value) in pending.puts {
            self.acked.insert(position, value);
        }
        for range in pending.clears {
            self.acked.retain(|p, _| !range.contains(p));
        }
        if let Some(floor) = pending.floor {
            self.floor = self.floor.max(floor);
        }
        if let Some(meta) = pending.meta {
            self.meta = meta;
        }
        let floor = self.floor;
        self.acked.retain(|p, _| *p >= floor);
        self.commits += 1;
    }
}

type Shared = Arc<Mutex<Ledger>>;

type J = Journal<SimStorageProvider>;

/// Crash a writer over and over, judging each recovery.
pub(crate) fn crash_loop(seed: u64, model: CrashModel, tally: &mut Tally) {
    runtime().block_on(async {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        // Its own stream for the out-of-band rot, so the batches of each
        // seed stay as they are.
        let mut rots = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
        let mut sim = SimWorld::new_with_seed(seed);
        sim.set_storage_config(storage(model, &mut rng));
        let ledger: Shared = Arc::new(Mutex::new(Ledger {
            meta: b"born".to_vec(),
            ..Ledger::default()
        }));
        let mut version = 0u64;
        for round in 0..8 {
            let at = format!("{model:?} seed {seed} round {round}");
            // Sometimes one hint record rots while the node is down: one
            // fault, which the open rebuilds from its entry.
            if round > 0 && rots.below(4) == 0 {
                tally.hints_rotted += u32::from(rot_a_hint(&mut sim, &mut rots).await);
            }
            // Sometimes the crash lands inside recovery itself: while it
            // writes back hints, deletes pairs, creates the next pair.
            if round > 0 && rng.below(4) == 0 {
                let budget = rng.below(60);
                let handle = tokio::spawn(Journal::<_>::open(
                    sim.storage_provider(ip()),
                    DIR,
                    JOURNAL,
                    config(),
                ));
                cut_after(&mut sim, handle, budget).await;
                sim.simulate_crash_for_process(ip(), true);
                tally.crashed_opens += 1;
            }
            let journal = recover(&mut sim, &ledger, &at, tally).await;
            tally.most_pairs = tally.most_pairs.max(journal.pairs().len());
            let ops = 1 + rng.below(10);
            let mut plan = Vec::new();
            for _ in 0..ops {
                plan.push(match rng.below(8) {
                    0 => Step::Merge(rng.below(40_000)),
                    1 => Step::Scrub(rng.below(40_000)),
                    _ => {
                        version += 1;
                        Step::Commit(random_batch(&mut rng, &ledger, version))
                    }
                });
            }
            let handle = tokio::spawn(write(journal, plan, Arc::clone(&ledger)));
            let budget = rng.below(500);
            cut_after(&mut sim, handle, budget).await;
            let restart = rng.below(4) == 0;
            let failed = std::mem::take(&mut ledger.lock().expect("ledger").failed);
            if restart {
                // The process alone dies: the page cache survives.
                tally.restarts += 1;
                tally.restarts_after_failure += usize::from(failed);
            } else {
                sim.simulate_crash_for_process(ip(), true);
            }
        }
        {
            let ledger = ledger.lock().expect("ledger");
            tally.commits += ledger.commits;
            tally.merges += ledger.merges;
            tally.pairs_merged += ledger.pairs_merged;
            tally.scrubs += ledger.scrubs;
            tally.scrub_passes += ledger.scrub_passes;
            tally.hints_scrubbed += ledger.hints_scrubbed;
        }
        let names = run(&mut sim, |provider| async move {
            moonpool_core::StorageProvider::list_dir(&provider, DIR).await
        })
        .await
        .unwrap_or_default();
        if !names.iter().any(|name| name == "00000000000000000001.data") {
            tally.prefix_dropped += 1;
        }
    });
}

/// Step the world for `handle` at most `budget` times, then cut it off
/// wherever it is.
pub(crate) async fn cut_after<T>(
    sim: &mut SimWorld,
    handle: tokio::task::JoinHandle<T>,
    budget: u64,
) {
    for _ in 0..budget {
        if handle.is_finished() {
            break;
        }
        if sim.pending_event_count() > 0 {
            sim.step();
        }
        tokio::task::yield_now().await;
    }
    handle.abort();
    // A check inside the task that failed fails the test.
    if let Err(error) = handle.await
        && error.is_panic()
    {
        std::panic::resume_unwind(error.into_panic());
    }
}

/// Flip one byte of one valid hint record of a random pair, durably, whose
/// entry is intact: one fault on the write. A record whose entry a crash
/// damaged is skipped, because a rot there makes two faults on one write,
/// which the open rightly refuses. Returns whether a record was rotted.
async fn rot_a_hint(sim: &mut SimWorld, rng: &mut Rng) -> bool {
    let pick = rng.below(u64::MAX);
    run(sim, move |provider| async move {
        let mut names: Vec<String> = provider
            .list_dir(DIR)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|name| {
                std::path::Path::new(name)
                    .extension()
                    .is_some_and(|e| e == "hint")
            })
            .collect();
        if names.is_empty() {
            return false;
        }
        names.sort();
        let name = &names[usize::try_from(pick % names.len() as u64).expect("small")];
        let hint_path = format!("{DIR}/{name}");
        let data_path = hint_path.replace(".hint", ".data");
        let Ok(hint) = provider.open(&hint_path, OpenOptions::read_write()).await else {
            return false;
        };
        let Ok(data) = provider.open(&data_path, OpenOptions::read_only()).await else {
            return false;
        };
        let Ok(size) = hint.size().await else {
            return false;
        };
        let mut log = vec![0u8; usize::try_from(size).expect("small")];
        if hint.read_at(0, &mut log).await.is_err() {
            return false;
        }
        // Slots of 128 bytes; the first block holds the header.
        let slots = log.len() / RECORD;
        let skip = 4096 / RECORD;
        if slots <= skip {
            return false;
        }
        let first = skip + usize::try_from(pick >> 20).expect("fits") % (slots - skip);
        for slot in (first..slots).chain(skip..first) {
            let record = &log[slot * RECORD..(slot + 1) * RECORD];
            if !matches!(record[0], 1 | 2) || !valid(record) {
                continue;
            }
            if !entry_intact(&data, record).await {
                continue;
            }
            let at = u64::try_from(slot * RECORD + 30).expect("fits");
            let mut byte = [0u8; 1];
            let flipped = async {
                hint.read_at(at, &mut byte).await?;
                byte[0] ^= 0x10;
                hint.write_at(at, &byte).await?;
                hint.sync_all().await
            };
            return flipped.await.is_ok();
        }
        false
    })
    .await
}

/// The size of a hint record.
const RECORD: usize = moonpool_journal::RECORD_SIZE;

/// Whether a 128-byte hint record passes its CRC (seeded with the
/// journal's tag).
fn valid(record: &[u8]) -> bool {
    u32_at(record, 124) == crc32c::crc32c_append(tag(), &record[..124])
}

fn tag() -> u32 {
    crc32c::crc32c(&JOURNAL.0.to_le_bytes())
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

/// Whether the entry a valid hint record names is intact: its header CRC
/// is the record's, and its payload's CRC is the header's.
async fn entry_intact(file: &impl StorageFile, record: &[u8]) -> bool {
    let len = usize::try_from(u32_at(record, 8)).expect("fits");
    let key_len = usize::from(u16::from_le_bytes([record[6], record[7]]));
    let offset = u64::from(u32_at(record, 60)) * 8;
    let expected = u32_at(record, 64);
    let mut entry = vec![0u8; 72 + key_len + len];
    if file.read_at(offset, &mut entry).await.is_err() {
        return false;
    }
    let header = u32_at(&entry, 68) == crc32c::crc32c_append(tag(), &entry[..68]);
    header
        && u32_at(&entry, 68) == expected
        && u32_at(&entry, 56) == crc32c::crc32c(&entry[72..72 + key_len])
        && u32_at(&entry, 60) == crc32c::crc32c(&entry[72 + key_len..])
}

fn random_batch(rng: &mut Rng, ledger: &Shared, version: u64) -> Pending {
    let floor = ledger.lock().expect("ledger").floor;
    let mut pending = Pending::default();
    for _ in 0..=rng.below(5) {
        // Positions in a window above the floor, in any order.
        let position = floor + rng.below(48);
        let len = usize::try_from(if rng.below(2) == 0 {
            rng.below(200)
        } else {
            rng.below(3000)
        })
        .expect("small");
        pending.puts.push((
            position,
            (id(position, version), payload(position, version, len)),
        ));
    }
    match rng.below(10) {
        0 => {
            let start = floor + rng.below(48);
            pending.clears.push(start..start + 1 + rng.below(4));
        }
        1 => pending.floor = Some(floor + rng.below(8)),
        2 => pending.meta = Some(format!("meta v{version}").into_bytes()),
        _ => {}
    }
    if let Some(new_floor) = pending.floor {
        pending.puts.retain(|(p, _)| *p >= new_floor);
    }
    pending
}

async fn write(mut journal: J, plan: Vec<Step>, ledger: Shared) {
    for step in plan {
        let pending = match step {
            Step::Commit(pending) => pending,
            Step::Merge(budget) => {
                // The copies hold the values the ledger holds: nothing is
                // in flight, and a crash anywhere in the merge must keep
                // every acknowledged entry.
                let Ok(merge) = journal.merge(budget).await else {
                    ledger.lock().expect("ledger").failed = true;
                    return;
                };
                assert!(
                    merge.damaged.is_empty(),
                    "no fault damaged a durable byte, yet the merge found damage: {merge:?}"
                );
                let mut ledger = ledger.lock().expect("ledger");
                ledger.merges += 1;
                ledger.pairs_merged += merge.pairs_removed;
                continue;
            }
            Step::Scrub(budget) => {
                let scrub = match journal.scrub(budget).await {
                    Ok(scrub) => scrub,
                    Err(moonpool_journal::ScrubError::DoubleFault { batch, index }) => {
                        panic!(
                            "one fault at most, yet the scrub found two: batch {batch} write {index}"
                        )
                    }
                    Err(_) => {
                        ledger.lock().expect("ledger").failed = true;
                        return;
                    }
                };
                assert!(
                    scrub.damaged.is_empty(),
                    "no fault damaged a durable byte, yet the scrub found damage: {scrub:?}"
                );
                let mut ledger = ledger.lock().expect("ledger");
                ledger.scrubs += 1;
                ledger.scrub_passes += usize::from(scrub.pass_done);
                ledger.hints_scrubbed += scrub.hints_repaired;
                continue;
            }
        };
        let mut batch = Batch::new();
        for (position, (id, bytes)) in &pending.puts {
            batch.put(*position, *position, *id, bytes.clone());
        }
        for range in &pending.clears {
            batch.clear(range.clone(), 1);
        }
        if let Some(floor) = pending.floor {
            batch.truncate_prefix(floor);
        }
        if let Some(meta) = &pending.meta {
            batch.set_meta(meta.clone());
        }
        ledger.lock().expect("ledger").pending = Some(pending.clone());
        if journal.commit(batch).await.is_err() {
            ledger.lock().expect("ledger").failed = true;
            return;
        }
        let mut ledger = ledger.lock().expect("ledger");
        ledger.pending = None;
        ledger.ack(pending);
    }
}

/// Open (creating on the first round), judge what opening found against
/// the ledger, and make the ledger what the disk holds.
async fn recover(sim: &mut SimWorld, ledger: &Shared, at: &str, tally: &mut Tally) -> J {
    for _ in 0..64 {
        let opened = run(sim, move |provider| async move {
            match Journal::<_>::open(provider.clone(), DIR, JOURNAL, config()).await? {
                Some(found) => Ok(found),
                None => Journal::<_>::create(provider, DIR, JOURNAL, config(), b"born")
                    .await
                    .map(|journal| (journal, moonpool_journal::Recovery::default())),
            }
        })
        .await;
        let (journal, recovery) = match opened {
            Ok(found) => found,
            Err(OpenError::Io(_)) => {
                tally.open_retries += 1;
                continue;
            }
            Err(error) => panic!("{at}: a crash must never stop the journal opening: {error}"),
        };
        tally.recoveries += 1;
        tally.torn += usize::from(recovery.torn);
        tally.rebuilt += recovery.rebuilt;
        tally.hints_rewritten += usize::from(recovery.hints_rewritten);
        tally.meta_repaired += usize::from(recovery.meta_repaired);
        tally.files_removed += recovery.files_removed;
        assert!(
            recovery.corrupt.is_empty(),
            "{at}: no fault damaged a durable byte, yet the open found corruption: {recovery:?}"
        );
        return judge(sim, journal, ledger, at, tally).await;
    }
    panic!("{at}: the journal never opened");
}

/// What the disk must hold with the writes of the batch in flight absent,
/// and whole. Its floor and metainfo land after its writes, so they are
/// judged apart: the caller cuts both maps at the floor the open found.
fn candidates(snapshot: &Ledger, pending: &Pending) -> [BTreeMap<u64, Value>; 2] {
    let mut after = snapshot.clone();
    after.ack(Pending {
        floor: None,
        meta: None,
        ..pending.clone()
    });
    [snapshot.acked.clone(), after.acked]
}

/// Check every position, then make the ledger what the disk holds.
async fn judge(
    sim: &mut SimWorld,
    mut journal: J,
    ledger: &Shared,
    at: &str,
    tally: &mut Tally,
) -> J {
    let snapshot = ledger.lock().expect("ledger").clone();
    let pending = snapshot.pending.clone().unwrap_or_default();
    let (journal, replay) = run(sim, move |_| async move {
        let replay = journal.replay(..).await;
        (journal, replay)
    })
    .await;
    let replay = replay.unwrap_or_else(|error| panic!("{at}: replay: {error}"));
    let mut found: BTreeMap<u64, Value> = BTreeMap::new();
    for (position, read) in replay {
        match read {
            Ok(entry) => {
                found.insert(position, (entry.id, entry.payload));
            }
            Err(ReadError::Damaged { .. } | ReadError::Empty { .. }) => panic!(
                "{at}: position {position} reads as damaged, and no fault damaged a durable byte"
            ),
            Err(ReadError::Io(error)) => panic!("{at}: read {position}: {error}"),
        }
    }

    // The floor and the metainfo: acknowledged, or the in-flight batch's.
    let floor_ok = *journal.floor() == snapshot.floor
        || pending
            .floor
            .is_some_and(|f| *journal.floor() == f.max(snapshot.floor));
    assert!(
        floor_ok,
        "{at}: floor {} vs ledger {}",
        journal.floor(),
        snapshot.floor
    );
    let meta_ok = journal.meta() == snapshot.meta.as_slice()
        || pending.meta.as_deref() == Some(journal.meta());
    assert!(
        meta_ok,
        "{at}: metainfo {:?}",
        String::from_utf8_lossy(journal.meta())
    );

    // Whole or absent: the positions are exactly those of the ledger
    // without the batch in flight, or with it. Below the floor that
    // landed, both agree.
    let floor = journal.floor();
    let [absent, whole] = candidates(&snapshot, &pending);
    let above = |map: &BTreeMap<u64, Value>| -> BTreeMap<u64, Value> {
        map.range(floor..).map(|(p, v)| (*p, v.clone())).collect()
    };
    let is_absent = found == above(&absent);
    let is_whole = found == above(&whole);
    if !is_absent && !is_whole {
        let diff: Vec<u64> = found
            .keys()
            .chain(absent.keys())
            .chain(whole.keys())
            .copied()
            .filter(|p| *p >= *floor)
            .filter(|p| found.get(p) != absent.get(p) || found.get(p) != whole.get(p))
            .collect();
        let show = |map: &BTreeMap<u64, Value>, p: &u64| {
            map.get(p).map(|(id, bytes)| {
                (
                    u64::from_le_bytes(id[8..16].try_into().expect("8")),
                    bytes.len(),
                )
            })
        };
        for p in &diff {
            eprintln!(
                "position {p}: found {:?} absent {:?} whole {:?}",
                show(&found, p),
                show(&absent, p),
                show(&whole, p)
            );
        }
        panic!(
            "{at}: the disk holds part of the batch in flight, or lost an acknowledged write \
             (positions {diff:?}, pending puts {:?}, clears {:?})",
            pending.puts.iter().map(|(p, _)| *p).collect::<Vec<_>>(),
            pending.clears
        );
    }
    if snapshot.pending.is_some() && is_whole && !is_absent {
        tally.landed += 1;
    }
    // The metainfo of the batch in flight lands only after the batch.
    let meta_landed = pending
        .meta
        .as_deref()
        .is_some_and(|new| new != snapshot.meta.as_slice() && journal.meta() == new)
        || pending
            .floor
            .is_some_and(|f| f > snapshot.floor && *journal.floor() != snapshot.floor);
    if meta_landed {
        assert!(
            is_whole,
            "{at}: the metainfo of the batch in flight landed without its batch"
        );
    }

    let mut ledger = ledger.lock().expect("ledger");
    ledger.acked = found;
    ledger.floor = *journal.floor();
    ledger.meta = journal.meta().to_vec();
    ledger.pending = None;
    journal
}

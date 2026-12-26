//! The journal of the website: one seed of `moonpool-journal` on the
//! simulator's disk, told in four acts for the page `/extras/journal/`.
//!
//! 1. **Bitcask.** Batches of puts, with overwrites, go to a data file and
//!    a hint file per pair; the files roll, and a reopen starts a new pair.
//!    The act records where each entry and each hint record landed
//!    ([`Journal::layout`]) and the keydir that points at the live ones.
//! 2. **Merge.** [`Journal::merge`] copies the live entries of the oldest
//!    pairs forward and deletes the pairs that hold nothing live.
//! 3. **Crash.** A commit is cut after a number of disk events that the
//!    seed draws, the simulator crashes the machine
//!    ([`SimWorld::simulate_crash_for_process`]: each sector written since
//!    the last sync keeps its old or its new bytes, as the seed decides),
//!    and the journal is opened again. The batch is whole or absent.
//! 4. **Rot and twins.** One bit of an old entry flips: a read names the
//!    damaged position and its id, and a scrub reports it. Then one bit of
//!    a hint record and one of the first metainfo copy flip: the open
//!    rebuilds the hint from its entry and the metainfo from its twin, and a
//!    scrub writes the hint back.
//!
//! The scenario only drives the journal through its public API and flips
//! bits on the simulated disk, as a test of the crate does. Each number in
//! [`JournalRun`] is what the journal or the disk said; the page draws it.

use std::future::{Future, poll_fn};
use std::net::IpAddr;
use std::pin::pin;
use std::task::Poll;

use moonpool_journal::{
    Batch, ID_SIZE, Id, Journal, JournalConfig, JournalId, Layout, ReadError, Recovery, State,
};
use moonpool_sim::executor::Executor;
use moonpool_sim::{
    OpenOptions, SimStorageProvider, SimWorld, StorageConfiguration, StorageFile, StorageProvider,
};
use serde::{Deserialize, Serialize};

/// The version of the [`JournalRun`] model. Bump it when a field changes
/// meaning.
pub const JOURNAL_MODEL: u32 = 2;

/// The directory of the journal on the simulated disk.
const DIR: &str = "wal";
/// The journal's id: every checksum is seeded with it.
const JOURNAL: JournalId = JournalId(0x0000_7EB5_17E5);
/// A data file rolls to a new pair past this size: small, so that a page
/// sees several pairs.
const MAX_FILE_SIZE: u64 = 20 << 10;
/// The batches of the first act.
const BATCHES: u64 = 10;
/// The batches of the first act after which the journal is closed and
/// opened again: bitcask starts a new pair at each open.
const REOPEN_AFTER: u64 = 4;
/// The positions the scenario writes: few, so that overwrites are common.
const POSITIONS: u64 = 12;
/// The most disk events a cut commit may run before the crash.
const MAX_CUT: u64 = 10;

/// What to run: one seed of the journal scenario.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JournalRunConfig {
    /// The seed: the batches, where the crash cuts, how the crash resolves
    /// the sectors in flight, and which bits rot.
    pub seed: u64,
}

/// One entry that a commit wrote, where the journal put it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Write {
    /// The journal's number of the batch that wrote it
    /// ([`Journal::last_batch`]); `None` for a copy that a merge wrote.
    pub batch: Option<u64>,
    /// The position.
    pub position: u64,
    /// The version of the position that this entry holds (in its id).
    pub version: u64,
    /// The pair of files.
    pub pair: u64,
    /// The bytes of the entry (header and payload) in the data file.
    pub entry: [u64; 2],
    /// The bytes of its hint record in the hint file.
    pub hint: [u64; 2],
}

/// A file of the journal's directory and its size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    /// The file name.
    pub name: String,
    /// `"data"`, `"hint"` or `"meta"`.
    pub kind: String,
    /// The pair it belongs to; `None` for the metainfo.
    pub pair: Option<u64>,
    /// Its size in bytes.
    pub bytes: u64,
}

/// The disk and the keydir at one moment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// The files of the directory, in name order.
    pub files: Vec<File>,
    /// The keydir: each live position and where its entry is.
    pub keydir: Vec<Write>,
}

/// Act 2: a merge until it is done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeAct {
    /// Calls of [`Journal::merge`].
    pub calls: u32,
    /// Live entries copied forward.
    pub copied: u32,
    /// Pairs deleted.
    pub pairs_removed: u32,
    /// The disk and the keydir after the merge.
    pub after: Snapshot,
}

/// Act 3: a commit cut by a crash, then an open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrashAct {
    /// The positions of the batch.
    pub positions: Vec<u64>,
    /// The version that the batch writes at each of them.
    pub version: u64,
    /// The disk events that the commit ran before the crash (all of them
    /// when it returned).
    pub events: u64,
    /// The commit returned before the crash: the batch was acknowledged.
    pub acknowledged: bool,
    /// The open found the last batch torn and dropped it ([`Recovery::torn`]).
    pub torn: bool,
    /// Hint records that the open rebuilt from intact entries: the crash
    /// came before the commit wrote them ([`Recovery::rebuilt`]).
    pub rebuilt: u32,
    /// Positions of the batch that hold the new version after the open.
    pub found: u32,
    /// `"whole"`, `"absent"`, or `"half"` (a bug of the journal).
    pub verdict: String,
    /// The open's error, when it refused.
    pub open_error: Option<String>,
}

/// Act 4a: one bit of an old entry rots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RotAct {
    /// The position whose entry rotted.
    pub position: u64,
    /// Its version.
    pub version: u64,
    /// Its batch.
    pub batch: u64,
    /// The batches after it: a log that cuts at the first bad checksum
    /// loses them.
    pub later_batches: u64,
    /// The data file.
    pub file: String,
    /// The byte offset.
    pub byte: u64,
    /// What a read said, as the error's text.
    pub read: String,
    /// The read named this position and this version.
    pub named: bool,
    /// Every other live position read back its version.
    pub others_read: bool,
    /// What the journal holds at the position after the read, without
    /// reading: `corrupt` once the read found the damage.
    pub after_read: String,
    /// Positions that a full scrub pass reported damaged: not the one the
    /// read found, which the journal already holds as corrupt.
    pub scrub_damaged: Vec<u64>,
    /// After the entry is written again (from a peer, in a real system),
    /// the read returns it.
    pub repaired: bool,
}

/// Act 4b: a hint record and a metainfo copy rot; their twins repair them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TwinsAct {
    /// The position whose hint record rotted.
    pub position: u64,
    /// The hint file and the byte that flipped.
    pub hint_file: String,
    /// The byte offset in the hint file.
    pub hint_byte: u64,
    /// The byte of metainfo copy A that flipped.
    pub meta_byte: u64,
    /// Hint records the open rebuilt from their entries ([`Recovery::rebuilt`]).
    pub rebuilt: u32,
    /// The open wrote the rebuilt hint records back: the rotted record was
    /// in the last batch ([`Recovery::hints_rewritten`]).
    pub hints_rewritten: bool,
    /// The open rewrote a metainfo copy from its twin.
    pub meta_repaired: bool,
    /// Hint records a scrub pass wrote back.
    pub scrub_hints_repaired: u32,
    /// Damaged hint records a scrub pass left for the next open to rebuild.
    pub scrub_hints_unrepaired: u32,
    /// Every live position reads back its last version.
    pub all_read: bool,
}

/// One seed of the scenario, as the page draws it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalRun {
    /// [`JOURNAL_MODEL`].
    pub model: u32,
    /// The seed.
    pub seed: u64,
    /// The size at which a data file rolls.
    pub max_file_size: u64,
    /// Act 1: every entry written, in order.
    pub writes: Vec<Write>,
    /// Act 1: the disk and the keydir at its end.
    pub before: Snapshot,
    /// Act 2.
    pub merge: MergeAct,
    /// Act 3.
    pub crash: CrashAct,
    /// Act 4a.
    pub rot: RotAct,
    /// Act 4b.
    pub twins: TwinsAct,
}

/// A small seeded generator for the choices of the scenario (splitmix64).
struct Draw(u64);

impl Draw {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

fn ip() -> IpAddr {
    IpAddr::from([10, 0, 1, 1])
}

fn journal_config() -> JournalConfig {
    JournalConfig {
        max_file_size: MAX_FILE_SIZE,
        ..JournalConfig::default()
    }
}

/// The id of a version of a position: the version, then the position.
fn id(position: u64, version: u64) -> Id {
    let mut id = [0; ID_SIZE];
    id[..8].copy_from_slice(&version.to_le_bytes());
    id[8..16].copy_from_slice(&position.to_le_bytes());
    id
}

/// The version that an id of [`id`] holds.
fn version_of(id: &Id) -> u64 {
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&id[..8]);
    u64::from_le_bytes(bytes)
}

/// A payload of `len` bytes that names its position and version.
fn payload(position: u64, version: u64, len: usize) -> Vec<u8> {
    let mut bytes = format!("account {position} = {version}00 ").into_bytes();
    bytes.resize(len.max(bytes.len()), b'.');
    bytes
}

/// The pair number of a file named `<N, 20 digits>.<ext>`.
fn pair_of(path: &str) -> u64 {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.split('.')
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

fn range(r: &std::ops::Range<u64>) -> [u64; 2] {
    [r.start, r.end]
}

/// Where the journal holds `position` now, as a [`Write`].
fn located(world: &mut World, journal: &mut J, position: u64) -> Option<Write> {
    let layout: Layout = world
        .run(async { journal.layout(position).await })
        .unwrap_or_else(|error| panic!("the layout of a live entry: {error}"))?;
    Some(Write {
        batch: None,
        position,
        version: version_of(&layout.id),
        pair: pair_of(&layout.entry.path),
        entry: range(&layout.entry.bytes),
        hint: range(&layout.record.bytes),
    })
}

/// The batch of act 1 that wrote the entry of `now` where it is: `None` for
/// a merge copy.
fn committed_at(now: &Write, writes: &[Write]) -> Option<u64> {
    let same = |w: &&Write| w.pair == now.pair && w.entry == now.entry;
    writes.iter().find(same)?.batch
}

type J = Journal<SimStorageProvider>;

/// The world, its disk, and the seed of its executor.
struct World {
    sim: SimWorld,
    seed: u64,
}

impl World {
    fn new(seed: u64) -> Self {
        let mut sim = SimWorld::new_with_seed(seed);
        sim.set_storage_config(StorageConfiguration::fast_local());
        Self { sim, seed }
    }

    fn provider(&self) -> SimStorageProvider {
        self.sim.storage_provider(ip())
    }

    /// Run `future` to its end, stepping the world.
    fn run<F: Future>(&mut self, future: F) -> F::Output {
        self.sim.block_on(self.seed, future)
    }

    /// Run `future` for at most `budget` disk events: its output (`None`
    /// when it was cut, and the future is dropped there) and the events it
    /// ran.
    fn cut<F: Future>(&mut self, future: F, budget: u64) -> (Option<F::Output>, u64) {
        let sim = &mut self.sim;
        let mut left = budget;
        let output = Executor::new(self.seed).block_on(async {
            let mut future = pin!(future);
            poll_fn(|context| match future.as_mut().poll(context) {
                Poll::Ready(output) => Poll::Ready(Some(output)),
                Poll::Pending => {
                    if left == 0 || !sim.has_pending_events() {
                        return Poll::Ready(None);
                    }
                    left -= 1;
                    sim.step();
                    context.waker().wake_by_ref();
                    Poll::Pending
                }
            })
            .await
        });
        (output, budget - left)
    }

    /// Open the journal; the scenario needs it there.
    fn open(&mut self) -> Result<(J, Recovery), String> {
        let provider = self.provider();
        match self.run(Journal::open(provider, DIR, JOURNAL, journal_config())) {
            Ok(Some(found)) => Ok(found),
            Ok(None) => Err("no journal in the directory".into()),
            Err(error) => Err(error.to_string()),
        }
    }

    /// The files of the directory and their sizes.
    fn files(&mut self) -> Vec<File> {
        let provider = self.provider();
        self.run(async move {
            let mut names = provider.list_dir(DIR).await.unwrap_or_default();
            names.sort();
            let mut files = Vec::new();
            for name in names {
                let path = format!("{DIR}/{name}");
                let Ok(file) = provider.open(&path, OpenOptions::read_only()).await else {
                    continue;
                };
                let bytes = file.size().await.unwrap_or(0);
                let (kind, pair) = match name.rsplit_once('.') {
                    Some((_, "data")) => ("data", Some(pair_of(&name))),
                    Some((_, "hint")) => ("hint", Some(pair_of(&name))),
                    _ => ("meta", None),
                };
                files.push(File {
                    name,
                    kind: kind.into(),
                    pair,
                    bytes,
                });
            }
            files
        })
    }

    /// Flip one bit of the byte at `offset` of `path`, durably: bit rot.
    fn flip(&mut self, path: &str, offset: u64) {
        let provider = self.provider();
        let at = path.to_owned();
        self.run(async move {
            let file = provider.open(&at, OpenOptions::read_write()).await?;
            let mut byte = [0u8; 1];
            file.read_at(offset, &mut byte).await?;
            byte[0] ^= 0x10;
            file.write_at(offset, &byte).await?;
            file.sync_all().await
        })
        .unwrap_or_else(|error| panic!("flip a bit of {path}: {error}"));
    }

    fn snapshot(&mut self, journal: &mut J) -> Snapshot {
        Snapshot {
            files: self.files(),
            keydir: keydir(self, journal),
        }
    }
}

/// Commit `batch`; the scenario's disk has no fault, so it succeeds.
fn commit(world: &mut World, mut journal: J, batch: Batch) -> J {
    world
        .run(async move { journal.commit(batch).await.map(|()| journal) })
        .unwrap_or_else(|error| panic!("a commit on an honest disk: {error}"))
}

/// The keydir of `journal`, each live position where its entry is.
fn keydir(world: &mut World, journal: &mut J) -> Vec<Write> {
    let positions: Vec<u64> = journal.positions().map(|(position, _)| position).collect();
    positions
        .into_iter()
        .filter_map(|position| located(world, journal, position))
        .collect()
}

/// Every `(position, version)` reads back that version.
async fn read_all(journal: &mut J, positions: Vec<(u64, u64)>) -> bool {
    for (position, version) in positions {
        match journal.read(position).await {
            Ok(entry) if version_of(&entry.id) == version => {}
            _ => return false,
        }
    }
    true
}

/// One scrub pass to its end: what each call reported.
fn scrub_pass(world: &mut World, mut journal: J) -> (J, Vec<moonpool_journal::Scrub>) {
    let mut calls = Vec::new();
    for _ in 0..256 {
        let (j, step) = world.run(async move {
            let step = journal.scrub(64 << 10).await;
            (journal, step)
        });
        journal = j;
        let Ok(step) = step else { break };
        let done = step.pass_done;
        calls.push(step);
        if done {
            break;
        }
    }
    (journal, calls)
}

/// The state that the acts share: the world, the draws, and the last
/// version of each position.
struct Scenario {
    world: World,
    draw: Draw,
    versions: Vec<u64>,
}

impl Scenario {
    fn bump(&mut self, position: u64) -> u64 {
        let slot = &mut self.versions[usize::try_from(position).unwrap_or(0)];
        *slot += 1;
        *slot
    }

    fn draw_len(&mut self, base: usize, spread: u64) -> usize {
        base + usize::try_from(self.draw.below(spread)).unwrap_or(0)
    }

    /// Act 1: batches of puts, a reopen in the middle.
    fn bitcask(&mut self) -> (J, Vec<Write>, Snapshot) {
        let provider = self.world.provider();
        let mut journal: J = self
            .world
            .run(Journal::create(
                provider,
                DIR,
                JOURNAL,
                journal_config(),
                b"born",
            ))
            .unwrap_or_else(|error| panic!("create the journal: {error}"));
        let mut writes = Vec::new();
        for b in 1..=BATCHES {
            let mut batch = Batch::new();
            let count = 2 + self.draw.below(3);
            let mut put = Vec::new();
            for _ in 0..count {
                let position = self.draw.below(POSITIONS);
                if put.contains(&position) {
                    continue;
                }
                put.push(position);
                let version = self.bump(position);
                let len = self.draw_len(300, 1500);
                batch.put(
                    position,
                    version,
                    id(position, version),
                    payload(position, version, len),
                );
            }
            journal = commit(&mut self.world, journal, batch);
            let last = journal.last_batch();
            writes.extend(put.iter().filter_map(|&position| {
                located(&mut self.world, &mut journal, position).map(|w| Write {
                    batch: Some(last),
                    ..w
                })
            }));
            if b == REOPEN_AFTER {
                drop(journal);
                journal = self
                    .world
                    .open()
                    .unwrap_or_else(|e| panic!("reopen: {e}"))
                    .0;
            }
        }
        let before = self.world.snapshot(&mut journal);
        (journal, writes, before)
    }

    /// Act 2: merge until done.
    fn merge(&mut self, mut journal: J) -> (J, MergeAct) {
        let (mut calls, mut copied, mut pairs_removed) = (0, 0, 0);
        loop {
            let (j, step) = self.world.run(async move {
                let step = journal.merge(64 << 10).await;
                (journal, step)
            });
            journal = j;
            let step = step.unwrap_or_else(|error| panic!("merge on an honest disk: {error}"));
            calls += 1;
            copied += step.copied;
            pairs_removed += step.pairs_removed;
            if step.done || calls >= 64 {
                break;
            }
        }
        let after = self.world.snapshot(&mut journal);
        let act = MergeAct {
            calls,
            copied,
            pairs_removed,
            after,
        };
        (journal, act)
    }

    /// Act 3: a commit cut by a crash, then an open. `None` when the open
    /// refused. It leaves one position of `in_place` alone: act 4 needs an
    /// entry that is still where act 1 put it.
    fn crash(&mut self, mut journal: J, in_place: &[u64]) -> (Option<J>, CrashAct) {
        let version = 1 + self.versions.iter().max().copied().unwrap_or(0);
        let mut positions = Vec::new();
        while positions.len() < 3 {
            let position = self.draw.below(POSITIONS);
            if positions.contains(&position) {
                continue;
            }
            positions.push(position);
            if !in_place.is_empty() && in_place.iter().all(|kept| positions.contains(kept)) {
                positions.pop();
            }
        }
        let mut batch = Batch::new();
        for &position in &positions {
            batch.put(
                position,
                version,
                id(position, version),
                payload(position, version, 3000),
            );
        }
        let budget = self.draw.below(MAX_CUT + 1);
        let (acknowledged, events) = self
            .world
            .cut(async move { journal.commit(batch).await.is_ok() }, budget);
        let acknowledged = acknowledged.unwrap_or(false);
        self.world.sim.simulate_crash_for_process(ip(), true);
        let mut act = CrashAct {
            positions: positions.clone(),
            version,
            events,
            acknowledged,
            torn: false,
            rebuilt: 0,
            found: 0,
            verdict: "refused".into(),
            open_error: None,
        };
        let mut journal = match self.world.open() {
            Ok((journal, recovery)) => {
                act.torn = recovery.torn;
                act.rebuilt = recovery.rebuilt;
                journal
            }
            Err(error) => {
                act.open_error = Some(error);
                return (None, act);
            }
        };
        let found = positions
            .iter()
            .filter(|&&p| {
                journal.state(p) == State::Live
                    && located(&mut self.world, &mut journal, p)
                        .is_some_and(|w| w.version == version)
            })
            .count();
        act.found = u32::try_from(found).unwrap_or(u32::MAX);
        act.verdict = match found {
            0 => "absent",
            n if n == positions.len() => "whole",
            _ => "half",
        }
        .into();
        if found > 0 {
            for &position in &positions {
                self.versions[usize::try_from(position).unwrap_or(0)] = version;
            }
        }
        (Some(journal), act)
    }

    /// Act 4a: one bit of the oldest live entry rots: a log that cuts at
    /// the first bad checksum would lose the most after it.
    fn rot(&mut self, mut journal: J, writes: &[Write]) -> (J, RotAct) {
        let last = journal.last_batch();
        // The oldest live entry that a commit of act 1 wrote where it is
        // now (not a merge copy), with the batch of that commit.
        let (victim, batch) = keydir(&mut self.world, &mut journal)
            .into_iter()
            .filter_map(|k| committed_at(&k, writes).map(|b| (k, b)))
            .min_by_key(|(w, _)| (w.pair, w.entry[0]))
            .unwrap_or_else(|| panic!("a live entry of act 1 is where its commit put it"));
        // A byte of the payload, past the 64-byte entry header.
        let span = victim.entry[1] - victim.entry[0] - 64;
        let byte = victim.entry[0] + 64 + self.draw.below(span);
        let file = format!("{:020}.data", victim.pair);
        self.world.flip(&format!("{DIR}/{file}"), byte);
        let position = victim.position;
        let (mut j, read) = self.world.run(async move {
            let read = journal.read(position).await;
            (journal, read)
        });
        let after_read = match j.state(position) {
            State::Corrupt { .. } => "corrupt",
            State::Live => "live",
            State::Empty => "empty",
        }
        .to_owned();
        let (read, named) = match &read {
            Ok(_) => ("the read returned the entry".to_owned(), false),
            Err(error @ ReadError::Damaged { key: at, id, .. }) => (
                error.to_string(),
                *at == position && version_of(id) == victim.version,
            ),
            Err(error) => (error.to_string(), false),
        };
        let others: Vec<(u64, u64)> = keydir(&mut self.world, &mut j)
            .iter()
            .filter(|w| w.position != position)
            .map(|w| (w.position, w.version))
            .collect();
        let (j, others_read) = self.world.run(async move {
            let ok = read_all(&mut j, others).await;
            (j, ok)
        });
        let (j, calls) = scrub_pass(&mut self.world, j);
        let scrub_damaged = calls
            .iter()
            .flat_map(|c| c.damaged.iter().map(|(p, _)| *p))
            .collect();
        // A peer sends the entry again; the caller writes it again.
        let mut again = Batch::new();
        again.put(
            position,
            victim.version,
            id(position, victim.version),
            payload(position, victim.version, 500),
        );
        let mut journal = commit(&mut self.world, j, again);
        let repaired;
        (journal, repaired) = self.world.run(async move {
            let ok = journal.read(position).await.is_ok();
            (journal, ok)
        });
        let act = RotAct {
            position,
            version: victim.version,
            batch,
            later_batches: last.saturating_sub(batch),
            file,
            byte,
            read,
            named,
            others_read,
            after_read,
            scrub_damaged,
            repaired,
        };
        (journal, act)
    }

    /// Act 4b: a hint record of an older pair and metainfo copy A rot.
    fn twins(&mut self, mut journal: J) -> TwinsAct {
        let live = keydir(&mut self.world, &mut journal);
        let newest = live.iter().map(|w| w.pair).max().unwrap_or(0);
        let pick = live
            .iter()
            .filter(|w| w.pair < newest)
            .chain(live.iter())
            .next()
            .cloned()
            .unwrap_or_else(|| panic!("the journal holds live entries"));
        let hint_file = format!("{:020}.hint", pick.pair);
        let hint_byte = pick.hint[0] + self.draw.below(pick.hint[1] - pick.hint[0]);
        let meta_byte = self.draw.below(64);
        drop(journal);
        self.world.flip(&format!("{DIR}/{hint_file}"), hint_byte);
        self.world.flip(&format!("{DIR}/meta"), meta_byte);
        let mut act = TwinsAct {
            position: pick.position,
            hint_file,
            hint_byte,
            meta_byte,
            ..TwinsAct::default()
        };
        let Ok((journal, recovery)) = self.world.open() else {
            return act;
        };
        act.rebuilt = recovery.rebuilt;
        act.meta_repaired = recovery.meta_repaired;
        act.hints_rewritten = recovery.hints_rewritten;
        let (mut journal, calls) = scrub_pass(&mut self.world, journal);
        act.scrub_hints_repaired = calls.iter().map(|c| c.hints_repaired).sum();
        act.scrub_hints_unrepaired = calls.iter().map(|c| c.hints_unrepaired).sum();
        let live: Vec<(u64, u64)> = keydir(&mut self.world, &mut journal)
            .iter()
            .filter(|w| journal.state(w.position) == State::Live)
            .map(|w| (w.position, w.version))
            .collect();
        act.all_read = self
            .world
            .run(async move { read_all(&mut journal, live).await });
        act
    }
}

/// Run one seed of the scenario.
///
/// # Panics
///
/// Panics when the journal fails on the honest disk of acts 1 and 2, which
/// would be a bug of the journal or of this scenario.
#[must_use]
pub fn journal(config: &JournalRunConfig) -> JournalRun {
    let seed = config.seed;
    let mut scenario = Scenario {
        world: World::new(seed),
        draw: Draw(seed ^ 0x6A09_E667_F3BC_C908),
        versions: vec![0; usize::try_from(POSITIONS).unwrap_or(0)],
    };
    let (journal, writes, before) = scenario.bitcask();
    let (journal, merge) = scenario.merge(journal);
    let in_place: Vec<u64> = merge
        .after
        .keydir
        .iter()
        .filter(|now| committed_at(now, &writes).is_some())
        .map(|now| now.position)
        .collect();
    let (journal, crash) = scenario.crash(journal, &in_place);
    let (rot, twins) = match journal {
        Some(journal) => {
            let (journal, rot) = scenario.rot(journal, &writes);
            (rot, scenario.twins(journal))
        }
        None => (RotAct::default(), TwinsAct::default()),
    };
    JournalRun {
        model: JOURNAL_MODEL,
        seed,
        max_file_size: MAX_FILE_SIZE,
        writes,
        before,
        merge,
        crash,
        rot,
        twins,
    }
}

/// [`journal`], JSON in and JSON out: the browser surface. A bad config
/// gives `{"error": "..."}`.
#[must_use]
pub fn journal_json(config: &str) -> String {
    match serde_json::from_str::<JournalRunConfig>(config) {
        Ok(config) => serde_json::to_string(&journal(&config))
            .unwrap_or_else(|error| serde_json::json!({ "error": error.to_string() }).to_string()),
        Err(error) => serde_json::json!({ "error": error.to_string() }).to_string(),
    }
}

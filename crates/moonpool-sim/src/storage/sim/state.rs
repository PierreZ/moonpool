//! State owned exclusively by the simulated storage engine.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    sync::Arc,
    time::Duration,
};

use moonpool_core::{IoConstraints, OpenOptions};

use super::OperationId;
use super::engine::saturating_duration_from_secs;
use super::kept::Versioned;
use super::records::{directory_of, gaps_in};
use crate::storage::{
    DiskCapacity, FaultFocus, FileCrashReport, FileImage, StorageConfiguration, StorageFaultRecord,
    WritebackErrorReporting,
};

/// Unique identifier for persistent simulated file contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(pub u64);

/// Unique identifier for one open simulated file handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HandleId(pub u64);

/// Kind of dynamic disk-degradation episode affecting a process disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskEpisodeKind {
    /// Disk is frozen until the episode expires.
    Stall,
    /// Effective IOPS and bandwidth are reduced.
    Throttle,
}

/// Active disk-degradation episode for a process disk.
#[derive(Debug, Clone, Copy)]
pub struct DiskDegradationState {
    /// Which kind of degradation is active.
    pub kind: DiskEpisodeKind,
    /// When the episode expires.
    pub expires_at: Duration,
}

#[derive(Debug)]
pub(crate) struct FileState {
    pub(crate) path: String,
    pub(crate) image: FileImage,
    pub(crate) owner_ip: IpAddr,
    pub(crate) writeback: WritebackErrors,
    /// The short writes whose rest no later write covered yet (see
    /// `half_written.rs`).
    pub(crate) short_writes: Vec<super::half_written::ShortWrite>,
    /// The short writes that the running boot has not finished yet.
    pub(super) unfinished: Vec<super::half_written::Unfinished>,
    /// The sectors where a crash left bytes that nobody wrote, not even as
    /// zeros, each with whether a write that is not durable yet covers it.
    pub(crate) garbage: BTreeMap<u64, bool>,
    /// The file was in a directory when the code gave the store there up
    /// (`record::give_up`). It ends when the code declares a record in the
    /// file, claims it, or opens it with no damage in it.
    pub(crate) given_up: bool,
    /// The sectors that a fault damaged while the file was in no store (the
    /// manifest of a machine). Such a fault costs every shard on the
    /// machine its copy, also one whose code repairs no damage, until the
    /// code writes the sectors again and syncs them, or the directory of the
    /// file is a store. Only the fault that
    /// lands sets it, so nothing that the code or a crash does later makes
    /// old damage cost more.
    pub(crate) struck: BTreeSet<u64>,
    /// The sectors that the program read wrong while the file was in no
    /// store, on a disk that holds them right. They cost what
    /// [`struck`](Self::struck) costs, until the code writes them, reads them
    /// right, or ends its boot. They are apart, so damage that costs nothing
    /// (a crash) on the same sector does not make them last.
    pub(crate) misread: BTreeSet<u64>,
    /// The sectors that read wrong only for some boots
    /// ([`FileImage::corrupt_reads`]), from a fault that landed while the file
    /// was in no store. They cost what [`struck`](Self::struck) costs while a
    /// byte there still reads wrong, and are apart for the same reason as
    /// [`misread`](Self::misread).
    pub(crate) wrong_for_boots: BTreeSet<u64>,
}

impl FileState {
    /// Whether a sector struck in no store is still damaged, in the cache or
    /// on the disk, or is still missing on the disk after a failed writeback.
    pub(crate) fn is_struck(&self) -> bool {
        let image = &self.image;
        self.struck
            .iter()
            .any(|sector| still_struck(image, *sector))
            || self.misread.iter().any(|sector| image.is_misread(*sector))
            || (self.wrong_for_boots.iter()).any(|sector| image.is_wrong_for_boots(*sector))
    }

    /// Whether a fault struck the file in no store, and nothing settled it
    /// yet.
    pub(crate) fn has_strikes(&self) -> bool {
        !(self.struck.is_empty() && self.misread.is_empty() && self.wrong_for_boots.is_empty())
    }

    /// No fault on the file costs the machine any more.
    pub(crate) fn clear_strikes(&mut self) {
        self.struck.clear();
        self.misread.clear();
        self.wrong_for_boots.clear();
    }

    /// Forget the struck sectors that the code repaired.
    pub(crate) fn forget_repaired_strikes(&mut self) {
        let image = &self.image;
        self.struck.retain(|sector| still_struck(image, *sector));
        self.misread.retain(|sector| image.is_misread(*sector));
        self.wrong_for_boots
            .retain(|sector| image.is_wrong_for_boots(*sector));
    }

    /// The program read `bytes` of the file right. What it read wrong there
    /// before is over, where no record is: it has the right bytes now, and a
    /// store that it deleted on the wrong ones is gone from the disk (the
    /// engine sees that for a store with a record or a claim). A record
    /// read wrong keeps its mark: a store may hold it lost in memory until it
    /// writes it again. `held` are the parts of `bytes` with such a record.
    /// A record that counts only for shards that repair nothing is not among
    /// them ([`StorageState::may_hold_lost`]): that store
    /// went on with another location, never writes this one again, and holds
    /// nothing lost.
    ///
    /// The limit: a program can still act on the wrong bytes after this, when
    /// another of its tasks read them right, or when it keeps in memory what
    /// it decided on them (a store that it does not run until its next boot,
    /// or a copy that it refused because rot took the other location between
    /// the two reads).
    /// The engine counts that copy, and can admit a fault on another one. The
    /// run can then be red with no fault of the code: a false alarm, never a
    /// missed one.
    pub(crate) fn end_misread(
        &mut self,
        bytes: &std::ops::Range<u64>,
        held: &[(std::ops::Range<u64>, crate::storage::keys::Key)],
    ) {
        for gap in gaps_in(held, bytes.clone()) {
            self.image.read_again(gap);
        }
        let image = &self.image;
        self.misread.retain(|sector| image.is_misread(*sector));
    }

    /// The boot that read the file ends, and what it read wrong with it.
    pub(crate) fn end_boot(&mut self) {
        self.image.end_boot();
        self.misread.clear();
    }

    /// The code opened the file: it is in use again, so new damage in it has
    /// a price. Damage that is there already was free, and stays free.
    pub(crate) fn end_give_up_when_opened(&mut self) {
        self.given_up &= self.image.has_damage();
    }
}

fn still_struck(image: &FileImage, sector: u64) -> bool {
    image.damage_marked(sector) || image.is_stranded(sector)
}

/// Writeback errors of one file, counted like the kernel's `errseq_t`.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct WritebackErrors {
    /// Writeback errors since the file was created.
    pub(crate) count: u64,
    /// `count` as of the last error any handle saw.
    pub(crate) reported: u64,
}

impl WritebackErrors {
    /// The `seen` mark of a handle opened now.
    pub(crate) fn seen_at_open(self, reporting: WritebackErrorReporting) -> u64 {
        match reporting {
            // An error nobody saw yet is visible to a new handle.
            WritebackErrorReporting::Errseq => self.reported,
            _ => self.count,
        }
    }

    /// Whether a sync on a handle with mark `seen` reports an error, and
    /// mark it seen.
    pub(crate) fn report(&mut self, seen: &mut u64, reporting: WritebackErrorReporting) -> bool {
        let unseen = match reporting {
            WritebackErrorReporting::Errseq | WritebackErrorReporting::OpenedBefore => {
                self.count > *seen
            }
            WritebackErrorReporting::FirstCaller => self.count > self.reported,
            WritebackErrorReporting::Silent => false,
        };
        if unseen {
            *seen = self.count;
            self.reported = self.count;
        }
        unseen
    }
}

#[derive(Debug)]
pub(crate) struct HandleState {
    pub(crate) file_id: FileId,
    pub(crate) options: OpenOptions,
    /// Alignment this handle enforces, fixed when the file was opened.
    pub(crate) constraints: IoConstraints,
    /// Whether the open actually got direct I/O.
    pub(crate) direct_io: bool,
    pub(crate) pending_ops: BTreeSet<OperationId>,
    pub(crate) is_closed: bool,
    /// The file's writeback error count this handle already saw.
    pub(crate) seen_writeback_errors: u64,
}

impl HandleState {
    pub(crate) fn new(
        file_id: FileId,
        options: OpenOptions,
        constraints: IoConstraints,
        direct_io: bool,
        seen_writeback_errors: u64,
    ) -> Self {
        Self {
            file_id,
            options,
            constraints,
            direct_io,
            pending_ops: BTreeSet::new(),
            is_closed: false,
            seen_writeback_errors,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingOpType {
    Read,
    Write,
    Sync,
    SetLen,
    Allocate,
}

impl PendingOpType {
    /// Whether the operation changes the file: a write, a sync, or a length
    /// change. Dropping its future does not undo it (see
    /// [`PendingStorageOp::detached`]); a dropped read is simply cancelled.
    pub(crate) fn is_mutation(self) -> bool {
        !matches!(self, Self::Read)
    }
}

/// One operation's place in its disk's queue, as `StorageEngine::enqueue` priced it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Queued {
    /// The process whose disk serves it.
    pub(crate) owner_ip: IpAddr,
    /// When it was issued, on the issuing process's clock.
    pub(crate) issued: Duration,
    /// The end of the stall it waited for (`issued` when none).
    pub(crate) stall_end: Duration,
    /// When the disk starts (or started) serving `service`.
    pub(crate) start: Duration,
    /// The work it needs from the disk from `start` on.
    pub(crate) service: Service,
    /// Its latency after its service on a healthy disk.
    pub(crate) base: Duration,
    /// The disk slowness it is priced at.
    pub(crate) slow: u32,
    /// When it completes.
    pub(crate) at: Duration,
    /// It left the in-flight set (a cancel, a crash) before the disk
    /// finished serving it: it still holds the disk, but nothing waits for
    /// its completion.
    pub(crate) gone: bool,
}

impl Queued {
    /// When the disk finishes serving it.
    pub(crate) fn done(&self) -> Duration {
        self.service.end(self.start, self.slow)
    }
}

/// The work of one operation, as the time it occupies its disk. A throttle
/// episode slows only the part of it that the disk does before the episode
/// ends.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Service {
    /// The time on a healthy disk.
    pub(crate) healthy: Duration,
    /// The time on a disk throttled from start to end.
    pub(crate) throttled: Duration,
    /// When the episode ends. Zero when none was active.
    pub(crate) throttle_end: Duration,
}

impl Service {
    /// When a disk that is `slow` times slower finishes the work it starts
    /// at `start`.
    pub(crate) fn end(&self, start: Duration, slow: u32) -> Duration {
        let throttled = self.time_throttled(start, slow);
        start
            .saturating_add(throttled)
            .saturating_add(self.left_after(throttled, slow).saturating_mul(slow))
    }

    /// The work left at `now` of what the disk started at `start`. Rounded
    /// down, so the rest never ends later than the whole.
    pub(crate) fn rest(&self, start: Duration, now: Duration, slow: u32) -> Self {
        let spent = now.saturating_sub(start);
        if now < self.throttle_end {
            let throttled = self.throttled.saturating_sub(per_speed(spent, slow));
            return Self {
                healthy: scale(self.healthy, throttled, self.throttled),
                throttled,
                throttle_end: self.throttle_end,
            };
        }
        let throttled = self.time_throttled(start, slow);
        let healthy = self
            .left_after(throttled, slow)
            .saturating_sub(per_speed(spent.saturating_sub(throttled), slow));
        Self {
            healthy,
            throttled: healthy,
            throttle_end: Duration::ZERO,
        }
    }

    /// How long the disk works on it throttled.
    fn time_throttled(&self, start: Duration, slow: u32) -> Duration {
        self.throttle_end
            .saturating_sub(start)
            .min(self.throttled.saturating_mul(slow))
    }

    /// The healthy work left once the disk worked on it for `time`,
    /// throttled.
    fn left_after(&self, time: Duration, slow: u32) -> Duration {
        let whole = self.throttled.saturating_mul(slow);
        self.healthy
            .saturating_sub(scale(self.healthy, time, whole))
    }
}

/// The work that a disk `slow` times slower does in `time`, rounded up.
fn per_speed(time: Duration, slow: u32) -> Duration {
    let work = time / slow.max(1);
    if work.saturating_mul(slow) < time {
        work.saturating_add(Duration::from_nanos(1))
    } else {
        work
    }
}

/// `time` times `part` over `whole`; zero when `whole` is.
fn scale(time: Duration, part: Duration, whole: Duration) -> Duration {
    if whole.is_zero() {
        Duration::ZERO
    } else if part >= whole {
        time
    } else {
        saturating_duration_from_secs(time.as_secs_f64() * part.as_secs_f64() / whole.as_secs_f64())
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::time::Duration;

    use super::Service;
    use crate::{OpenOptions, SimWorld, StorageFile, StorageProvider};

    fn ms(count: u64) -> Duration {
        Duration::from_millis(count)
    }

    /// 100 ms of work, ten times slower under a throttle that ends at
    /// `throttle_end` ms.
    fn throttled_until(throttle_end: u64) -> Service {
        Service {
            healthy: ms(100),
            throttled: ms(1000),
            throttle_end: ms(throttle_end),
        }
    }

    /// A deleted file uses its bytes until its last handle closes, and a
    /// machine pays for no file of another one.
    #[test]
    fn the_bytes_of_a_disk_are_those_of_its_reachable_files() {
        let machines = [1, 2].map(|last| IpAddr::from([10, 0, 1, last]));
        let mut sim = SimWorld::new_with_seed(3);
        let held = |sim: &SimWorld| {
            let world = sim.inner.read();
            machines.map(|ip| world.storage.state.file_bytes(ip))
        };
        let mut open = Vec::new();
        for (ip, len) in machines.into_iter().zip([4096, 12288]) {
            let provider = sim.storage_provider(ip);
            let file = sim
                .block_on(3, async move {
                    let file = provider.open("f", OpenOptions::create_write()).await?;
                    file.write_at(0, &vec![7; len]).await?;
                    file.sync_all().await?;
                    std::io::Result::Ok(file)
                })
                .expect("write");
            open.push(file);
        }
        let both = held(&sim);
        assert!(0 < both[0] && both[0] < both[1], "{both:?}");
        let provider = sim.storage_provider(machines[0]);
        sim.block_on(3, async move { provider.delete("f").await })
            .expect("delete");
        assert_eq!(held(&sim), both, "the handle holds the deleted file");
        open.remove(0);
        assert_eq!(held(&sim), [0, both[1]]);
    }

    #[test]
    fn a_throttle_slows_only_the_work_done_before_it_ends() {
        // (start, slowness, end of the throttle) and when the work is done.
        for ((start, slow, throttle_end), done) in [
            // No throttle, or one that ended before the work starts.
            ((0, 1, 0), 100),
            ((50, 7, 50), 750),
            // The throttle outlives the work.
            ((0, 1, 1000), 1000),
            ((0, 3, 9000), 3000),
            // It ends in the middle: 100 ms under it do 10 ms of the work.
            ((0, 1, 100), 190),
            ((20, 5, 120), 610),
        ] {
            let end = throttled_until(throttle_end).end(ms(start), slow);
            assert_eq!(
                end,
                ms(done),
                "start {start} slow {slow} until {throttle_end}"
            );
        }
    }

    #[test]
    fn the_rest_of_the_work_ends_when_the_whole_does() {
        for throttle_end in [0, 100, 250, 5000] {
            let work = throttled_until(throttle_end);
            let end = work.end(ms(0), 7);
            let mut now = Duration::ZERO;
            while now < end {
                let rest = work.rest(ms(0), now, 7);
                let rest_end = rest.end(now, 7);
                let off = end.saturating_sub(rest_end);
                assert!(off < Duration::from_micros(1), "{now:?}: off by {off:?}");
                // The parts of a throttled work are rounded to a nanosecond.
                assert!(rest_end <= end + Duration::from_nanos(7), "{now:?}");
                assert!(rest.end(now, 2) <= end, "faster is never later");
                now += Duration::from_nanos(3_700_013);
            }
        }
    }

    /// The disk works on a throttled operation also when it takes no time
    /// on a healthy disk.
    #[test]
    fn the_rest_keeps_the_throttle_of_work_that_is_free_on_a_healthy_disk() {
        let work = Service {
            healthy: Duration::ZERO,
            throttled: ms(100),
            throttle_end: ms(1000),
        };
        assert_eq!(work.rest(ms(0), ms(30), 1).end(ms(30), 1), ms(100));
    }

    #[test]
    fn work_without_end_stays_without_end() {
        let work = Service {
            healthy: Duration::MAX,
            throttled: Duration::MAX,
            throttle_end: ms(5),
        };
        assert_eq!(work.end(ms(1), 3), Duration::MAX);
        assert!(work.rest(ms(1), ms(9), 3).healthy > ms(1_000_000));
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PendingStorageOp {
    pub(crate) handle_id: HandleId,
    pub(crate) file_id: FileId,
    pub(crate) op_type: PendingOpType,
    pub(crate) offset: u64,
    pub(crate) len: usize,
    pub(crate) data: Option<Vec<u8>>,
    /// The process whose disk serves the operation.
    pub(crate) owner_ip: IpAddr,
    /// When the operation entered the disk; set at registration.
    pub(crate) issued_at: Duration,
    /// Who, if anyone, waits for it, and whether it will ever complete.
    pub(crate) wait: Wait,
    /// For a write: the keys of the records it writes (see
    /// [`RecordBook::keys_for_write`](super::records::RecordBook::keys_for_write)),
    /// which its bytes take when it lands.
    pub(crate) keys: Vec<(std::ops::Range<u64>, crate::storage::keys::Key)>,
    /// For a short write: the bytes the disk does not move, where they are
    /// not on the disk already (see `half_written.rs`).
    pub(crate) rest: Vec<std::ops::Range<u64>>,
    /// For a write: where the program wanted it to end. A short one ends
    /// before.
    pub(crate) asked_end: u64,
    /// For a sync: what it covers, taken when it was issued.
    pub(crate) sync_point: Option<crate::storage::image::SyncPoint>,
}

/// A namespace operation the engine applies when its completion runs.
#[derive(Debug, Clone)]
pub(crate) enum NamespaceOp {
    /// `open(2)`, with or without create.
    Open { path: String, options: OpenOptions },
    /// `unlink(2)`.
    Delete { path: String },
    /// `rename(2)`.
    Rename { from: String, to: String },
    /// `mkdir -p`.
    CreateDirAll { path: String },
    /// `fsync` of a directory.
    SyncDir { path: String },
}

/// One namespace operation in flight.
#[derive(Debug)]
pub(crate) struct PendingNamespaceOp {
    /// The process whose disk serves the operation.
    pub(crate) owner_ip: IpAddr,
    pub(crate) op: NamespaceOp,
    /// Who, if anyone, waits for it. A dropped namespace operation is
    /// detached and still lands, as a real `rename(2)` that a dropped
    /// future started still does.
    pub(crate) wait: Wait,
    /// For a directory sync: the process's names when it was issued.
    pub(crate) synced: Option<SyncedNames>,
}

/// The names one process sees at one moment: what a directory sync issued
/// then makes durable, in its directory.
#[derive(Debug, Clone, Default)]
pub(crate) struct SyncedNames {
    pub(crate) files: BTreeMap<Name, FileId>,
    pub(crate) directories: BTreeSet<Name>,
}

/// How an in-flight operation ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wait {
    /// Its completion is scheduled and its future waits for the result.
    Awaited,
    /// Parked on a failed disk, or a change submitted once the kill of its
    /// machine was decided: it has no scheduled completion and never
    /// completes.
    Parked,
    /// Its future was dropped and the mutation still lands: the completion
    /// stays scheduled and applies its effect, but stores no result and
    /// wakes nobody. A crash, a wipe, or shutdown still fails it like any
    /// in-flight operation, and closing its handle does not cancel it.
    Detached,
}

impl PendingStorageOp {
    /// Whether its future was dropped while it still lands.
    pub(crate) fn is_detached(&self) -> bool {
        self.wait == Wait::Detached
    }
}

/// Cumulative activity of one process's disk, as `/proc/diskstats` counts it.
///
/// An operation is in flight from its registration until it leaves
/// `pending_ops`, whatever the reason (completion, cancel, crash, shutdown);
/// a parked operation on a failed disk stays in flight. `io_ticks` grows
/// while at least one operation is in flight. Counts, bytes and times grow
/// only on a completed read or write. Nothing here is drawn from the seed.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DiskActivity {
    pub(crate) in_flight: u64,
    /// When `in_flight` last went from 0 to 1.
    pub(crate) busy_since: Duration,
    /// Busy time of the busy periods that ended.
    pub(crate) io_ticks_done: Duration,
    pub(crate) reads: u64,
    pub(crate) writes: u64,
    pub(crate) read_bytes: u64,
    pub(crate) write_bytes: u64,
    pub(crate) read_time: Duration,
    pub(crate) write_time: Duration,
}

impl DiskActivity {
    pub(crate) fn start(&mut self, now: Duration) {
        if self.in_flight == 0 {
            self.busy_since = now;
        }
        self.in_flight += 1;
    }

    pub(crate) fn finish(&mut self, now: Duration) {
        assert!(self.in_flight > 0, "disk activity: finish without start");
        self.in_flight -= 1;
        if self.in_flight == 0 {
            self.io_ticks_done += now.saturating_sub(self.busy_since);
        }
    }

    /// Busy time up to `now`, as the kernel computes it at read time. A
    /// sample never counts time after `now`.
    pub(crate) fn io_ticks(&self, now: Duration) -> Duration {
        if self.in_flight == 0 {
            self.io_ticks_done
        } else {
            self.io_ticks_done + now.saturating_sub(self.busy_since)
        }
    }
}

/// A name in a process's namespace: the owning process and the path.
pub(crate) type Name = (IpAddr, String);

/// The part of `names` that belongs to `ip`, in the order of the paths.
fn names_of_machine(
    names: &BTreeMap<Name, FileId>,
    ip: IpAddr,
) -> impl Iterator<Item = (&String, &FileId)> {
    names
        .range((ip, String::new())..)
        .take_while(move |((owner, _), _)| *owner == ip)
        .map(|((_, path), file_id)| (path, file_id))
}

/// A directory entry that a crash lost.
#[derive(Debug, Clone, Default)]
pub(crate) struct LostEntry {
    /// The shards that the keys of the lost file named: they have nothing
    /// to rebuild their copy from.
    pub(crate) shards: BTreeSet<Arc<str>>,
    /// Each shard that the entry's directory belonged to at some time since
    /// the loss (`StorageState::note_owners_of_lost_entries`), the claims of
    /// the lost file included. The entry costs them their copy. With no
    /// owner and no family, it costs every shard on the machine.
    pub(crate) owners: BTreeSet<Arc<str>>,
    /// The same, for the families that a file there is claimed for: the
    /// entry also costs a shard of the family declared later.
    pub(crate) families: BTreeSet<Arc<str>>,
    /// The claims on the lost files themselves: the shards, and the families.
    pub(crate) claims: [BTreeSet<Arc<str>>; 2],
    /// Set for the store of a family, lost while no shard named the machine:
    /// the entry costs nobody until a shard of the family comes. No other
    /// shard was there to lose anything.
    pub(crate) waits: bool,
    /// The files with a key or a claim that the crash left in the directory
    /// (`None` until the crash is resolved).
    pub(crate) files: Option<BTreeSet<FileId>>,
    /// Set for a directory that took files along: whether some of them say
    /// nothing about their store. The entry has its owners from these files
    /// and stands for them, so it is a store of its own: it shares no owner
    /// with the entries lost beside it.
    pub(crate) directory: Option<Unsaid>,
    /// Set for a name that held nothing: a directory with no file in it, or
    /// a file with no byte yet. The entry ends as soon as the machine names a
    /// store (`StorageState::names_stores`).
    pub(crate) empty: bool,
    /// What the name was.
    pub(crate) was: LostName,
}

/// What a name that a crash took was.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum LostName {
    /// A file.
    #[default]
    File,
    /// A directory that held no other directory: one store.
    Directory,
    /// A directory that held others: each may have been a store of its own.
    Tree,
}

impl LostEntry {
    /// Note the `claims` on a file that this entry stands for.
    pub(super) fn add_claims(&mut self, claims: &[BTreeSet<Arc<str>>; 2]) {
        for (mine, more) in self.claims.iter_mut().zip(claims) {
            mine.extend(more.iter().cloned());
        }
    }

    /// Whether the entry at `path` stands for nothing but files of the store
    /// in `directory`: a file there, or the directory itself.
    pub(crate) fn is_of_store(&self, path: &str, directory: &str) -> bool {
        match self.was {
            LostName::File => directory_of(path) == directory,
            LostName::Directory => path == directory,
            LostName::Tree => false,
        }
    }

    /// Whether no key and no claim of the lost file named a shard.
    pub(crate) fn names_no_shard(&self) -> bool {
        self.owners.is_empty()
            && self.families.is_empty()
            && self.shards.iter().all(|shard| shard.is_empty())
    }
}

/// What a lost directory held in stores that no key and no claim names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Unsaid {
    /// Every store there says whose it is.
    #[default]
    Nothing,
    /// Files with no key: they cost every shard on the machine that repairs
    /// its damage.
    Bytes,
    /// A record that names no shard: it may be of any copy, so it costs
    /// every shard on the machine.
    Record,
}

/// What the code of each machine claimed for its files, by normalized path.
type Claims = BTreeMap<IpAddr, BTreeMap<String, BTreeSet<Arc<str>>>>;

/// Mutable storage data owned by [`super::StorageEngine`].
///
/// The engine keeps its last read of each disk. A field that such a read takes
/// has its version in `DiskVersion` (see `kept.rs`).
#[derive(Debug)]
pub(crate) struct StorageState {
    pub(crate) next_file_id: u64,
    pub(crate) next_handle_id: u64,
    pub(crate) next_operation_id: u64,
    /// How many times the engine asked what a fault costs. Each answer reads
    /// the disk, so a test counts them.
    #[cfg(test)]
    pub(super) prices: std::sync::atomic::AtomicU64,
    pub(crate) config: StorageConfiguration,
    pub(crate) per_process_configs: BTreeMap<IpAddr, StorageConfiguration>,
    pub(crate) disk_episodes: BTreeMap<IpAddr, DiskDegradationState>,
    /// Faults the engine struck outside an action list (stall and throttle
    /// episodes, short transfers, lost directory entries) since the world
    /// last drained them into its fault timeline.
    pub(crate) loose_faults: Vec<crate::SimFaultEvent>,
    /// Disks that failed: every later operation on them parks forever. Only a
    /// crash or wipe of the owning process removes an entry.
    pub(crate) failed_disks: BTreeSet<IpAddr>,
    /// Machines whose kill is decided and lands a scheduler tick later: a
    /// change to their disk submitted from now on parks, so the kill costs
    /// what it was judged on. The kill removes the entry.
    pub(crate) kill_decided: BTreeSet<IpAddr>,
    /// Machines whose boot will end with its page cache, and still runs (the
    /// grace period of a graceful reboot, the tick before a restart in
    /// place): the disk makes no write of theirs short, because the end was
    /// judged without it. The end of the boot removes the entry.
    pub(crate) draining: BTreeSet<IpAddr>,
    pub(crate) files: BTreeMap<FileId, Versioned<FileState>>,
    /// Every file that [has strikes](FileState::has_strikes). It can also hold
    /// a file whose strikes ended, until the next
    /// [`settle_strikes`](Self::settle_strikes).
    pub(super) struck_files: BTreeSet<FileId>,
    /// The files that are Unix sockets, each with the owner of its disk (see
    /// `sockets.rs`). None of them is in `files`. A file with a name never
    /// leaves the one map for the other, so the version of the names stands
    /// for this one too.
    pub(crate) sockets: BTreeMap<FileId, IpAddr>,
    pub(crate) handles: BTreeMap<HandleId, HandleState>,
    /// The namespace as it is now, one per process: a name is a path *on a
    /// process's disk*, so two processes resolving the same relative path
    /// reach two files, as two machines would.
    pub(crate) path_to_file: Versioned<BTreeMap<Name, FileId>>,
    /// The namespace as it would survive a crash: entries promoted here by a
    /// directory sync. A create, delete, or rename changes `path_to_file`
    /// immediately and reaches this map only when the directory holding it is
    /// synced — file data durability and directory-entry durability are two
    /// different things.
    pub(crate) durable_paths: Versioned<BTreeMap<Name, FileId>>,
    /// Visible directories, excluding the implicit relative and absolute roots.
    pub(crate) directories: Versioned<BTreeSet<Name>>,
    /// Directory entries made durable by syncing their parent directory.
    pub(crate) durable_directories: BTreeSet<Name>,
    pub(crate) pending_ops: BTreeMap<OperationId, Versioned<PendingStorageOp>>,
    /// Namespace operations in flight (open, delete, rename,
    /// `create_dir_all`, `sync_dir`): they hold no handle, and they take
    /// effect when their completion runs.
    pub(crate) namespace_ops: BTreeMap<OperationId, Versioned<PendingNamespaceOp>>,
    /// Per-process disk queue: the time the disk finishes the work already
    /// submitted to it. A new operation starts its service at this time or
    /// later, so parallel operations wait for each other, as on a real
    /// device (the `FoundationDB` `DiskParameters::nextOperation`). A process
    /// absent here has an idle disk.
    pub(crate) busy_until: BTreeMap<IpAddr, Duration>,
    /// The clock of the caller of the current transition: the scheduler's
    /// for a completion, or the local clock of the process whose poll
    /// submits (see the CPU model, `crate::sim::cpu`). It may go back between
    /// two transitions, because a polling process's clock runs ahead of the
    /// scheduler's by the CPU time of its poll; every use is per process, and
    /// one process's clock never goes back.
    pub(crate) clock: Duration,
    /// Per-process disk activity counters (see [`DiskActivity`]).
    pub(crate) activity: BTreeMap<IpAddr, DiskActivity>,
    /// Per-process fault weights (see [`FaultFocus`]); a process without one
    /// weighs every sector 1.
    pub(crate) focus: BTreeMap<IpAddr, Arc<FaultFocus>>,
    /// The run's shard book, around the fault engine: damage to a disk that
    /// holds a copy lands only when the engine allows it (see
    /// `shards.rs`).
    pub(crate) shards: Option<crate::runner::shard::ShardBook>,
    /// Every `record!` declaration, and the ones waiting for their writes.
    pub(crate) records: super::records::RecordBook,
    /// The files that each machine's code claimed for a copy of a shard
    /// (`moonpool_buggify::record::claim`), by normalized path, each with
    /// every shard claimed on it: while the disk holds one, the machine
    /// holds those copies. A wipe forgets them.
    pub(crate) claims: Versioned<Claims>,
    /// The files that each machine's code claimed for a family of shards
    /// (`moonpool_buggify::record::claim_family`), by normalized path, each
    /// with every name prefix claimed on it: while the disk holds one, the
    /// machine holds a copy of every shard it is a member of whose name
    /// starts with one of them. A wipe forgets them.
    pub(crate) families: Versioned<Claims>,
    /// The claims that [`keep_owners`](Self::keep_owners) added for a shard
    /// that ended: the machine, the file and the shard.
    pub(crate) kept_owners: BTreeSet<(Name, Arc<str>)>,
    /// The directories whose store each machine's code gave up
    /// (`moonpool_buggify::record::give_up`), normalized: no file there
    /// holds a copy, until the code declares or claims one there again. A
    /// crash keeps them, a wipe forgets them.
    pub(crate) given_up: Versioned<BTreeMap<IpAddr, BTreeSet<String>>>,
    /// The files beside a record that the device or the end of a boot cut
    /// ([`note_cut`](Self::note_cut)), each with the number of the next
    /// file then: a record made durable in a later file ends the cut
    /// ([`end_fenced_cuts`](Self::end_fenced_cuts)).
    pub(crate) cut_files: Versioned<BTreeMap<(IpAddr, Arc<str>), FileId>>,
    /// The units of writes that are not durable and whole
    /// (`moonpool_buggify::record::unit`).
    pub(crate) units: Vec<Versioned<super::units::Unit>>,
    /// What the engine read off each disk (see `kept.rs`).
    pub(crate) kept: super::kept::KeptReads,
    /// The files that the code reads together, with the owner of the disk
    /// (see `units.rs`).
    pub(crate) linked: Versioned<BTreeSet<(IpAddr, Vec<std::sync::Arc<str>>)>>,
    /// The names and the links as they were when the links of each machine
    /// were last read ([`unlink_gone`](Self::unlink_gone)).
    pub(super) links_read: BTreeMap<IpAddr, [super::kept::Version; 3]>,
    /// Names whose directory entry a crash lost: a machine that holds a
    /// copy shows it damaged until a file is there again, or until the code
    /// deleted the whole store ([`forget_deleted_store`](Self::forget_deleted_store)).
    pub(crate) lost_entries: Versioned<BTreeMap<Name, LostEntry>>,
    /// Machines no storage fault may touch (see [`immune`](Self::immune)).
    pub(crate) immune: BTreeSet<IpAddr>,
    /// Every fault the disk has injected, oldest first, drained by the caller.
    pub(crate) fault_records: Vec<StorageFaultRecord>,
    /// What each simulated crash did, per file, drained by the caller.
    pub(crate) crash_reports: Vec<FileCrashReport>,
    /// Whether the barrier-violation family was ever armed.
    ///
    /// Latched rather than read back off the configuration, so disabling fault
    /// injection cannot turn a sector a pre-cutoff sync already lied about
    /// into an impossible-state panic in the crash oracle.
    pub(crate) barrier_violation_armed: bool,
    /// Per-process disk slowness of a gray failure (see
    /// [`Slowness`](crate::Slowness)): every latency of that disk is
    /// multiplied by it. A process absent here is healthy (factor 1).
    pub(crate) slow_factors: BTreeMap<IpAddr, u32>,
    /// Each operation the disk still serves (in flight, or gone with its
    /// service not finished) and its place in its disk's queue, so a disk
    /// that gets faster can replay the queue
    /// (`StorageEngine::set_slow_factor`).
    pub(crate) queued: BTreeMap<OperationId, Queued>,
    /// Per-process disk size limits (see [`DiskCapacity`]). A process absent
    /// here has a disk with no limit.
    pub(crate) capacities: BTreeMap<IpAddr, DiskCapacity>,
}

impl StorageState {
    pub(crate) fn new(config: StorageConfiguration) -> Self {
        Self {
            next_file_id: 0,
            next_handle_id: 0,
            next_operation_id: 0,
            #[cfg(test)]
            prices: std::sync::atomic::AtomicU64::new(0),
            config,
            per_process_configs: BTreeMap::new(),
            disk_episodes: BTreeMap::new(),
            loose_faults: Vec::new(),
            failed_disks: BTreeSet::new(),
            kill_decided: BTreeSet::new(),
            draining: BTreeSet::new(),
            files: BTreeMap::new(),
            struck_files: BTreeSet::new(),
            sockets: BTreeMap::new(),
            handles: BTreeMap::new(),
            path_to_file: BTreeMap::new().into(),
            durable_paths: BTreeMap::new().into(),
            directories: BTreeSet::new().into(),
            durable_directories: BTreeSet::new(),
            pending_ops: BTreeMap::new(),
            namespace_ops: BTreeMap::new(),
            busy_until: BTreeMap::new(),
            clock: Duration::ZERO,
            activity: BTreeMap::new(),
            slow_factors: BTreeMap::new(),
            queued: BTreeMap::new(),
            capacities: BTreeMap::new(),
            focus: BTreeMap::new(),
            shards: None,
            records: super::records::RecordBook::default(),
            claims: BTreeMap::new().into(),
            families: BTreeMap::new().into(),
            kept_owners: BTreeSet::new(),
            given_up: BTreeMap::new().into(),
            cut_files: BTreeMap::new().into(),
            units: Vec::new(),
            kept: super::kept::KeptReads::default(),
            linked: BTreeSet::new().into(),
            links_read: BTreeMap::new(),
            lost_entries: BTreeMap::new().into(),
            immune: BTreeSet::new(),
            fault_records: Vec::new(),
            crash_reports: Vec::new(),
            barrier_violation_armed: false,
        }
    }

    /// The id of the next file made on any disk.
    pub(crate) fn next_file(&mut self) -> FileId {
        let file_id = FileId(self.next_file_id);
        self.next_file_id += 1;
        file_id
    }

    /// Whether the file of a Unix socket is at `name`.
    pub(crate) fn is_socket(&self, name: &Name) -> bool {
        self.path_to_file
            .get(name)
            .is_some_and(|file_id| self.sockets.contains_key(file_id))
    }

    /// Whether a file with bytes is at `name`.
    pub(crate) fn is_file(&self, name: &Name) -> bool {
        self.path_to_file.contains_key(name) && !self.is_socket(name)
    }

    /// The names of `ip` as they are now, in order, each with its file.
    pub(super) fn names_from(&self, ip: IpAddr) -> impl Iterator<Item = (&String, &FileId)> {
        names_of_machine(&self.path_to_file, ip)
    }

    /// The names of `ip` that a crash can take away, or give back to another
    /// file: the disk does not hold them as they are now.
    pub(super) fn fresh_names(&self, ip: IpAddr) -> impl Iterator<Item = (&String, &FileId)> {
        // Both maps have the same order, so one walk reads the two.
        let mut durable = names_of_machine(&self.durable_paths, ip).peekable();
        self.names_from(ip).filter(move |(path, file_id)| {
            while durable.next_if(|(on_disk, _)| on_disk < path).is_some() {}
            durable.next_if(|(on_disk, _)| on_disk == path) != Some((*path, *file_id))
        })
    }

    /// The disk space the files `ip` owns use in all: the allocated bytes
    /// of every file with a visible name or an open handle, an unlinked file
    /// still open included. An unlinked, closed file uses none, even while
    /// its durable name can still bring it back at a crash: a real
    /// filesystem frees its blocks without a sync of the directory.
    pub(crate) fn file_bytes(&self, ip: IpAddr) -> u64 {
        let named = (self.names_from(ip)).map(|(_, file_id)| *file_id);
        let reached: BTreeSet<FileId> = named.chain(self.open_files()).collect();
        reached
            .iter()
            .filter_map(|file_id| self.files.get(file_id))
            .filter(|file| file.owner_ip == ip)
            .map(|file| file.image.allocated_bytes())
            .fold(0, u64::saturating_add)
    }

    /// The files an open handle still reaches. A closed handle whose dropped
    /// mutations are still landing reaches its file until the last one
    /// lands.
    pub(crate) fn open_files(&self) -> impl Iterator<Item = FileId> + '_ {
        self.handles
            .values()
            .filter(|handle| !handle.is_closed || !handle.pending_ops.is_empty())
            .map(|handle| handle.file_id)
    }

    /// The names `ip` sees now.
    pub(crate) fn names_of(&self, ip: IpAddr) -> SyncedNames {
        let first = (ip, String::new());
        SyncedNames {
            files: self
                .path_to_file
                .range(first.clone()..)
                .take_while(|((owner, _), _)| *owner == ip)
                .map(|(name, file_id)| (name.clone(), *file_id))
                .collect(),
            directories: self
                .directories
                .range(first..)
                .take_while(|(owner, _)| *owner == ip)
                .cloned()
                .collect(),
        }
    }

    pub(crate) fn config_for(&self, ip: IpAddr) -> &StorageConfiguration {
        self.per_process_configs.get(&ip).unwrap_or(&self.config)
    }

    /// Record one injected fault for the caller to inspect.
    pub(crate) fn record_fault(&mut self, record: StorageFaultRecord) {
        self.fault_records.push(record);
    }

    /// Whether no storage fault may touch `owner`'s disk: its group's
    /// [`only`](crate::SimulationBuilder::only) leaves out damage.
    pub(crate) fn immune(&self, owner: IpAddr) -> bool {
        self.immune.contains(&owner)
    }

    /// How much more likely than configured a random fault is to damage a
    /// sector of `owner`'s file at `path`: 0 on an immune machine, else
    /// the owner's [`FaultFocus`] weight (1 without one). The fault
    /// engine's rule is asked apart, only once a draw hits
    /// ([`allowed_sectors`](Self::allowed_sectors)), since pricing a
    /// fault reads the disk. Detached from the state so a file image can
    /// consult it while the engine holds the image mutably.
    pub(crate) fn weigher(&self, owner: IpAddr, path: &str) -> impl Fn(u64) -> f64 + use<> {
        let immune = self.immune(owner);
        let focus = self.focus.get(&owner).cloned();
        let path = path.to_string();
        move |sector| {
            if immune {
                return 0.0;
            }
            focus
                .as_ref()
                .map_or(1.0, |focus| focus.weight(&path, sector))
        }
    }

    /// The weight of a fault rolled once for a whole range: 0 if any sector
    /// is vetoed or immune, else the heaviest sector's weight.
    pub(crate) fn weight_range(
        &self,
        owner: IpAddr,
        path: &str,
        sectors: std::ops::Range<u64>,
    ) -> f64 {
        let mut heaviest = 0.0_f64;
        let weigh = self.weigher(owner, path);
        for sector in sectors {
            let weight = weigh(sector);
            if weight <= 0.0 {
                return 0.0;
            }
            heaviest = heaviest.max(weight);
        }
        heaviest
    }
}

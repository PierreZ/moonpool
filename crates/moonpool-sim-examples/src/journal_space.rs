//! A disk that fills up under the journal: the fault, what the node does
//! about it, and the oracle.
//!
//! On half of the seeds [`SmallDisk`] gives the node's disk a size now and
//! then: what its files use at that moment and some room more, for a few
//! seconds. The node fills the room, and its next batch has none:
//! `CommitError::NoSpace`. The journal then promises three things, and each
//! is checked:
//!
//! - nothing of the batch landed, and the journal still takes commits. The
//!   node drops the batch from its ledger, so a later open that finds any
//!   of it fails the run;
//! - a floor raise needs no room, and it is how the node frees some
//!   (`make_room`);
//! - the journal opens on a full disk. Sometimes the node restarts instead
//!   of raising its floor, and the open after that must not ask for room
//!   (judged in `journal::open`).
//!
//! The oracle must be able to refuse the error: a commit that reports a full
//! disk while the disk has room for everything it could have written fails
//! the run (`check_no_space`).

use std::time::Duration;

use async_trait::async_trait;
use moonpool_journal::{BLOCK, CommitError, MAX_KEY};
use moonpool_sim::{
    DiskCapacity, DiskSpace, FaultContext, FaultInjector, Providers, RandomProvider, RebootKind,
    SimContext, SimulationResult, StateHandle, SystemProvider, TimeProvider, assert_always,
    assert_reachable,
};

use crate::journal::{Ledger, Pending, Positions, Targets, Writer, u64_of};
use crate::journal_store::Store;

/// The [`StateHandle`] key of the count of size changes.
const CHANGES: &str = "journal_disk_changes";

/// The least room a disk has when it gets its size. The journal's reserve
/// is 32 KiB, and the journal may have given it back a moment ago to start
/// a file pair in it: another user of the disk that took that room too
/// would leave the pair none, which no journal can prevent.
const LEAST_ROOM: u64 = 32 << 10;

/// The room a commit may take past its own entries: the hints and the
/// padding of its blocks, the headers of a new pair, the reserve twice (a
/// roll gives it back, the next batch writes it again) and the zeros a file
/// grows by.
const OVERHEAD: u64 = 96 << 10;

/// Gives the node's disk a size now and then, on half of the seeds.
pub struct SmallDisk;

#[async_trait]
impl FaultInjector for SmallDisk {
    fn name(&self) -> &'static str {
        "small_disk"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        if ctx.random().random_bool(0.5) {
            return Ok(());
        }
        while !ctx.chaos_shutdown().is_cancelled() {
            let wait = Duration::from_millis(ctx.random().random_range(500..5000));
            let _ = ctx.time().sleep(wait).await;
            let Some(ip) = ctx.process_ips().into_iter().next() else {
                continue;
            };
            // Only a disk with a size counts what its files use.
            ctx.set_disk_capacity(&ip, Some(DiskCapacity::new(u64::MAX)))?;
            let Some(space) = ctx.disk_space(&ip)? else {
                // The recovery took every limit away: chaos is over.
                return Ok(());
            };
            let used = space.total_bytes - space.free_bytes;
            let room = ctx.random().random_range(LEAST_ROOM..256 << 10);
            ctx.set_disk_capacity(&ip, Some(DiskCapacity::new(used + room)))?;
            count_change(ctx.state());
            let hold = Duration::from_millis(ctx.random().random_range(1000..8000));
            let _ = ctx.time().sleep(hold).await;
            ctx.set_disk_capacity(&ip, None)?;
            count_change(ctx.state());
        }
        Ok(())
    }
}

/// How many times the disk's size changed.
fn changes(state: &StateHandle) -> u64 {
    state.get::<u64>(CHANGES).unwrap_or_default()
}

fn count_change(state: &StateHandle) {
    state.publish(CHANGES, changes(state) + 1);
}

/// The space of the node's disk, while the disk has a size.
pub(crate) fn space(ctx: &SimContext) -> Option<DiskSpace> {
    ctx.providers().system().sample("").ok()?.space
}

/// The disk's size before a commit, to judge its answer.
#[derive(Clone, Copy)]
pub(crate) struct Before(u64);

impl Before {
    /// Taken before the commit.
    pub(crate) fn a_commit(ctx: &SimContext) -> Self {
        Self(changes(ctx.state()))
    }
}

/// A commit that writes `payloads` answered [`CommitError::NoSpace`]: the
/// disk must have less room than the commit could have used.
///
/// The room is read after the commit, when the journal has cut off what it
/// wrote. A disk that changed its size since `before` says nothing about
/// the moment of the refusal, so it is not judged.
pub(crate) fn check_no_space(
    ctx: &SimContext,
    before: Before,
    payloads: impl Iterator<Item = usize>,
) {
    let Some(space) = space(ctx) else {
        // The limit went away with the change that counts it, or with the
        // end of chaos.
        return;
    };
    if before.0 != changes(ctx.state()) {
        return;
    }
    let most = payloads
        .map(|len| u64_of(len + MAX_KEY + 64))
        .fold(OVERHEAD, u64::saturating_add);
    assert_always!(
        space.free_bytes < most,
        "a commit reports a full disk only when it had no room",
        { "free" => space.free_bytes, "most" => most }
    );
    assert_reachable!("a commit found the disk full");
}

/// The disk is full, nothing is in flight in `ledger`, and the journal goes
/// on: restart now and then, else raise the floor, which frees the pairs
/// below it. The floor of a chain keeps its last block.
///
/// `cleared` is what a repair that found no room still has to clear: until
/// it does, each of those entries may read as before.
///
/// # Errors
/// The error of the floor raise.
pub(crate) async fn make_room(
    ctx: &SimContext,
    journal: &mut Store,
    ledger: &Ledger,
    (writer, cleared): (Writer, &Positions),
) -> Result<(), CommitError> {
    // The strikes hold the open to what the last batch left on the disk
    // while faults spared it: a refused batch moved that focus.
    Targets::shared(ctx.state()).set(None);
    // A caller that met a full disk waits before it tries again.
    let pause = Duration::from_millis(ctx.random().random_range(1..50));
    let _ = ctx.time().sleep(pause).await;
    if ctx.random().random_range(0..4) == 0 {
        assert_reachable!("the node restarted on a full disk");
        let kind = if ctx.random().random_bool(0.5) {
            RebootKind::Crash
        } else {
            RebootKind::KillKeepCache
        };
        let delay = Duration::from_millis(ctx.random().random_range(0..100));
        let _ = ctx.crash_self(kind, Some(delay));
        // Go on until the kill lands, as a caller that knows nothing of it.
    }
    let floor = journal.floor();
    let last = match writer {
        Writer::Random => floor + 48,
        Writer::Chain => match journal.positions().last() {
            Some(&(last, _)) if last > floor => last,
            // One block: nothing to give up. Wait for the disk.
            _ => return Ok(()),
        },
    };
    let raise = Pending {
        floor: Some(ctx.random().random_range(floor + 1..last + 1)),
        cleared: cleared.clone(),
        ..Pending::default()
    };
    ledger.start(raise.clone(), journal.last_batch());
    let answer = journal.commit(&raise.batch()).await;
    assert_always!(
        !matches!(answer, Err(CommitError::NoSpace { .. })),
        "a floor raise needs no room"
    );
    ledger.finish(raise, answer)?;
    assert_reachable!("the node raised its floor on a full disk");
    Ok(())
}

/// Whether the disk has less room than the two headers of a new pair.
pub(crate) fn is_full(ctx: &SimContext) -> bool {
    space(ctx).is_some_and(|space| space.free_bytes < u64_of(2 * BLOCK))
}

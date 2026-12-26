//! The edges of the [journal](crate::journal) example: the inputs that a
//! careful caller of `moonpool-journal` sends rarely or never, each with
//! what the journal promises for it.
//!
//! The node of the example draws batches that look like a replication
//! layer's: a few puts in a window above the floor, now and then a clear, a
//! floor raise or new metainfo. A journal that mishandles an input outside
//! that shape (a put below the floor, metainfo one byte too long, a clear
//! of an empty range, a read of a position that holds nothing) would never
//! meet it there. So each seed turns on a random subset of the edges below
//! (`Edges`, swarm testing), with a random rate, and the node sends them
//! among its ordinary calls, under the same faults.
//!
//! Three kinds of edge:
//!
//! - **A batch that the journal takes** (`Edge::batch`): two puts at one
//!   position (the later one wins), a clear of an empty range, below the
//!   floor or to the end of the positions, a floor at or below the one in
//!   force (a floor never goes down), empty metainfo or metainfo of exactly
//!   [`META_MAX`] bytes, a payload larger than a file pair, a put far above
//!   the floor or at `u64::MAX`, the last position, which a clear must reach. Each goes through
//!   the ledger like any batch, and the oracle of the example judges it.
//! - **A batch that the journal refuses before it writes anything**
//!   (`refuse`): a put below the floor, a put below the floor that the
//!   same batch raises, metainfo of [`META_MAX`] + 1 bytes, and
//!   [`MAX_BATCH_RECORDS`] + 1 writes, each with its exact error. Then the
//!   journal is not poisoned: an empty batch commits, and the floor, the
//!   metainfo and the positions are unchanged.
//! - **A call that reads or maintains** (`read`, `budget`): a read of a
//!   position that holds nothing, above the floor or below it (`Empty`, at
//!   that position), a replay of a part of the positions, of an empty range
//!   or of a reversed one (exactly the acknowledged positions in it), and a
//!   merge or a scrub with a budget of zero or of `u64::MAX`.
//!
//! At every boot the node may also open the directory under another
//! journal's id (never accepted) and create a journal over the one there
//! (`AlreadyExists`); after a failed commit, the next one must answer
//! `Poisoned`. The binary fails a run on either disk in which an edge was
//! never sent ([`MUST_REACH`]).

use std::ops::Bound;

use moonpool_journal::{
    CommitError, Durable, JournalId, MAX_BATCH_RECORDS, MAX_KEY, META_MAX, OpenError, ReadError,
};
use moonpool_sim::{RandomProvider, SimContext, StorageProvider, assert_always, assert_reachable};

use crate::journal::{Ledger, Pending, Value, check_stamp, id_of};
use crate::journal_store::{Keys, Ops, Store};

/// The [`StateHandle`](moonpool_sim::StateHandle) key of the seed's edges.
const EDGES: &str = "journal_edges";

/// A payload one byte longer than a whole file pair of
/// [`JournalConfig::small`](moonpool_journal::JournalConfig::small).
const BIG_PAYLOAD: usize = (64 << 10) + 1;

/// An input that a careful caller sends rarely or never.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Edge {
    /// Two puts at one position in one batch.
    DuplicatePut,
    /// A clear of an empty range.
    EmptyClear,
    /// A clear that starts below the floor.
    ClearBelowFloor,
    /// A clear from a position to `u64::MAX`, included.
    ClearToTheEnd,
    /// A floor equal to the one in force.
    FloorKept,
    /// A floor below the one in force.
    FloorLower,
    /// Empty metainfo.
    MetaEmpty,
    /// Metainfo of exactly [`META_MAX`] bytes.
    MetaMax,
    /// A payload larger than a file pair.
    BigPayload,
    /// A put 2^40 positions above the floor.
    FarPosition,
    /// A put at `u64::MAX`, the last position: a clear must reach it.
    LastPosition,
    /// A put below the floor: `BelowFloor`.
    BelowFloor,
    /// A put below the floor that the same batch raises: `BelowFloor`.
    BelowOwnFloor,
    /// Metainfo of [`META_MAX`] + 1 bytes: `MetaTooLarge`.
    MetaTooLarge,
    /// [`MAX_BATCH_RECORDS`] + 1 writes: `BatchTooLarge`.
    TooManyWrites,
    /// A put under a key of [`MAX_KEY`] + 1 bytes: `KeyTooLarge`, on a
    /// journal of byte keys.
    KeyTooLarge,
    /// A batch with nothing in it.
    EmptyBatch,
    /// A read of a position above the floor that holds nothing.
    ReadEmpty,
    /// A read of a position below the floor.
    ReadBelowFloor,
    /// A replay of a part of the positions.
    ReplayPart,
    /// A replay of an empty range.
    ReplayEmpty,
    /// A replay of a range whose start is above its end.
    ReplayReversed,
    /// A merge or a scrub with a budget of zero.
    BudgetZero,
    /// A merge or a scrub with a budget of `u64::MAX`.
    BudgetAll,
    /// An open of the directory under another journal's id.
    OpenOtherId,
    /// A create over the journal in the directory.
    CreateOver,
}

impl Edge {
    /// Every edge.
    pub(crate) const ALL: [Self; 26] = [
        Self::DuplicatePut,
        Self::EmptyClear,
        Self::ClearBelowFloor,
        Self::ClearToTheEnd,
        Self::FloorKept,
        Self::FloorLower,
        Self::MetaEmpty,
        Self::MetaMax,
        Self::BigPayload,
        Self::FarPosition,
        Self::LastPosition,
        Self::BelowFloor,
        Self::BelowOwnFloor,
        Self::MetaTooLarge,
        Self::TooManyWrites,
        Self::KeyTooLarge,
        Self::EmptyBatch,
        Self::ReadEmpty,
        Self::ReadBelowFloor,
        Self::ReplayPart,
        Self::ReplayEmpty,
        Self::ReplayReversed,
        Self::BudgetZero,
        Self::BudgetAll,
        Self::OpenOtherId,
        Self::CreateOver,
    ];

    /// Whether the edge is a batch that the journal takes.
    fn is_batch(self) -> bool {
        matches!(
            self,
            Self::DuplicatePut
                | Self::EmptyClear
                | Self::ClearBelowFloor
                | Self::ClearToTheEnd
                | Self::FloorKept
                | Self::FloorLower
                | Self::MetaEmpty
                | Self::MetaMax
                | Self::BigPayload
                | Self::FarPosition
                | Self::LastPosition
        )
    }

    /// Whether the edge is a batch that the journal refuses, or the empty
    /// batch, which it takes and which changes nothing: both are judged by
    /// [`refuse`], which checks that nothing changed after them.
    fn is_refusal(self) -> bool {
        matches!(
            self,
            Self::BelowFloor
                | Self::BelowOwnFloor
                | Self::MetaTooLarge
                | Self::TooManyWrites
                | Self::KeyTooLarge
                | Self::EmptyBatch
        )
    }

    /// Whether the edge is a read.
    fn is_read(self) -> bool {
        matches!(
            self,
            Self::ReadEmpty
                | Self::ReadBelowFloor
                | Self::ReplayPart
                | Self::ReplayEmpty
                | Self::ReplayReversed
        )
    }

    /// Changes `pending`, a batch drawn at `floor` for commit `version`,
    /// so that it holds this edge. An edge that needs a floor above zero,
    /// or a put to copy, does nothing without one.
    pub(crate) fn batch(
        self,
        ctx: &SimContext,
        pending: &mut Pending,
        (floor, version): (u64, u64),
    ) {
        let random = ctx.random();
        match self {
            Self::DuplicatePut => {
                let Some(&(position, _)) = pending.puts.first() else {
                    return;
                };
                // Another id: the oracle tells the two values apart.
                let mut id = id_of(position, version);
                id[16] = 1;
                pending.puts.push((position, (id, payload(ctx, 0..64))));
                assert_reachable!("journal edge: two puts at one position");
            }
            Self::EmptyClear => {
                let start = floor + random.random_range(0..96);
                // An inclusive range whose start is past its end.
                pending.clears.push(start + 1..=start);
                assert_reachable!("journal edge: a clear of an empty range");
            }
            Self::ClearBelowFloor => {
                if floor == 0 {
                    return;
                }
                let start = floor - random.random_range(1..floor.min(8) + 1);
                pending
                    .clears
                    .push(start..=floor + random.random_range(0..3));
                assert_reachable!("journal edge: a clear from below the floor");
            }
            Self::ClearToTheEnd => {
                let start = floor + random.random_range(48..96);
                pending.clears.push(start..=u64::MAX);
                assert_reachable!("journal edge: a clear to the last position");
            }
            Self::FloorKept => {
                pending.floor = Some(floor);
                assert_reachable!("journal edge: a floor equal to the one in force");
            }
            Self::FloorLower => {
                if floor == 0 {
                    return;
                }
                pending.floor = Some(random.random_range(0..floor));
                assert_reachable!("journal edge: a floor below the one in force");
            }
            Self::MetaEmpty => {
                pending.meta = Some(Vec::new());
                assert_reachable!("journal edge: empty metainfo");
            }
            Self::MetaMax => {
                pending.meta = Some(vec![b'm'; META_MAX]);
                assert_reachable!("journal edge: metainfo of exactly META_MAX bytes");
            }
            Self::BigPayload => {
                let position = floor + random.random_range(0..96);
                pending.puts.retain(|(p, _)| *p != position);
                let value = (
                    id_of(position, version),
                    payload(ctx, BIG_PAYLOAD..BIG_PAYLOAD + 4096),
                );
                pending.puts.push((position, value));
                assert_reachable!("journal edge: a payload larger than a file pair");
            }
            Self::FarPosition => {
                let position = floor + (1 << 40) + random.random_range(0..4);
                put(ctx, pending, position, version);
                assert_reachable!("journal edge: a put 2^40 positions above the floor");
            }
            Self::LastPosition => {
                put(ctx, pending, u64::MAX, version);
                assert_reachable!("journal edge: a put at u64::MAX");
            }
            _ => {}
        }
    }
}

/// A put of a fresh value at `position`, unless the batch has one there.
fn put(ctx: &SimContext, pending: &mut Pending, position: u64, version: u64) {
    if pending.puts.iter().all(|(p, _)| *p != position) {
        let value: Value = (id_of(position, version), payload(ctx, 0..64));
        pending.puts.push((position, value));
    }
}

/// Random bytes, of a length drawn in `len`.
fn payload(ctx: &SimContext, len: std::ops::Range<usize>) -> Vec<u8> {
    let random = ctx.random();
    let len = random.random_range(len);
    (0..len).map(|_| random.random::<u8>()).collect()
}

/// The edges a seed turns on, and how often the node sends one.
#[derive(Clone, Debug)]
pub(crate) struct Edges {
    on: Vec<Edge>,
    rate: f64,
}

impl Edges {
    /// The iteration's edges, drawn on first use: each edge is on with
    /// odds of three in four, and the rate is one of a few.
    pub(crate) fn shared(ctx: &SimContext) -> Self {
        if let Some(edges) = ctx.state().get::<Self>(EDGES) {
            return edges;
        }
        let random = ctx.random();
        let on = Edge::ALL
            .into_iter()
            .filter(|_| random.random_bool(0.75))
            .collect();
        let rate = [0.02, 0.05, 0.1, 0.2][random.random_range(0..4)];
        let edges = Self { on, rate };
        ctx.state().publish(EDGES, edges.clone());
        edges
    }

    /// Whether `edge` is on in this seed.
    pub(crate) fn has(&self, edge: Edge) -> bool {
        self.on.contains(&edge)
    }

    /// An edge for this step of the node, if the rate draws one: one of
    /// the edges on that `fits` takes.
    fn pick(&self, ctx: &SimContext, fits: impl Fn(Edge) -> bool) -> Option<Edge> {
        let random = ctx.random();
        if !random.random_bool(self.rate) {
            return None;
        }
        let fitting: Vec<Edge> = self.on.iter().copied().filter(|e| fits(*e)).collect();
        if fitting.is_empty() {
            return None;
        }
        Some(fitting[random.random_range(0..fitting.len())])
    }

    /// A batch edge for the next commit, if any.
    pub(crate) fn batch(&self, ctx: &SimContext) -> Option<Edge> {
        self.pick(ctx, Edge::is_batch)
    }

    /// A refusal or a read for this step, if any.
    pub(crate) fn call(&self, ctx: &SimContext) -> Option<Edge> {
        self.pick(ctx, |edge| edge.is_refusal() || edge.is_read())
    }

    /// The budget of a merge or a scrub: zero or `u64::MAX` on the budget
    /// edges, else a random one.
    pub(crate) fn budget(&self, ctx: &SimContext) -> u64 {
        match self.pick(ctx, |edge| {
            matches!(edge, Edge::BudgetZero | Edge::BudgetAll)
        }) {
            Some(Edge::BudgetZero) => {
                assert_reachable!("journal edge: a merge or a scrub with a budget of zero");
                0
            }
            Some(_) => {
                assert_reachable!("journal edge: a merge or a scrub with a budget of u64::MAX");
                u64::MAX
            }
            None => ctx.random().random_range(0..64_000_u64),
        }
    }
}

/// Sends `edge`, a refusal or a read, to `journal`, and checks its answer.
///
/// # Errors
/// An I/O error of the provider, which ends the opening;
/// [`CommitError::DoubleFault`] for a live write that lost both copies.
pub(crate) async fn call(
    ctx: &SimContext,
    journal: &mut Store,
    ledger: &Ledger,
    edge: Edge,
) -> Result<(), CommitError> {
    if edge.is_refusal() {
        refuse(journal, ledger, (edge, Keys::shared(ctx))).await;
        Ok(())
    } else {
        read(ctx, journal, ledger, edge).await
    }
}

/// A batch that the journal refuses before it writes anything, with its
/// exact error. Then the journal is not poisoned and nothing changed.
async fn refuse(journal: &mut Store, ledger: &Ledger, (edge, keys): (Edge, Keys)) {
    let floor = journal.floor();
    let mut batch = Ops::new();
    let answer = match edge {
        Edge::BelowFloor => {
            if floor == 0 {
                return;
            }
            batch.put(floor - 1, [7; moonpool_journal::ID_SIZE], b"below".to_vec());
            let answer = journal.commit(&batch).await;
            assert_always!(
                matches!(answer, Err(CommitError::BelowFloor { key: position, floor: f })
                    if position == floor - 1 && f == floor),
                "a put below the floor is refused as BelowFloor",
                { "answer" => format!("{answer:?}") }
            );
            assert_reachable!("journal edge: a put below the floor");
            answer
        }
        Edge::BelowOwnFloor => {
            let raised = floor + 4;
            batch.truncate_prefix(raised);
            batch.put(
                raised - 1,
                [7; moonpool_journal::ID_SIZE],
                b"below".to_vec(),
            );
            let answer = journal.commit(&batch).await;
            assert_always!(
                matches!(answer, Err(CommitError::BelowFloor { key: position, floor: f })
                    if position == raised - 1 && f == raised),
                "a put below the floor its own batch raises is refused as BelowFloor",
                { "answer" => format!("{answer:?}") }
            );
            assert_reachable!("journal edge: a put below the floor its batch raises");
            answer
        }
        Edge::MetaTooLarge => {
            batch.set_meta(vec![b'm'; META_MAX + 1]);
            let answer = journal.commit(&batch).await;
            assert_always!(
                matches!(answer, Err(CommitError::MetaTooLarge { len }) if len == META_MAX + 1),
                "metainfo above META_MAX is refused as MetaTooLarge",
                { "answer" => format!("{answer:?}") }
            );
            assert_reachable!("journal edge: metainfo of META_MAX + 1 bytes");
            answer
        }
        Edge::TooManyWrites => {
            let start = floor + 1000;
            for position in start..=start + crate::journal::u64_of(MAX_BATCH_RECORDS) {
                batch.clear(position..=position, position);
            }
            let answer = journal.commit(&batch).await;
            assert_always!(
                matches!(answer, Err(CommitError::BatchTooLarge)),
                "a batch of more than MAX_BATCH_RECORDS writes is refused as BatchTooLarge",
                { "answer" => format!("{answer:?}") }
            );
            assert_reachable!("journal edge: a batch of MAX_BATCH_RECORDS + 1 writes");
            answer
        }
        Edge::KeyTooLarge => {
            if keys != Keys::Bytes {
                return;
            }
            key_too_large(journal).await
        }
        _ => Ok(()),
    };
    // The refused batch wrote nothing and left the journal usable: an
    // empty batch commits (it writes nothing either), and the floor, the
    // metainfo and the positions are the acknowledged ones.
    let empty = journal.commit(&Ops::new()).await;
    assert_always!(
        empty.is_ok(),
        "an empty batch commits, after a refusal too",
        { "answer" => format!("{empty:?}"), "after" => format!("{answer:?}") }
    );
    if edge == Edge::EmptyBatch {
        assert_reachable!("journal edge: an empty batch");
    }
    let (acked, acked_floor, meta) = ledger.view();
    assert_always!(
        journal.floor() == acked_floor && journal.meta() == meta.as_slice(),
        "a refused batch changes neither the floor nor the metainfo"
    );
    assert_always!(
        journal
            .positions()
            .into_iter()
            .map(|(p, _)| p)
            .eq(acked.keys().copied()),
        "a refused batch changes no position"
    );
}

/// A put under a key of `MAX_KEY` + 1 bytes, to a journal of byte keys:
/// refused as `KeyTooLarge` before anything is written.
async fn key_too_large(journal: &mut Store) -> Result<(), CommitError> {
    let mut batch = Ops::new();
    batch.put_long_key(MAX_KEY + 1);
    let answer = journal.commit(&batch).await;
    assert_always!(
        matches!(answer, Err(CommitError::KeyTooLarge { len }) if len == MAX_KEY + 1),
        "a key above the limit is refused as KeyTooLarge",
        { "answer" => format!("{answer:?}") }
    );
    assert_reachable!("journal edge: a key of MAX_KEY + 1 bytes");
    answer
}

/// A read or a replay that the oracle knows the answer to: positions that
/// hold nothing read as `Empty`, and a replay returns exactly the
/// acknowledged positions in its range.
async fn read(
    ctx: &SimContext,
    journal: &mut Store,
    ledger: &Ledger,
    edge: Edge,
) -> Result<(), CommitError> {
    let random = ctx.random();
    let (acked, floor, _) = ledger.view();
    let range: (Bound<u64>, Bound<u64>) = match edge {
        Edge::ReadEmpty | Edge::ReadBelowFloor => {
            let position = if edge == Edge::ReadEmpty {
                let candidate = floor + random.random_range(0..256);
                if acked.contains_key(&candidate) {
                    return Ok(());
                }
                assert_reachable!("journal edge: a read of a position that holds nothing");
                candidate
            } else {
                if floor == 0 {
                    return Ok(());
                }
                assert_reachable!("journal edge: a read below the floor");
                random.random_range(0..floor)
            };
            let answer = journal.read(position).await;
            assert_always!(
                matches!(answer, Err(ReadError::Empty { key: p }) if p == position),
                "a position that holds nothing reads as Empty",
                { "position" => position, "answer" => format!("{answer:?}") }
            );
            return Ok(());
        }
        Edge::ReplayPart => {
            let start = floor + random.random_range(0..96);
            let end = start + random.random_range(1..96);
            match random.random_range(0..3) {
                0 => (Bound::Included(start), Bound::Excluded(end)),
                1 => (Bound::Excluded(start), Bound::Included(end)),
                _ => (Bound::Included(start), Bound::Unbounded),
            }
        }
        Edge::ReplayEmpty => {
            let at = floor + random.random_range(0..96);
            (Bound::Included(at), Bound::Excluded(at))
        }
        Edge::ReplayReversed => {
            let start = floor + random.random_range(1..96);
            let end = random.random_range(0..start);
            (Bound::Included(start), Bound::Excluded(end))
        }
        _ => return Ok(()),
    };
    let replay = journal.replay(ctx, range).await;
    let replay = replay.map_err(|error| CommitError::Io {
        error,
        durable: Durable::No,
    })?;
    let positions: Vec<u64> = replay.iter().map(|(p, _)| *p).collect();
    let want: Vec<u64> = acked
        .keys()
        .copied()
        .filter(|p| std::ops::RangeBounds::contains(&range, p))
        .collect();
    assert_always!(
        positions == want,
        "a replay returns exactly the acknowledged positions in its range",
        { "replay" => positions.len(), "acked" => want.len() }
    );
    let mut lost = None;
    for (position, answer) in replay {
        if let Err(ReadError::DoubleFault { key }) = answer {
            lost.get_or_insert(key);
            continue;
        }
        if let Ok(entry) = answer {
            check_stamp(position, &entry.id, entry.stamp);
            assert_always!(
                acked.get(&position) == Some(&(entry.id, entry.payload)),
                "a replay of a part reads each position's acknowledged value",
                { "position" => position }
            );
        }
    }
    match edge {
        Edge::ReplayPart => assert_reachable!("journal edge: a replay of a part of the positions"),
        Edge::ReplayEmpty => assert_reachable!("journal edge: a replay of an empty range"),
        _ => assert_reachable!("journal edge: a replay of a reversed range"),
    }
    // Once the other positions are judged.
    match lost {
        Some(key) => Err(CommitError::DoubleFault { key }),
        None => Ok(()),
    }
}

/// At a boot, before the node opens its journal: an open under another
/// journal's id never opens these files, and a create over a journal is
/// refused.
pub(crate) async fn at_boot(ctx: &SimContext, edges: &Edges, dir: &str, id: JournalId) {
    let provider = ctx.storage().clone();
    let config = crate::journal::config();
    let meta = format!("{dir}/meta");
    if edges.has(Edge::OpenOtherId) && ctx.random().random_bool(0.3) {
        let held = provider.exists(&meta).await.unwrap_or(false);
        let other = JournalId(id.0 ^ 1);
        let answer = Store::open(
            provider.clone(),
            (dir, other, config.clone()),
            Keys::shared(ctx),
        )
        .await;
        assert_always!(
            !matches!(answer, Ok(Some(_))),
            "an open under another journal's id never opens its files"
        );
        if held {
            // A journal is there: the open refuses it (or meets damage or
            // an I/O error first), never answers that nothing is there.
            assert_always!(
                matches!(&answer, Err(OpenError::WrongJournal { .. } | OpenError::Io(_)))
                    || matches!(&answer, Err(error) if error.is_evidence()),
                "an open under another journal's id refuses the journal there",
                { "answer" => format!("{:?}", answer.as_ref().err()) }
            );
        }
        if matches!(answer, Err(OpenError::WrongJournal { .. })) {
            assert_reachable!("journal edge: an open under another journal's id");
        }
    }
    if edges.has(Edge::CreateOver) && ctx.random().random_bool(0.3) {
        // Only over a journal: in an empty directory a create succeeds,
        // which is the node's own path.
        if provider.exists(&meta).await.unwrap_or(false) {
            let answer = Store::create(provider, (dir, id, config), Keys::shared(ctx), b"").await;
            assert_always!(
                matches!(answer, Err(OpenError::AlreadyExists | OpenError::Io(_))),
                "a create over a journal is refused as AlreadyExists",
                { "answer" => format!("{:?}", answer.as_ref().err()) }
            );
            if matches!(answer, Err(OpenError::AlreadyExists)) {
                assert_reachable!("journal edge: a create over a journal");
            }
        }
    }
}

/// What a run on either disk must reach, besides the example's own marks.
pub const MUST_REACH: [&str; 28] = [
    "journal edge: a commit after a failed one",
    "journal edge: two puts at one position",
    "journal edge: a clear of an empty range",
    "journal edge: a clear from below the floor",
    "journal edge: a clear to the last position",
    "journal edge: a floor equal to the one in force",
    "journal edge: a floor below the one in force",
    "journal edge: empty metainfo",
    "journal edge: metainfo of exactly META_MAX bytes",
    "journal edge: a payload larger than a file pair",
    "journal edge: a put 2^40 positions above the floor",
    "journal edge: a put at u64::MAX",
    "journal edge: a clear removes an earlier put at u64::MAX",
    "journal edge: a put below the floor",
    "journal edge: a put below the floor its batch raises",
    "journal edge: metainfo of META_MAX + 1 bytes",
    "journal edge: a batch of MAX_BATCH_RECORDS + 1 writes",
    "journal edge: a key of MAX_KEY + 1 bytes",
    "journal edge: an empty batch",
    "journal edge: a read of a position that holds nothing",
    "journal edge: a read below the floor",
    "journal edge: a replay of a part of the positions",
    "journal edge: a replay of an empty range",
    "journal edge: a replay of a reversed range",
    "journal edge: a merge or a scrub with a budget of zero",
    "journal edge: a merge or a scrub with a budget of u64::MAX",
    "journal edge: an open under another journal's id",
    "journal edge: a create over a journal",
];

//! The [journal](crate::journal) example's view of `moonpool-journal`:
//! positions, whatever the journal is keyed by.
//!
//! The example reasons in `u64` positions: its ledger, its oracle and its
//! strikes. Each seed draws what the journal under test is keyed by
//! ([`Keys`]): `u64` positions as they are, or byte keys, one per position,
//! through an order-preserving map ([`key_of`]). The map keeps the order
//! of the positions, so a range of positions, a floor and a clear mean the
//! same thing in either journal, and the oracle stays the same. The byte
//! keys have every length the format cares about: the empty key (position
//! 0, a prefix of every other key), keys that fit in a hint slot, keys of
//! exactly [`INLINE_KEY`] and [`INLINE_KEY`] + 1 bytes, long keys in the
//! key area, and keys of exactly [`MAX_KEY`] bytes.
//!
//! Every put carries a stamp, which the caller gives and the journal never
//! makes up. The example draws it from the put's id ([`stamp_of`]), from an
//! alphabet of stamps that break a careless journal (zero, `u64::MAX`,
//! rising, falling, the position, one value for all), and checks it on
//! every entry and every report of damage it reads back.

use std::ops::{Bound, RangeBounds};

use moonpool_journal::{
    Batch, CommitError, Entry, INLINE_KEY, Id, Journal, JournalConfig, JournalId, Key, Layout,
    MAX_KEY, Merge, OpenError, ReadError, Recovery, Replay, Scrub, ScrubError, State,
};
use moonpool_sim::{
    RandomProvider, SimContext, SimStorageProvider, assert_always, assert_reachable,
};

/// The [`StateHandle`](moonpool_sim::StateHandle) key of the seed's keys.
const KEYS: &str = "journal_keys";

/// What a seed's journal is keyed by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keys {
    /// `u64` positions.
    Numbers,
    /// Byte keys, one per position ([`key_of`]).
    Bytes,
}

impl Keys {
    /// The iteration's keys, drawn on first use: a coin per seed.
    pub(crate) fn shared(ctx: &SimContext) -> Self {
        if let Some(keys) = ctx.state().get::<Self>(KEYS) {
            return keys;
        }
        let keys = if ctx.random().random_bool(0.5) {
            Self::Bytes
        } else {
            Self::Numbers
        };
        ctx.state().publish(KEYS, keys);
        keys
    }

    /// The record id the journal declares for `position`
    /// (`Key::record_id`): what the simulator counts damage in.
    pub(crate) fn record_id(self, position: u64) -> u64 {
        match self {
            Self::Numbers => position,
            Self::Bytes => key_of(position).record_id(),
        }
    }
}

/// A mix of `value`'s bits (`SplitMix64`'s finalizer).
fn mix(value: u64) -> u64 {
    let mut z = value.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The byte key of `position`. Position 0 is the empty key. Any other is
/// the length of the position's big-endian bytes without leading zeros,
/// those bytes, then filler bytes drawn from the position. A shorter
/// number has a smaller first byte, and two numbers of one length compare
/// as their bytes, so byte order is the order of the positions; the
/// filler never decides, since two positions differ before it.
#[must_use]
pub fn key_of(position: u64) -> Vec<u8> {
    if position == 0 {
        return Vec::new();
    }
    let bytes = position.to_be_bytes();
    let skip = bytes.iter().take_while(|b| **b == 0).count();
    let digits = &bytes[skip..];
    let head = 1 + digits.len();
    let h = mix(position);
    // A draw below `n`, as a length.
    let below = |n: u64| usize::try_from((h >> 16) % n).unwrap_or(0);
    let total = if h.is_multiple_of(64) {
        MAX_KEY
    } else {
        match (h >> 8) % 8 {
            0..=2 => head,
            3 | 4 => head + below(40),
            5 => INLINE_KEY + below(2),
            _ => INLINE_KEY + 1 + below(600),
        }
    };
    let mut key = Vec::with_capacity(total.max(head));
    key.push(u8::try_from(digits.len()).unwrap_or(u8::MAX));
    key.extend_from_slice(digits);
    let mut state = h;
    while key.len() < total {
        state = mix(state);
        key.extend_from_slice(&state.to_le_bytes()[..(total - key.len()).min(8)]);
    }
    key
}

/// The position whose byte key is `key` ([`key_of`] read back).
///
/// # Panics
/// On bytes [`key_of`] never makes: the journal returned a key no put
/// wrote.
#[must_use]
pub fn position_of(key: &[u8]) -> u64 {
    let Some((&len, rest)) = key.split_first() else {
        return 0;
    };
    let len = usize::from(len);
    assert!(
        (1..=8).contains(&len) && rest.len() >= len,
        "a byte key the example never wrote: {key:02x?}"
    );
    let mut bytes = [0; 8];
    bytes[8 - len..].copy_from_slice(&rest[..len]);
    let position = u64::from_be_bytes(bytes);
    assert!(
        key_of(position) == key,
        "a byte key the example never wrote: {key:02x?}"
    );
    position
}

/// The stamp of the put whose id is `id`: one of an alphabet a careless
/// journal mishandles, the same for the same id every time.
#[must_use]
pub fn stamp_of(id: &Id) -> u64 {
    let word = |at: usize| {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&id[at..at + 8]);
        u64::from_le_bytes(bytes)
    };
    let (position, version, extra) = (word(0), word(8), word(16));
    let h = mix(position ^ version.rotate_left(17) ^ extra.rotate_left(41));
    match h % 6 {
        0 => 0,
        1 => u64::MAX,
        2 => version,
        3 => u64::MAX - version,
        4 => position,
        _ => 7,
    }
}

/// A key type of the example: `u64` or `Vec<u8>`, mapped to positions.
pub(crate) trait SimKey: Key {
    /// The key of `position`.
    fn of(position: u64) -> Self;
    /// The position of this key.
    fn position(&self) -> u64;
}

impl SimKey for u64 {
    fn of(position: u64) -> Self {
        position
    }

    fn position(&self) -> u64 {
        *self
    }
}

impl SimKey for Vec<u8> {
    fn of(position: u64) -> Self {
        key_of(position)
    }

    fn position(&self) -> u64 {
        position_of(self)
    }
}

/// A clear in positions: its bounds and its stamp.
type Clear = ((Bound<u64>, Bound<u64>), u64);

/// A batch in positions, as the example draws it; [`Store::commit`] turns
/// it into the journal's own batch. A put's stamp is [`stamp_of`] its id.
#[derive(Default)]
pub(crate) struct Ops {
    puts: Vec<(u64, Id, Vec<u8>)>,
    clears: Vec<Clear>,
    floor: Option<u64>,
    meta: Option<Vec<u8>>,
    /// A key too long for the journal, as a put: the byte journal refuses
    /// it with `KeyTooLarge`.
    long_key: Option<usize>,
}

impl Ops {
    /// An empty batch.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// A put of `payload` under `id` at `position`.
    pub(crate) fn put(&mut self, position: u64, id: Id, payload: Vec<u8>) -> &mut Self {
        self.puts.push((position, id, payload));
        self
    }

    /// A clear of `range`, stamped `stamp`.
    pub(crate) fn clear(
        &mut self,
        range: impl std::ops::RangeBounds<u64>,
        stamp: u64,
    ) -> &mut Self {
        self.clears.push((
            (range.start_bound().cloned(), range.end_bound().cloned()),
            stamp,
        ));
        self
    }

    /// A floor raise.
    pub(crate) fn truncate_prefix(&mut self, floor: u64) -> &mut Self {
        self.floor = Some(self.floor.map_or(floor, |f| f.max(floor)));
        self
    }

    /// New metainfo.
    pub(crate) fn set_meta(&mut self, meta: Vec<u8>) -> &mut Self {
        self.meta = Some(meta);
        self
    }

    /// A put under a key of `len` bytes, which no position has.
    pub(crate) fn put_long_key(&mut self, len: usize) -> &mut Self {
        self.long_key = Some(len);
        self
    }

    /// The journal's batch. The order of the writes is the order of the
    /// calls, within puts and within clears; the example puts its clears
    /// after its puts, as its batches always did.
    fn batch<K: SimKey>(&self) -> Batch<K> {
        let mut batch = Batch::new();
        for (position, id, payload) in &self.puts {
            let key = K::of(*position);
            // A `u64` key is always 8 bytes: only a byte key reaches these.
            match key.byte_len() {
                0 => assert_reachable!("the node put the empty byte key"),
                MAX_KEY => assert_reachable!("the node put a byte key of exactly MAX_KEY bytes"),
                len if len > INLINE_KEY => {
                    assert_reachable!("the node put a byte key in the key area");
                }
                _ => {}
            }
            batch.put(key, stamp_of(id), *id, payload.clone());
        }
        if let Some(len) = self.long_key
            && let Some(key) = K::from_bytes(&vec![b'k'; len])
        {
            batch.put(key, 0, [7; moonpool_journal::ID_SIZE], b"long".to_vec());
        }
        for ((start, end), stamp) in &self.clears {
            let map = |bound: &Bound<u64>| match bound {
                Bound::Included(p) => Bound::Included(K::of(*p)),
                Bound::Excluded(p) => Bound::Excluded(K::of(*p)),
                Bound::Unbounded => Bound::Unbounded,
            };
            batch.clear((map(start), map(end)), *stamp);
        }
        if let Some(floor) = self.floor {
            batch.truncate_prefix(K::of(floor));
        }
        if let Some(meta) = &self.meta {
            batch.set_meta(meta.clone());
        }
        batch
    }
}

/// A key's error in positions.
fn commit_error<K: SimKey>(error: CommitError<K>) -> CommitError {
    match error {
        CommitError::BelowFloor { key, floor } => CommitError::BelowFloor {
            key: key.position(),
            floor: floor.position(),
        },
        CommitError::KeyTooLarge { len } => CommitError::KeyTooLarge { len },
        CommitError::MetaTooLarge { len } => CommitError::MetaTooLarge { len },
        CommitError::BatchTooLarge => CommitError::BatchTooLarge,
        CommitError::NoSpace { error } => CommitError::NoSpace { error },
        CommitError::Io { error, durable } => CommitError::Io { error, durable },
        CommitError::CopyChanged { key } => CommitError::CopyChanged {
            key: key.position(),
        },
        CommitError::DoubleFault { key } => CommitError::DoubleFault {
            key: key.position(),
        },
        CommitError::Poisoned => CommitError::Poisoned,
    }
}

/// A read in positions.
fn read_answer<K: SimKey>(answer: Result<Entry<K>, ReadError<K>>) -> Result<Entry, ReadError> {
    match answer {
        Ok(entry) => Ok(Entry {
            key: entry.key.position(),
            id: entry.id,
            stamp: entry.stamp,
            payload: entry.payload,
        }),
        Err(error) => Err(read_error(error)),
    }
}

/// A read's refusal in positions.
fn read_error<K: SimKey>(error: ReadError<K>) -> ReadError {
    match error {
        ReadError::Io(error) => ReadError::Io(error),
        ReadError::Empty { key } => ReadError::Empty {
            key: key.position(),
        },
        ReadError::Damaged { key, id, stamp } => ReadError::Damaged {
            key: key.position(),
            id,
            stamp,
        },
        ReadError::DoubleFault { key } => ReadError::DoubleFault {
            key: key.position(),
        },
    }
}

/// Damage found, in positions.
fn damaged<K: SimKey>(found: Vec<(K, Id)>) -> Vec<(u64, Id)> {
    found
        .into_iter()
        .map(|(key, id)| (key.position(), id))
        .collect()
}

/// A recovery in positions.
fn recovery<K: SimKey>(recovery: Recovery<K>) -> Recovery {
    Recovery {
        corrupt: damaged(recovery.corrupt),
        torn: recovery.torn,
        rebuilt: recovery.rebuilt,
        hints_rewritten: recovery.hints_rewritten,
        meta_repaired: recovery.meta_repaired,
        files_removed: recovery.files_removed,
        headers_damaged: recovery.headers_damaged,
        last_batch: recovery.last_batch,
    }
}

/// Where `position` lives in `journal`.
async fn layout_in<K: SimKey>(
    journal: &mut Journal<SimStorageProvider, K>,
    position: u64,
) -> Result<Option<Layout>, ReadError> {
    let layout = journal.layout(K::of(position)).await;
    layout.map_err(read_error)
}

/// Read `position` from `journal`.
async fn read_in<K: SimKey>(
    journal: &mut Journal<SimStorageProvider, K>,
    position: u64,
) -> Result<Entry<K>, ReadError<K>> {
    journal.read(K::of(position)).await
}

/// What `position` holds in `journal`.
fn state_in<K: SimKey>(journal: &Journal<SimStorageProvider, K>, position: u64) -> State {
    journal.state(K::of(position))
}

/// The length of the key of `position` in `journal`.
fn key_len<K: SimKey>(_: &Journal<SimStorageProvider, K>, position: u64) -> usize {
    K::of(position).byte_len()
}

/// Replay the positions in `bounds` from `journal`, up to `limit` bytes.
async fn replay_in<K: SimKey>(
    journal: &mut Journal<SimStorageProvider, K>,
    (start, end): (Bound<u64>, Bound<u64>),
    limit: u64,
) -> Result<Replay, std::io::Error> {
    let map = |bound: Bound<u64>| match bound {
        Bound::Included(p) => Bound::Included(K::of(p)),
        Bound::Excluded(p) => Bound::Excluded(K::of(p)),
        Bound::Unbounded => Bound::Unbounded,
    };
    let replay = journal.replay((map(start), map(end)), limit).await?;
    let entries = replay.entries.into_iter();
    Ok(Replay {
        entries: entries
            .map(|(k, answer)| (k.position(), read_answer(answer)))
            .collect(),
        next: replay.next.map(|key| key.position()),
    })
}

/// The journal under test, keyed as the seed drew it, seen in positions.
pub(crate) enum Store {
    /// Keyed by `u64` positions.
    Numbers(Journal<SimStorageProvider>),
    /// Keyed by bytes, one key per position.
    Bytes(Journal<SimStorageProvider, Vec<u8>>),
}

/// Runs `$body` with `$j` bound to the journal, whatever its key.
macro_rules! each {
    ($store:expr, $j:ident => $body:expr) => {
        match $store {
            Store::Numbers($j) => $body,
            Store::Bytes($j) => $body,
        }
    };
}

impl Store {
    /// Open the journal in `dir`, keyed by `keys`.
    pub(crate) async fn open(
        provider: SimStorageProvider,
        (dir, id, config): (&str, JournalId, JournalConfig),
        keys: Keys,
    ) -> Result<Option<(Self, Recovery)>, OpenError> {
        Ok(match keys {
            Keys::Numbers => Journal::<_>::open(provider, dir, id, config)
                .await?
                .map(|(j, r)| (Self::Numbers(j), r)),
            Keys::Bytes => {
                let opened = Journal::<_, Vec<u8>>::open(provider, dir, id, config).await?;
                opened.map(|(j, r)| {
                    if !j.floor().is_empty() {
                        assert_reachable!(
                            "a journal of byte keys opened with a floor above the empty key"
                        );
                    }
                    (Self::Bytes(j), recovery(r))
                })
            }
        })
    }

    /// Create the journal in `dir`, keyed by `keys`.
    pub(crate) async fn create(
        provider: SimStorageProvider,
        (dir, id, config): (&str, JournalId, JournalConfig),
        keys: Keys,
        meta: &[u8],
    ) -> Result<Self, OpenError> {
        Ok(match keys {
            Keys::Numbers => {
                Self::Numbers(Journal::<_>::create(provider, dir, id, config, meta).await?)
            }
            Keys::Bytes => {
                Self::Bytes(Journal::<_, Vec<u8>>::create(provider, dir, id, config, meta).await?)
            }
        })
    }

    /// The floor.
    pub(crate) fn floor(&self) -> u64 {
        each!(self, j => j.floor().position())
    }

    /// The metainfo.
    pub(crate) fn meta(&self) -> &[u8] {
        each!(self, j => j.meta())
    }

    /// The last batch's number.
    pub(crate) fn last_batch(&self) -> u64 {
        each!(self, j => j.last_batch())
    }

    /// The file pairs.
    pub(crate) fn pairs(&self) -> Vec<u64> {
        each!(self, j => j.pairs())
    }

    /// Whether the journal needs a merge.
    pub(crate) fn needs_merge(&self) -> bool {
        each!(self, j => j.needs_merge())
    }

    /// The bytes that the batches take, and those of them that are live.
    pub(crate) fn sizes(&self) -> (u64, u64) {
        each!(self, j => (j.written_bytes(), j.live_bytes()))
    }

    /// The live positions and their states, in order.
    pub(crate) fn positions(&self) -> Vec<(u64, State)> {
        each!(self, j => j.keys().map(|(k, s)| (k.position(), s)).collect())
    }

    /// What `position` holds.
    pub(crate) fn state(&self, position: u64) -> State {
        each!(self, j => state_in(j, position))
    }

    /// Where `position` lives.
    pub(crate) async fn layout(&mut self, position: u64) -> Result<Option<Layout>, ReadError> {
        each!(self, j => layout_in(j, position).await)
    }

    /// The positions whose entry is known damaged.
    pub(crate) fn damaged(&self) -> Vec<(u64, Id)> {
        each!(self, j => damaged(j.damaged()))
    }

    /// Read `position`.
    pub(crate) async fn read(&mut self, position: u64) -> Result<Entry, ReadError> {
        each!(self, j => read_answer(read_in(j, position).await))
    }

    /// Read every position in `range`, in order: at once, or in parts of a
    /// limit that `ctx` draws, each from where the one before stopped.
    /// Judges that the parts hold their limit, and that together they answer
    /// each live position of the range once.
    pub(crate) async fn replay(
        &mut self,
        ctx: &SimContext,
        range: impl RangeBounds<u64>,
    ) -> Result<Vec<(u64, Result<Entry, ReadError>)>, std::io::Error> {
        let limit = match ctx.random().random_range(0..3) {
            0 => 0,
            1 => ctx.random().random_range(1..32 << 10),
            _ => u64::MAX,
        };
        let end = range.end_bound().cloned();
        let mut start = Some(range.start_bound().cloned());
        let mut answers: Vec<(u64, Result<Entry, ReadError>)> = Vec::new();
        while let Some(from) = start {
            let part = each!(self, j => replay_in(j, (from, end), limit).await?);
            // An entry on the disk: 72 bytes of header, its key and its
            // payload, padded. The length of a damaged one is not known.
            let sizes = part.entries.iter().map(|(position, read)| {
                let key = self.key_len(*position);
                let payload = match read {
                    Ok(entry) => entry.payload.len(),
                    // Nothing says how long it was.
                    Err(ReadError::DoubleFault { .. }) => return 0,
                    Err(_) => 0,
                };
                (72 + key + payload).next_multiple_of(8) as u64
            });
            let bytes: u64 = sizes.sum();
            assert_always!(
                bytes <= limit || part.entries.len() == 1,
                "a replay stops at its limit, or after one entry",
                { "limit" => limit, "bytes" => bytes, "entries" => part.entries.len() }
            );
            if part.next.is_some() {
                assert_reachable!("a replay stopped at its limit");
            }
            assert_always!(
                part.next.is_none() || (!part.entries.is_empty() && limit < u64::MAX),
                "a replay stops at a limit only, once it has read an entry",
                { "limit" => limit }
            );
            start = part
                .next
                .filter(|_| !part.entries.is_empty())
                .map(Bound::Included);
            answers.extend(part.entries);
        }
        let live = self.positions().into_iter().map(|(position, _)| position);
        assert_always!(
            live.filter(|p| range.contains(p)).eq(answers.iter().map(|(p, _)| *p)),
            "the parts of a replay answer each live position of the range once",
            { "limit" => limit, "answers" => answers.len() }
        );
        Ok(answers)
    }

    /// Commit `ops`. Judges that a commit that names a lost write changed
    /// nothing.
    pub(crate) async fn commit(&mut self, ops: &Ops) -> Result<(), CommitError> {
        let held = |store: &Self| (store.last_batch(), store.sizes(), store.pairs());
        let before = held(self);
        let answer = each!(self, j => j.commit(ops.batch()).await.map_err(commit_error));
        assert_always!(
            !matches!(answer, Err(CommitError::DoubleFault { .. })) || held(self) == before,
            "a commit that names a lost write writes nothing"
        );
        answer
    }

    /// The length of the key of `position`.
    pub(crate) fn key_len(&self, position: u64) -> usize {
        each!(self, j => key_len(j, position))
    }

    /// Merge with `budget`.
    pub(crate) async fn merge(&mut self, budget: u64) -> Result<Merge, CommitError> {
        each!(self, j => match j.merge(budget).await {
            Ok(merge) => Ok(Merge {
                copied: merge.copied,
                bytes: merge.bytes,
                pairs_removed: merge.pairs_removed,
                damaged: damaged(merge.damaged),
                hints_read: merge.hints_read,
                done: merge.done,
            }),
            Err(error) => Err(commit_error(error)),
        })
    }

    /// Scrub with `budget`.
    pub(crate) async fn scrub(&mut self, budget: u64) -> Result<Scrub, ScrubError> {
        each!(self, j => j.scrub(budget).await.map(|scrub| Scrub {
            batches: scrub.batches,
            bytes_read: scrub.bytes_read,
            pass_done: scrub.pass_done,
            damaged: damaged(scrub.damaged),
            hints_repaired: scrub.hints_repaired,
            hints_unrepaired: scrub.hints_unrepaired,
            meta_repaired: scrub.meta_repaired,
            headers_repaired: scrub.headers_repaired,
            headers_unrepaired: scrub.headers_unrepaired,
            reserve_repaired: scrub.reserve_repaired,
            stale: scrub.stale,
            padding_repaired: scrub.padding_repaired,
            grown_repaired: scrub.grown_repaired,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{key_of, position_of};
    use moonpool_journal::{INLINE_KEY, MAX_KEY};

    #[test]
    fn byte_keys_keep_the_order_of_positions() {
        let mut positions: Vec<u64> = (0..5000).collect();
        positions.extend([255, 256, 65_535, 65_536, 1 << 40, u64::MAX - 1, u64::MAX]);
        positions.extend((0..2000).map(|i| super::mix(i) >> (i % 64)));
        positions.sort_unstable();
        positions.dedup();
        let keys: Vec<Vec<u8>> = positions.iter().map(|p| key_of(*p)).collect();
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
        for (p, k) in positions.iter().zip(&keys) {
            assert_eq!(position_of(k), *p);
        }
        let lens: Vec<usize> = keys.iter().map(Vec::len).collect();
        for want in [0, INLINE_KEY, INLINE_KEY + 1, MAX_KEY] {
            assert!(lens.contains(&want), "no key of {want} bytes");
        }
        assert!(lens.iter().all(|l| *l <= MAX_KEY));
    }
}

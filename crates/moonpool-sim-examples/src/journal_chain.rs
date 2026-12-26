//! Journal example, second writer: a hash chain on the same node and disks.
//!
//! [`ChainNode`] runs the [`journal`](crate::journal) node with another
//! writer. It appends blocks at sequential positions, one to four per
//! batch. The block at position `p` carries `n = p + 1`, the hash `H` of the
//! chain before it, and a random nonce; the chain's hash after it is
//! `H' = fnv1a(H, block)`. Sometimes a batch clears the last blocks (a Raft
//! suffix truncation) or raises the floor, always below the last block.
//!
//! The writer keeps no copy of the chain in memory: before each batch it
//! reads the last block from the journal and takes `H` and the next position
//! from it. So a journal that lost, repeated or moved a block makes the
//! writer link the next block to the wrong place, and the check finds it.
//!
//! After every open, on top of the ledger's checks ([`crate::journal`]),
//! the chain on disk is judged on its own: the positions run without a hole
//! from the floor to the last block, the block at `p` says `n = p + 1` (no
//! block written twice or read at another position), and each block names
//! the hash after the block before it. A damaged block (faulty disk only)
//! breaks the walk there, and the walk starts again after it.

use async_trait::async_trait;
use moonpool_journal::{Entry, ReadError};
use moonpool_sim::{
    Process, RandomProvider, SimContext, SimulationResult, assert_always, assert_reachable,
    assert_sometimes,
};

use crate::journal::{Disk, Ledger, Pending, Writer, id_of, live, react};
use crate::journal_store::Store;
use crate::support::unless_shutdown;

/// The bytes before a block's padding: `n`, the hash before it, the nonce.
const HEAD: usize = 24;

/// The node that writes a hash chain to its journal, on its [`Disk`].
pub struct ChainNode(pub Disk);

#[async_trait]
impl Process for ChainNode {
    fn name(&self) -> &'static str {
        "journal_chain_node"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let ledger = Ledger::shared(ctx.state());
        let disk = self.0;
        loop {
            let Some(life) =
                unless_shutdown(ctx, Box::pin(live(ctx, &ledger, (disk, Writer::Chain)))).await
            else {
                return Ok(());
            };
            react(ctx, life).await?;
        }
    }
}

/// FNV-1a, 64 bits, over `before` then `bytes`.
fn fnv1a(before: u64, bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in before.to_le_bytes().iter().chain(bytes) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// One decoded block.
struct Block {
    n: u64,
    before: u64,
}

impl Block {
    fn decode(payload: &[u8]) -> Option<Self> {
        let word = |at: usize| {
            payload
                .get(at..at + 8)
                .and_then(|bytes| bytes.try_into().ok())
                .map(u64::from_le_bytes)
        };
        Some(Self {
            n: word(0)?,
            before: word(8)?,
        })
    }
}

/// The block at `position` after the chain hash `before`.
fn encode(ctx: &SimContext, position: u64, before: u64) -> Vec<u8> {
    let random = ctx.random();
    let padding = random.random_range(0..1500_usize);
    let mut block = Vec::with_capacity(HEAD + padding);
    block.extend_from_slice(&(position + 1).to_le_bytes());
    block.extend_from_slice(&before.to_le_bytes());
    block.extend_from_slice(&random.random::<u64>().to_le_bytes());
    block.extend((0..padding).map(|_| random.random::<u8>()));
    block
}

/// The next batch of the chain, built on the last block the journal holds.
/// `None` when that block reads as damaged: the writer cannot link to it,
/// and waits for the next open to repair it.
pub(crate) async fn draw(ctx: &SimContext, journal: &mut Store, version: u64) -> Option<Pending> {
    let floor = journal.floor();
    let positions: Vec<u64> = journal.positions().into_iter().map(|(p, _)| p).collect();
    let (next, mut before) = match positions.last() {
        None => (floor, 0),
        Some(&last) => {
            let Ok(entry) = journal.read(last).await else {
                assert_reachable!("the chain writer found its last block unreadable");
                return None;
            };
            let block = Block::decode(&entry.payload)?;
            (last + 1, fnv1a(block.before, &entry.payload))
        }
    };
    let random = ctx.random();
    let mut pending = Pending::default();
    match random.random_range(0..12) {
        // A suffix truncation: a batch of clears alone, since a batch puts
        // before it clears. The first block stays.
        0 if positions.len() > 3 => {
            let cut = random.random_range(1..3);
            let from = positions[positions.len() - cut];
            pending.clears.push(from..=next - 1);
            assert_reachable!("the chain writer cut the chain's tail");
            return Some(pending);
        }
        // A floor raise keeps the last block.
        1 if next > floor + 1 => pending.floor = Some(random.random_range(floor + 1..next)),
        2 => pending.meta = Some(format!("chain={version}").into_bytes()),
        _ => {}
    }
    for position in next..next + random.random_range(1..5) {
        let block = encode(ctx, position, before);
        before = fnv1a(before, &block);
        pending
            .puts
            .push((position, (id_of(position, version), block)));
    }
    Some(pending)
}

/// Judge the chain the replay returned, from the disk alone.
pub(crate) fn check(replay: &[(u64, Result<Entry, ReadError>)], floor: u64) {
    if let Some((first, _)) = replay.first() {
        assert_always!(
            *first == floor,
            "the chain starts at the floor",
            { "first" => *first, "floor" => floor }
        );
    }
    let mut previous: Option<(u64, Option<u64>)> = None;
    for (position, read) in replay {
        if let Some((at, _)) = previous {
            assert_always!(
                *position == at + 1,
                "the chain has no hole",
                { "after" => at, "next" => *position }
            );
        }
        let after = match read {
            Ok(entry) => {
                let block = Block::decode(&entry.payload);
                assert_always!(
                    block.as_ref().is_some_and(|b| b.n == position + 1),
                    "a block sits at its own position",
                    { "position" => *position }
                );
                if let (Some(block), Some((_, Some(hash)))) = (&block, previous) {
                    assert_always!(
                        block.before == hash,
                        "each block links to the block before it",
                        { "position" => *position }
                    );
                }
                block.map(|b| fnv1a(b.before, &entry.payload))
            }
            Err(_) => None,
        };
        previous = Some((*position, after));
    }
    assert_sometimes!(
        replay.len() > 8,
        "the chain on disk is longer than 8 blocks"
    );
}

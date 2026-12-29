# A Versioned Store

<!-- toc -->

`moonpool-versioned` is a durable, ordered key-value store that answers a
read **at any version of a recent window**, not only at the last one. It is
a multiversion B-tree on a copy-on-write pager, built on nothing but the
provider traits and `BlockFile`, like the [journal](./08-journal.md). The
journal records batches as they happen; the versioned store organizes them
so that any recent moment can be read. It is a prototype: it is not
published, and its format can change.

## The Problem It Solves

A replica that serves reads at a snapshot needs the state at that snapshot,
and the snapshots are spread over the whole window, not grouped at the
latest version. Two simple designs fail there:

- A plain B-tree keyed by `(key, version)` holds every version, so a scan
  pays for every version of every key it passes. With 100 versions per key,
  a scan reads 100 times the data.
- A store that keeps old copies of whole pages pays a page for each small
  write. With a long window and scattered writes, that is too much space.

In a multiversion B-tree, the versions live in the records: an entry is
`(key, start, end, value)`, live for `start <= v < end`. A node holds the
entries of a key range over a version range. When a node fills up, a
**version split** copies its live entries to a new node and closes the old
one, so a scan at any version reads mostly nodes whose entries are live at
that version. The design follows the cMVBT of Tonta, Seeger and
Soisalon-Soininen, without its concurrency.

## The API

Every write names its version, and every read names the version it wants:

```rust,ignore
use moonpool_versioned::{Batch, Config, StoreId, VersionedStore};

let mut store = VersionedStore::create(provider, "kv", StoreId(7), Config::default()).await?;

let mut batch = Batch::new();
batch.put(b"a".to_vec(), b"1".to_vec()).clear(b"b".to_vec());
store.apply(10, &batch).await?;          // visible at once, at version 10
store.commit().await?;                   // every applied version is durable

let value = store.get(b"a", 10).await?;  // the value at version 10
let page = store.scan(b"a".to_vec().., 10, 100).await?;
// page.entries: at most 100 pairs; page.next: where the next call starts

store.set_horizon(5)?;                   // versions below 5 are gone
```

- Batches come in strictly increasing versions, from one writer. An empty
  batch still moves the version. A batch can `put`, `clear` a key and
  `clear_range`.
- `get` and `scan` give exactly the state at the version asked, for any
  version from the horizon to the last one applied. A read below the horizon
  is refused with `ReadError::BelowHorizon`, and a read past the last version
  with `ReadError::NotApplied`. The store never answers with partial data.
- `scan` keeps no state between two calls. Each call checks the horizon
  again, so no slow reader can pin a page.
- The horizon only moves forward, and the caller moves it. The store reads no
  clock: "the last ten minutes" is the caller's rule.
- An entry larger than an eighth of a page is refused with a typed error.

## The Store Is Not a Log

`commit` makes every applied version durable, but nothing forces a commit
after each batch. The caller holds its batches in its own log (a
`moonpool-journal`, for example) and replays them after an open:

```rust,ignore
let (mut store, recovery) = VersionedStore::open(provider, "kv", id, config)
    .await?
    .expect("a store is there");
for (version, batch) in log.after(recovery.durable_version) {
    store.apply(version, &batch).await?;
}
log.truncate_below(store.replay_from());
```

`replay_from()` is the first version that the caller must keep in its log.
It follows the **older** of the two valid headers, because an open can fall
back to it.

## How a Commit Is Made Durable

The tree changes its nodes in place in a logical view. The pager maps each
logical page to a physical page, and it never overwrites a page that a
durable header can reach. A commit:

1. writes every node changed since the last commit to a new physical page;
2. writes the changed chunks of the map and the pager's record (the roots,
   the queue of dead nodes, the free lists) to new pages;
3. syncs;
4. writes the header into the older of two slots, and syncs;
5. reads the header back from the device: a write that the device changed
   or put elsewhere must not stand behind an acknowledged commit.

The map holds each page's checksum beside its physical place. A lost or
misdirected write leaves the old bytes in place, and those bytes have the
wrong checksum for the map, so the store detects them. A checksum inside the
page would miss it. `hint!` marks the moments between the steps where a
power loss matters.

Two headers are valid at a time, and an open may fall back to the older
one. So a page that commit `n` frees is reused only once commit `n + 1` is
durable. A failed write or sync poisons the store: every later call fails
until it is opened again, and a sync is never retried.

## Damage Is Reported, Never Guessed

A page whose checksum does not match gives `ReadError::Damaged` with what
the parent knows: the key range and the version range of the page. If the
newest header's map or record is damaged, the open falls back to the older
header and says so in `Recovery::fell_back`. If both headers are bad, that
is `OpenError::Damaged`, never "no store here".

The store does not repair itself. The caller decides. The remedy of the
prototype is a rebuild: a scan of a healthy copy at one version goes into
`VersionedStore::create_at`, and the caller then applies the batches after
that version.

## Space Comes Back

When a node fills up, the tree first drops the entries that ended at or
before the horizon, and this can avoid a split. A node that died at version
`d` goes into a queue ordered by death, persisted with the commit, and is
freed once `d <= horizon`. Each batch frees a bounded number of nodes, more
than it allocates while a backlog exists. So the GC debt is bounded, and no
background task exists. Under sustained overwrites, the file stops growing
once the window is full.

## Testing It in Simulation

`sim-versioned` (`cargo xtask sim run versioned`) runs the real crate on the
simulated disk. One node writes each batch to a journal keyed by version,
applies it, commits now and then, moves the horizon, and truncates the
journal only up to `replay_from()`. A ledger in the `StateHandle` outlives
the reboots and judges every read: gets and scans at random versions of the
whole window, scans in several pages while the horizon moves, reads just
above and below the horizon, and reads past the last version.

- On the **honest** disk (crashes, torn and lost writes, failed syncs, but
  no rot), every read equals the ledger, and no damage is ever reported.
- On the **faulty** disk (every fault family, plus `StoreStrike`, which
  rots bytes of the store's file), a read equals the ledger or reports
  damage. After damage, the node rebuilds the store from the ledger with
  `create_at` and goes on. The aimed rot is needed: the random families
  rarely hit a page the store reads again, and a store that skipped its
  page checksum passed 100 of 100 seeds without it.

The run requires each kind of split and merge, a root that grows and one
that shrinks, a node reused after GC, a crash inside a commit, a fall back
to the older header, a replay after an open, a refused read below the
horizon, a damaged page and a rebuild.

## Running It on a Real Disk

`cargo run -p moonpool-versioned --example history` runs the store on the
real filesystem and checks every answer: history at every version, a
restart and a replay, the horizon, rot behind the store's back, and a
rebuild. `cargo run --release -p moonpool-versioned --example bench`
measures `apply`, `commit` and old scans under sustained overwrites, and the
file's size over time.

## Limits of the Prototype

One writer. No transactions, overflow pages, fast range clears (a range
clear is one delete per live key), compression or format compatibility. The
design note (`docs/analysis/versioned/design.md`) gives the node layout, the
thresholds in bytes, the invariants and what each source gave.

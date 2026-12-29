# moonpool-versioned: design note

A durable, ordered key-value store that answers reads at any version between
its horizon and the last version applied. It is a multiversion B-tree on a
copy-on-write pager. This note is the record of the design: keep it true in
every phase.

State: every phase is done. The final report is in the last PR.

## Sources, and what each gave

| Source | Read | What it gave |
|---|---|---|
| Tonta, Seeger, Soisalon-Soininen, *Multiversion Concurrency Control for Multiversion B-Trees* (arXiv 2606.09133, June 2026) | yes, the whole text | the review of the MVBT in §2.1: the weak and the strong version conditions, the four reorganizations (version split, key split, merge, merge then key split), the root list (`root*`); the safe node of §3.3 (reorganize before the node is full, with a margin); the graveyard list of §6.1 (dead nodes ordered by death, reused as the free list); the remark of §7 on entries of variable size |
| cMVBT code, `umr-dbs/cMVBT` at `fa08b23` | yes, the files named below | the structure rules, file by file (see the table "Where we differ from cMVBT") |
| Becker et al., *An asymptotically optimal multiversion B-tree* (VLDB J. 1996) | **no**: vldb.org answers 403 to this session; no other official copy was reachable | nothing directly. Its rules reach us through the restatements in the cMVBT paper (§2.1) and in Achakeev 2013 (§2) |
| Achakeev, Seeger, *Efficient bulk updates on multiversion B-trees* (PVLDB 6(14), 2013) | yes | §2: a second statement of the MVBT rules, with d = B/4 and the strong condition [3B/8, 7B/8]; §5: buffers and weights, which apply to a loading of many versions at once. We apply one sorted batch at one version, so we take only the idea that a batch is applied in key order (see "Applying a batch") |
| Haapasalo, *Accessing multiversion data in database transactions* (thesis, 2010) | **no**: core.ac.uk answers with a browser check; aaltodoc.aalto.fi is not reachable | nothing directly. The TMVBT rule (decision 3 of the prompt) is taken as the prompt states it, and the cMVBT paper cites the TMVBT (its reference [15]) |
| Alagappan et al., *Protocol-Aware Recovery for Consensus-Based Storage* (FAST '18) | yes, §3 | §3.3.2: detect a fault with a checksum and with the return code; §3.3.3: a structure written before an atomic switch (their snapshots, renamed into place) is never left corrupt by a crash, so a checksum failure there is corruption. Our pages are written and synced before the header that reaches them: a bad page under a durable header is damage, never a crash |
| Redwood, `fdbserver/kvstore/VersionedBTree.cpp` at `f47553d76` | yes, the parts named | `DWALPager::commit_impl` (line 3730): write the pages, sync, write the header, sync; `PagerCommitHeader` (3998): what a header holds; `DelayedFreePage` (2129): a page freed at a commit is reused only later |
| Redwood 2019, `IVersionedStore.h` at `64554e90d` | yes | the interface (`setWriteVersion`, `commit`, `readAtVersion`, `forgetVersions`), close to ours. Commit `648040b07` removed versioned records because only exact committed versions were read: our reads are spread over the whole window |
| `moonpool-journal` | yes: `lib.rs`, `io.rs`, `error.rs`; `meta.rs` in phase 4 | the style of errors, docs and tests; `read_from_device` (sync, then drop the cache) at open |

## Data model

- A version is a `u64`. The caller gives one with every batch, strictly
  increasing. A store starts at version 0, empty and readable.
- A key and a value are bytes. Keys compare as bytes; the empty key is the
  smallest.
- A **leaf entry** is `(key, start, end, value)`, live for `start <= v < end`.
  `end = ∞` while the entry is live at the last version.
- An **index entry** is `(lo, hi, start, end, child)`: the child holds the keys
  `lo <= k < hi` (`hi = ∞` at the right edge) for the versions
  `start <= v < end`. The child was created at `start`, so `start` is also the
  child's birth.
- A **node** has a header (level, birth version, its key range) and its entries,
  sorted by key, then by start. The key range in the header lets the checker
  and the damage report compare a child with its parent.
- The **root list** holds `(start, root page, height)`, sorted by start. The root
  of version `v` is the last entry with `start <= v`.

Ranges are half open, `[lo, hi)`. cMVBT keeps closed fences `[lower, upper]`
and computes `upper` with a `dec_key` function (`mv_tree/smo.rs`, `split`):
a byte key has no predecessor, so we keep the exclusive end.

## Which entries a version sees

At version `v`, a node reached through a parent entry `[s, e)` with
`s <= v < e` sees its entries with `start <= v < end`. A node that died (its
live entries copied away) is never rewritten: its entries that were live keep
`end = ∞`, and the parent entry's end bounds every version that reaches it.
This is the rule of cMVBT, where the parent marks the entry obsolete and the
dead node stays as it was (`mv_tree/smo.rs`, `on_overflow_node`,
`mark_version_obsolete`).

## Many updates share one version (TMVBT rule)

A batch applies many operations at one version `v`. The states between two
operations of a batch are not versions: nobody reads them. So:

- A node born at `v` (in this batch) holds only live entries and is split,
  merged and changed like a plain B-tree node: no version split.
- To **end** an entry at `v` in a node: if `max(entry.start, node.birth) == v`,
  remove it, because no version that this node serves sees it. Otherwise set
  `end = v`.
- A node born at `v` that a later operation of the same batch replaces is
  freed at once: no durable header and no readable version reaches it.
- A root list entry with `start == v` is replaced in place.

Without this, one batch of `n` writes in one node makes `n / capacity` version
splits, each leaving a dead node that no version can read.

## Sizes and thresholds, in bytes

`C` is the room for entries in a node: the page size less the largest node
header (`16 + 2 * max_key`: the header holds the node's two bounding keys).
`E` is the largest entry the store accepts at that level: for a leaf
`20 + max_key + max_value` (two lengths, two versions, the key, the value);
for an index node `28 + 2 * max_key` (two lengths, two versions, the child,
the two keys). The store refuses a configuration where `E > C / 8` at
either level, and a put whose key or value is above its limit
(`ApplyError::KeyTooLarge`, `ApplyError::ValueTooLarge`).

For every node, at the end of each operation:

- **overflow**: the encoded entries take more than `C` bytes;
- **weak version condition**: a node that is not a root has at least `D`
  bytes of live entries;
- **strong version condition**: a node made by a reorganization has between
  `S_min` and `S_max` bytes of live entries.

With `g = floor((C/E - 3) / 5) >= 1` (so `g = 1` at `E = C/8`):

```text
D     = (g + 1) * E
S_min = D + g * E          = (2g + 1) * E
S_max = C - g * E
```

Why these hold together (each line is an inequality the code relies on):

1. A node made by a reorganization takes `g` writes of the largest size
   before it overflows (`C - S_max = g E`) and `g` deletes of the largest
   size before it underflows (`S_min - D = g E`). With entries smaller than
   the largest, it takes more.
2. A **merge** joins a node that just went under `D` (it had at least `D`
   before one operation, so at least `D - E` now) with a live sibling (at
   least `D`): at least `2D - E = (2g + 1) E = S_min`.
3. A **key split** of `L > S_max` live bytes into two halves by bytes leaves
   each half at least `(L - E) / 2 > (S_max - E) / 2`. That is at least
   `S_min` when `C >= (5g + 2) E`, true since `C >= (5g + 3) E`.
4. A key split of the largest set (a merge of a node under `S_min` with a
   full sibling: `L < S_min + C + E`) leaves each half at most
   `(L + E) / 2`, at most `S_max` when `C >= (4g + 3) E`.
5. A version split that keeps all of a full node (`L <= C + E`) then key
   splits it: each half is at most `(C + 2E) / 2 <= S_max`.

cMVBT counts entries of a fixed size: merge at 20% live or less, or when
the node is full with 40% live or less; key split at 80% live or more;
version split in between (`mv_tree/smo.rs`, `unsafe_degree`,
`filling_20_percent`, `filling_40_percent`, `filling_80_percent`, `split`,
`merge`). At `E = C/8` our thresholds are 25%, 37.5% and 87.5% of `C`.
The property tests check the strong condition after every reorganization,
and the weak one after every batch.

The root is exempt from the weak condition. A root that is an index node
with one live child is replaced by that child (the root shrinks). A leaf
root may be empty.

## Reorganizations

Order in a reorganization of node `N` at version `v` (after an operation
made it overflow or underflow):

1. **Purge**: drop the entries that ended at or before the horizon. No
   readable version sees them. If the node no longer overflows and does not
   underflow, stop.
2. If `N.birth == v`, work like a B-tree: on overflow, key split by bytes;
   on underflow, merge with a sibling.
3. Else **version split**: a new node `N'` born at `v` gets the live entries
   of `N`; `N` dies at `v` and goes to the dead queue; the parent ends `N`'s
   entry at `v`. Then the strong condition on `N'`: above `S_max`, key split
   it; below `S_min`, merge it with a sibling (the sibling is version split
   too, unless it was born at `v`); a merge above `S_max` is key split.
4. The parent gets the new entries. If the parent overflows, it is
   reorganized the same way, up to the root. A root that splits gets a new
   root above it, born at `v`, in the root list.

The sibling of a merge is the live entry of the parent next to `N` at `v`:
the right one, else the left one, as in `mv_tree/smo.rs`, `merge`
(`compute_candidate`).

## Horizon and dead nodes

- `set_horizon(h)` takes `horizon <= h <= applied_version`, never lower.
  Versions below `h` are refused with a typed error.
- An entry is needed by a readable version when `end > horizon`.
- A node that died at `d` is freed once `d <= horizon`. The dead queue
  holds `(death, page)` in death order (cMVBT's graveyard list,
  `mv_gc/block_tracer.rs`). Each `apply` frees up to `allocated + 8` queued
  nodes whose death is at or below the horizon, where `allocated` counts the
  nodes the batch allocated: more than it takes while there is a backlog, so
  the debt cannot grow without limit, and there is no background task.
- **Proof that no readable version reaches a freed node.** A node `N` is
  reached only through index entries that name it, and the root list. Each
  such entry `[s, e)` has `e = d`, `N`'s death, or `e = ∞` in a parent that
  died at or before `d` (a parent dies with its live entries, so a parent
  that holds `N` live dies no later than `N`). A reader at `v` follows an
  entry only if `v < e`, and reaches a parent only if `v` is below the
  parent's death. So every path to `N` requires `v < d`. Once `d <= horizon`,
  every readable `v >= horizon >= d`: no path. The root list obeys the same
  rule: the entry of root `i` serves `[s_i, s_{i+1})` and leaves the list once
  `s_{i+1} <= horizon`.

## Applying a batch

The operations apply one at a time, in the batch's order; the last write to a
key wins. A range clear is one delete for each live key in the range. Achakeev
2013 loads many versions through buffers; for one batch at one version the
TMVBT rule already gives a plain B-tree, so a sort of the batch by key and a
walk of each leaf once is later work.

## The checker: `check_invariants`

For every node reachable at a readable version, with the version range that
reaches it:

1. at each version where something changes in a node, the live index entries
   cover the node's key range exactly once, no gap and no overlap; so the
   leaves cover the key space exactly once at each readable version;
2. a node that is not a root at version `v` has at least `D` live bytes at
   `v`. Exceptions: the root of each version;
3. no freed page is reachable; every allocated page is reachable, or dead and
   queued, or the pager's own;
4. entries are sorted, a child's key range equals its parent's entry, and its
   birth equals the entry's start; a leaf holds at most one live entry for a
   key at a version.

## Where we differ from cMVBT

| cMVBT | here | why |
|---|---|---|
| many writer threads, latches, `retire_stamp`, a global clock | one writer, the caller's versions | decision 1 |
| one version per operation, and one more per reorganization (`start_tx_commit` in `on_overflow_node`) | one version per batch, the TMVBT rule | decision 3 |
| an entry holds its insert version only; the next entry over the same key range ends it (`mv_page_model/internal_page.rs`, `mark_version_obsolete`) | an entry holds `start` and `end` | decision 2; a reader of an old version needs no scan of later entries |
| fixed sizes, thresholds in counts | variable sizes, thresholds in bytes | decision 9 |
| entries appended in time order (`leaf_page.rs`, `bulk_push`) | entries sorted by key, then start | a page is encoded once per commit; sorted entries make a scan a walk |
| closed key fences with `dec_key` | half-open key ranges | a byte key has no predecessor |
| graveyard reused at once when no query is older (`mv_gc`) | dead queue freed by the horizon, a bounded number per batch | decision 8; no reader pins a page |
| proactive splits on the way down (safe nodes, §3.3) | reorganize after the operation, bottom up | one writer: no latch coupling to save |

## The gate (phase 3)

`src/gate.rs` compares the tree with a plain B+-tree whose keys are
`(key, version)`. Both use the same pages in memory (4 KiB) and the same node
encoding: a baseline leaf entry is a composite key (8-byte key, then the
big-endian version), the value, and two versions, of which it uses one and
marks a removal in the other. The baseline splits by bytes and has no merge.
When a leaf overflows, it first drops the entries that a later entry of the
same key in the same leaf, at or below the horizon, replaced: the same chance
to stay small that the tree gets from its purge.

The workload: 2,000 keys loaded at version 1, then batches of 50 updates (one
in twenty a removal) with values of 8 to 24 bytes. The horizon stays `W`
batches behind, where `W = per_key * 2000 / 50`, so each key has `per_key`
versions in the window on average. "Skewed" sends four updates in five to a
fifth of the keys. The run is `2W + 200` batches; the writes are counted over
the last `W`. Every 97 batches, and at the end at three versions, both trees
must return the same pairs. Run it with
`cargo test -p moonpool-versioned --release --lib gate -- --ignored --nocapture`.

| workload | versions per key | full scan pages, oldest / middle / latest (tree; baseline) | pages in use (tree; baseline) | pages written per batch (tree; baseline) |
|---|---|---|---|---|
| uniform | 1 | 47, 47, 47; 111, 111, 111 | 68; 111 | 31.3; 40.5 |
| uniform | 10 | 47, 47, 47; 482, 482, 482 | 471; 482 | 31.3; 47.5 |
| uniform | 100 | 47, 47, 47; 9725, 9725, 9725 | 4244; 9725 | 31.6; 52.0 |
| skewed | 1 | 47, 47, 47; 93, 93, 93 | 80; 93 | 18.2; 35.2 |
| skewed | 10 | 47, 47, 47; 524, 524, 524 | 440; 524 | 18.1; 47.7 |
| skewed | 100 | 47, 47, 47; 9428, 9428, 9428 | 3938; 9428 | 18.0; 50.1 |

Pierre's bar, at 100 versions per key: an old scan reads at most a fifth of the
baseline's pages (47 against 9,725 and 9,428: about 1/200), and the tree takes
at most three times its space (4,244 against 9,725: less than the baseline).

The baseline's pages are only about a quarter full, because it has no merge
and drops entries only when a leaf overflows. So the space comparison also
holds against a perfect baseline: 2,000 keys with 100 versions of about 44
bytes each is 8.8 MB, or 2,150 full pages, and 3 x 2,150 = 6,450 > 4,244.
A full scan of the baseline reads every page, which a perfect baseline does
too. The tree reads the same 47 pages at every version because each version
has the same 2,000 live keys, and the weak version condition keeps each node
it reads at least `D` full of entries live at that version.

The gate's own oracle was seen red: a baseline purge one version too early
fails the comparison at the horizon.

## Pager (phase 4)

Code: `src/pager.rs` (the pager), `src/store.rs` (the public store).
Sources: Redwood `DWALPager::commit_impl` (`redwood-now.cpp` 3730) for the
order of writes and syncs, `PagerCommitHeader` (3998) for what a header
holds, `DelayedFreePage` (2129) for the delay before a page is reused; the
journal's `meta.rs` and `io.rs` for two copies of the state, the read from
the device at open, and `EIO` read as damage.

### The file

One file, `<dir>/versioned`, in blocks of one page. Blocks 0 and 1 are the
header slots; commit `n` writes its header to slot `n % 2`, the older one. An
open refuses a header found in the wrong slot, so a header write that the
device put in the other slot is caught. Every other block is a physical
page: a node, a chunk of the map, or a page of the commit's record.

- **The map**: logical page to `(physical page, crc32c)`. The checksum is in
  the map, not in the page, so a lost or misdirected write is caught: the
  page then holds other bytes than the map expects. The map is cut in
  chunks of `page_size / 12` entries; a commit rewrites only the chunks that
  changed.
- **The record**: the root list, the dead queue, the next logical page and
  the free logical pages, the end of the file, the usable and pending
  physical pages, and the list of chunks with their checksums. It is written
  as ordinary pages, and the header lists them with their checksums.
- **The header**: magic, format, page size, key and value limits, store id,
  sequence number, durable version, horizon, record length, and the record
  pages; a crc32c over the whole page in its last 4 bytes.

The prompt asked for the roots of the map, the free list, the dead queue and
the root list in the header. They are in the record instead, which the header
reaches with checksums: one list of pages is simpler than four roots, and the
header still checks all of it. The record is written whole at each commit; it
is small (16 bytes per dead node, 8 per free page, 12 per chunk), but it
limits a store to what one header lists (about 330 record pages at 4 KiB).

### The commit

1. Each node written since the last commit goes to a new physical page; its
   old page is released.
2. Each chunk of the map that changed, and each chunk that the map grew into,
   goes to a new physical page; the old one is released.
3. The record goes to new pages. Its own pages come from the lists it holds,
   so the pager takes pages until the encoding fits.
4. Sync (`sync_all`: data and length).
5. The header goes to slot `seq % 2`. Sync.
6. Drop the cache and read the header back from the device; if it does not
   read back as written (twice), the commit fails and poisons the store. A
   write that the device put elsewhere or changed would otherwise leave the
   older header in force behind an acknowledged commit. The journal reads its
   metainfo back for the same reason. The simulation found this (bug 3 below).

`hint!` marks the three moments between these steps where a power loss
matters. A failed write or sync poisons the store, and a sync is never
retried.

### When a physical page is reused

Two headers are valid at a time, and an open may fall back to the older
one. A page that commit `n` releases is reached by header `n - 1`. During
commit `n + 1` the valid headers are `n` and `n - 1`, so the page is still
reached; once commit `n + 1` is durable, the valid headers are `n + 1` and
`n`, and neither reaches it. So a page released by commit `n` is pending
with tag `n`, and becomes usable when commit `n + 1` is durable. At open from
header `s`, pending pages with a tag below `s` are usable. Breaking this by
one commit (reuse after `n` is durable) makes `a_crash_at_each_step_of_a_commit`
fail: a fall back after a cut commit finds the older state damaged.

Logical pages need no delay: each header has its own map, so a logical page
freed and given to a new node changes only the next commit's map.

### The open

1. Sync the names of the store's directory and of each ancestor (as the
   journal does at open): a store found after a crash inside `create` may
   have a name that is not durable yet, and the next crash would lose it.
   Then sync the file, then drop its cache: read what the device holds
   (fsyncgate).
2. Read both slots, each twice if it does not decode (a read can return
   rotted bytes once). A slot holds a header when its checksum, magic, format
   and slot match. None: `OpenError::Damaged`, never "no store here".
3. Refuse another store id, page size or entry limits (`OpenError::Mismatch`).
4. Take the newest header; read its record and its map and check every
   checksum. If one is damaged, take the older header, but only if it is the
   one just before (`seq + 1 == newest`): any other was left by a lost
   header write, and pages it reaches may be in use again. The open then
   erases the newer slot, so that no later open meets it once its pages are
   reused, and says `Recovery::fell_back`.
5. A torn newest header is not damage: its commit never finished. The open
   takes the older one and does not say `fell_back`.

`replay_from()` is the durable version of the older valid header, plus one:
an open can fall back to it, and the caller replays from there.

### The page cache

Decoded nodes, bounded in bytes (`Config::cache_bytes`, each node counted as a
page). A node written since the last commit stays until the commit makes it
durable; the others leave in order of last use. So the cache can pass its
bound between two commits by the nodes written since the last one: the
caller bounds that by committing.

### Rebuild

`create_at(version, entries)` applies the entries as one batch at `version`
(all nodes are new at that version, so they split as in a plain B-tree), sets
the horizon to `version`, and commits twice. The whole image stays in memory
until then: a bulk load is later work.

### Tests (`src/durable.rs`, on the simulator's disk)

- `a_crash_at_any_step_keeps_every_durable_version`: 12 seeds of 30 rounds of
  batches, horizon moves and commits, each cut at a random step and followed
  by a power loss or a bare restart. The open must find a durable version no
  older than the last one acknowledged, the log (kept from `replay_from()`)
  must hold every batch after it, and the store must equal a model of every
  version.
- `a_crash_at_each_step_of_a_commit`: one commit cut after 0, 1, 2, ... steps
  until it finishes, with and without damage to the newest header's record.
- `a_torn_newest_header_falls_to_the_older_one`,
  `both_headers_bad_is_damage_not_an_empty_store`,
  `a_damaged_record_falls_back_then_the_log_replays`,
  `a_failed_sync_poisons_and_the_open_replays`,
  `a_failed_commit_is_never_read_back_from_the_page_cache`,
  `a_rebuild_from_a_scan_reads_as_the_source`,
  `a_chunk_whose_pages_were_all_freed_is_still_written`.

Broken on purpose, each seen red: a page reused one commit early; no sync
before the header; no read from the device at open; a chunk the map grew into
not written. The last one was a real bug that the crash test found (seed 5):
a chunk whose pages were all freed before the commit was listed in the record
but never written.

`create` and `create_at` build the store in `versioned.tmp`, commit twice,
rename it to `versioned` and sync the names of the directory and its
ancestors, so that an open never finds a half-built store.

## Simulation (phase 5)

`crates/moonpool-sim-examples/src/versioned.rs`, binary `sim-versioned`. One
node, `VersionedNode`, owns a `moonpool-journal` and the store on its
simulated disk. Each step writes a batch to the journal keyed by its version,
truncates the journal up to `replay_from()`, applies the batch, moves the
horizon now and then, commits with probability 0.15, and reads. A ledger in
the `StateHandle` holds every version of every key in the window and outlives
the reboots; it is the oracle, and on the faulty disk it is also the healthy
peer.

- Reads: gets and scans at random versions of the whole window, scans in
  several pages while the horizon moves between two pages, reads just above
  and just below the horizon, and past the last version, during normal work
  and right after each open. Each answer equals the ledger, or is the typed
  refusal that the ledger predicts, or (faulty disk only) reports damage.
- Open: the durable version is at least the one the last commit
  acknowledged, the journal holds every batch after it, and the replay is
  checked against the ledger. On the faulty disk the newest header may be
  lost to rot after its commit read it back; the open then takes the older
  one and the journal replays (this is the one place where the faulty disk's
  judge accepts more than the honest one, and only what a fault explains).
- Damage on the faulty disk: the node deletes the store and rebuilds it with
  `create_at` from the ledger at the last version, then goes on.
- Faults: crashes and graceful reboots (attrition), `Chaos::Storage` with the
  honest mask (no corruption, wrong reads, read errors, misdirection, phantom
  writes or disk failure) or the full mask, and on the faulty disk
  `StoreStrike`: one rotted byte anywhere in the store's durable file (now
  and then both headers), often followed by a crash. Without the strike the
  random families rarely hit a page the store reads again, and a store that
  skipped its page checksum passed 100 of 100 seeds.
- The run ends when the chaos time is over and the node has applied 20 more
  batches: the workload waits for the state, never for a longer time.

Bugs the simulation found in the crate, each fixed in the crate:

1. The directory entry of the store was lost after a crash: `create` did
   not sync the parent directory. Fixed: sync the names after the rename.
2. One transient rotted read of a header made the open take the older
   header. Fixed: read a slot twice before calling it bad.
3. A header write that the device changed or misdirected stood behind an
   acknowledged commit. Fixed: read the header back from the device.
4. An open found a store whose name was not durable (a crash inside
   `create`), and the next crash lost it, so the node reused versions.
   Fixed: sync the names at open too. The simulation hits this window
   rarely (300 honest seeds stayed green without the fix), so
   `a_store_an_open_returned_survives_the_next_power_loss` cuts `create` at
   every step and goes red without it.

Broken on purpose, each seen red in the simulation: no refusal below the
horizon (honest disk: the reads reach freed pages and report damage); no
page checksum on a read (faulty disk, with `StoreStrike`: a scan answers
wrong pairs, 1 seed of 100).

One red seed came from the simulation itself, not the store: the node took
the batch in flight out of the ledger before it read the journal to settle
it, so a kill during that read made the ledger forget a batch that the
journal held. The next batch then reused the version. The ledger now keeps
the batch pending until the read settles it. 2 of 10,000 honest seeds were
red before the fix.

## Real disk (phase 6)

`examples/history.rs` runs the store on the real filesystem through
`TokioStorageProvider` and checks every answer against a model; CI runs it.
`examples/bench.rs` measures sustained overwrites. One run in the cloud
container of the build (overlay filesystem, not a dedicated disk; the
numbers show the shape, not a device's speed), release mode, default
`Config` (4 KiB pages, 8 MiB cache): 20,000 versions of 20 puts each on
20,000 keys, values of 100 bytes, a window of 2,000 versions, a commit every
10 versions, a scan of 100 pairs every 10 versions at a version in the
oldest tenth of the window.

| Operation | p50 | p99 | max |
|---|---|---|---|
| `apply` (20 puts) | 334 us | 611 us | 1.7 ms |
| `commit` (10 versions) | 10.1 ms | 12.0 ms | 16.9 ms |
| old scan (100 pairs) | 795 us | 1.6 ms | 3.3 ms |

The file grows to 19 MiB at version 2,000 (the window is full), 25 MiB at
8,000, and then stays at 25.4 MiB up to 20,000: space stops growing.

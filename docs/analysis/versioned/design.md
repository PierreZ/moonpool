# moonpool-versioned: design note

A durable, ordered key-value store that answers reads at any version between
its horizon and the last version applied. It is a multiversion B-tree on a
copy-on-write pager. This note is the record of the design: keep it true in
every phase.

State: phase 3 (the gate) passed; the pager comes next.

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

## Pager (phase 4, to be written)

To come: physical layout, map, commit order, open, fall back.

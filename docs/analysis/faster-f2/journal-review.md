# What moonpool-journal should borrow from FASTER and F2

A review of `moonpool-journal` (the bitcask store, format 7) against
Microsoft's FASTER (SIGMOD 2018) and F2 (PVLDB 2025). It changes no code. For
each idea it gives a verdict: adopt, adapt, defer or reject.

- Our code: moonpool `main` at `dcdb2f8` (PRs #602, #604, #605). Paths below
  are under `crates/moonpool-journal/src/`.
- Their code: `microsoft/FASTER` at `332ea7d`, the C++ tree. Paths below are
  under `cc/src/`.
- Date: 2026-12-12.

## Summary

FASTER and F2 are built for a different problem: many threads, keys of any
size, a data set larger than memory, and no promise about corruption. They
have no checksum and no write-ahead log. Our store has one owner, keys that
are `u64` positions, and three properties it must keep (CTRL): each record is
verifiable on its own, its identity survives damage to the record, and
appended data never changes.

So most of their mechanisms are rejected. What is worth taking is three
habits, not three mechanisms:

1. **The index holds an address, the log holds the rest** (idea 1). Our
   keydir holds 181 bytes per key: it keeps the whole identity of each
   write, in a B-tree whose nodes are half empty. A keydir that keeps an
   address holds 56 bytes per key in the same B-tree, and 24 in pages
   indexed by position where positions are dense (measured below). It needs
   no hash, no tag and no chain, because a position is already a perfect
   key.
2. **Scan the log by pages, not by records** (`core/log_scan.h`). Our
   replay, merge and scrub, and the open for the last batch, read one entry
   per call, through whole blocks.
3. **Compact by scanning the oldest region and asking the index "is this
   record still the live one?"** (idea 4). Our merge asks the opposite
   question: each call walks the whole keydir at least once.

The ranked list is in [Proposed changes](#proposed-changes). None of the
anomalies of FASTER and F2 can happen in our store today. Three are closed
by the single owner (`&mut self`), and the tombstone one by the rule that
pairs are deleted oldest first. That is recorded in
[Anomaly check](#anomaly-check), because the day the journal gets a reader
beside the writer, false absence opens again.

The review also found one fault in our recovery, by reading, not by a test:
[a witnessed batch can be dropped in silence](#found-on-the-way-a-witnessed-batch-dropped-in-silence)
under two faults.

Words used below, as the crate docs define them (`lib.rs`):

- **CTRL**: the paper *Protocol-Aware Recovery for Consensus-Based Storage*
  (FAST '18); **CLSTORE** is its local store.
- **Pair**: one data file and its hint file. **Fence**: the header of a pair
  records where the pair before it ends.
- **Witnessed**: a batch is witnessed when something other than its own
  damaged parts proves it was durable (an intact hint of it, a later batch,
  the next fence, the high-water mark).
- **High-water mark**: the last batch the metainfo proves durable.
- **Stamp**: the low 32 bits of the metainfo sequence number, written in
  each entry header.
- **The brief**: Pierre's task text for this review, which lists the eight
  ideas, the anomalies and his first opinion ("prior") on each.

## Current state of our store

### Record format and what each checksum covers

Layout: `format.rs:6-22`.

- **Entry** (`N.data`): a 64-byte header, then the payload, padded to 8
  bytes. The header holds the kind (put or clear), the index and count of the
  write in its batch, the payload length, the batch number, the position, the
  caller's 24-byte `Id`, the CRC of the payload, a stamp (the low 32 bits of
  the metainfo `seq`) and the header's own CRC. The header CRC covers bytes
  0 to 60, so it covers the identity and the payload CRC
  (`format.rs:300-307`).
- **Hint record** (`N.hint`): 64 bytes. It repeats the identity, and adds the
  entry's offset (in units of 8 bytes), the entry's header CRC and a CRC of
  its own (`format.rs:349-363`). One damaged hint names one entry.
- **File header**: block 0 of both files of a pair, one copy each. It names
  the pair and fences the pair before it: last batch, data end, hint end
  (`format.rs:139-153`).
- **Metainfo**: two copies in the `meta` file, 16 blocks apart. Caller bytes,
  floor, high-water mark (the last batch it proves durable), first pair kept
  (`format.rs:390-405`).
- Every CRC is CRC32C. The entry header CRC and the hint CRC are seeded
  with a tag of the journal id (`format.rs:121-123`); the payload CRC is
  not. The file header and the metainfo carry the format version under
  their CRC; entries and hint records carry no version.
- Every batch starts on a fresh 4 KiB block in both files, so a commit never
  rewrites a sector that holds acknowledged data.

### Keydir

`Keydir` is a `BTreeMap<u64, Located>` plus a count of live positions per
pair (`journal.rs:189-192`). A `Located` is 88 bytes (`journal.rs:164-171`):
the pair number, the whole `Ident` (kind, index, count, length, batch,
position, `Id`), the entry offset, the entry CRC, the hint record's offset
and a damaged flag.

Measured: **181 bytes per key** (`docs/benchmarks/journal-numbers.md`). The
number has a simple cause, reproduced in [the measurement](#keydir-measurement):
a B-tree leaf holds 11 slots, and keys inserted in rising order leave each
leaf with 6. So a key costs about 11/6 of its slot.

### Open and recovery

`Journal::open` (`journal.rs:543-639`), `scan` (`recover.rs:320-423`).

1. Choose the metainfo copy with the higher `seq`; rewrite the other.
2. Delete pairs below the metainfo's first pair.
3. Sync each file that is left and drop its cached pages, so the open reads
   the device (`read_from_device`, `io.rs:41-44`).
4. For each pair, in order: read the **whole hint file** into memory in one
   read, then copy it (`recover.rs:332`), and walk it batch by batch. An entry is read only where its hint is damaged, and for every
   entry of the last batch of the last pair (`check_tail`,
   `recover.rs:427-445`).
5. Start a new pair whose header fences the last one.

There is no full scan of the data files and no snapshot. The hint files are
the index on disk. Cost: 401 ms for 1 million keys, 65.6 MiB read. Each entry
of the last batch is read with two reads of a whole block (`read_entry`,
`recover.rs:157-185`): 8 MiB for a batch of 1,024 records of 64 B.

### Merge

`Journal::merge(budget)` (`journal/merge.rs:63-138`).

- **Trigger**: none. The caller calls it.
- **Input**: always the oldest pairs. For each input pair it visits, it
  filters the whole keydir for the positions that point into that pair
  (`merge.rs:73-79`), sorts them by offset, and reads each with
  `Journal::read` (one read call per entry, `merge.rs:91`). It stops
  visiting pairs when the budget is reached (`merge.rs:87-90`).
- **Output**: one ordinary batch in the active pair, whole or absent.
- **Retire**: the commit writes a metainfo whose first pair is the oldest
  pair that still holds a live position, and whose high-water mark covers
  the batch of copies. Only then the older pairs are deleted
  (`journal.rs:1120-1141`, `1164-1171`). An open deletes what a crash left
  of them.
- A damaged entry is never copied. It is reported, and it keeps its pair and
  every later pair.

Measured: 1.1 bytes written per payload byte copied.

### Tombstones

A `Clear` is one record for a range of positions (`format.rs:205-207`). It
removes the range from the keydir and holds no reference to its pair
(`journal.rs:230-235`). It is never copied by a merge. It leaves the disk
when its pair is deleted, and a pair is deleted only together with every
older pair (`first_live_pair`, `journal.rs:1153-1160`). The floor is not a
tombstone: it lives in the metainfo and only rises.

### Durability

A commit is two durable writes: the entries, then the hint records
(`write_batch`, `journal.rs:1196-1290`). A batch that sets the metainfo or
raises the floor adds two more. `commit` returns only after them. A crash
loses nothing that was acknowledged, with one exception that the crate docs
state: the last batch, when every hint of it is damaged, one of its entries
is damaged too, and nothing else witnesses it, reads exactly like a torn
commit and is dropped whole (`recover.rs:390-403`). Its clears and its
overwrites are undone with it. A failed or dropped commit poisons the
journal.

### Concurrency

One owner. `commit`, `merge` and `scrub` take `&mut self`; `read` and
`replay` take `&self`. There is no lock, no atomic, no background task. Over
a `Send` provider the journal is `Send`; over compio it stays on its thread.

### Stated goals

- CLSTORE of the CTRL paper: detect damage, tell a crash from corruption,
  name what was damaged, never truncate on a bad checksum (`lib.rs:1-16`).
- The same code in production and in simulation; faults are aimed with
  `Journal::layout`; crash moments are named with `hint!`.
- The simulation oracle accepts no excuse on an honest disk
  (`moonpool-sim-examples/src/journal.rs`).
- paros stores each consensus role in one journal. The journal does not
  replicate; it reports, and the replication layer repairs from a peer.

## Sources and what was checked

Read at `332ea7d`: `core/record.h`, `index/hash_bucket.h`, `core/key_hash.h`,
`core/f2.h` (read, delete, checkpoint, recover, background loop), the
compaction and conditional insert of `core/faster.h`, and the parts of
`index/mem_index.h`, `index/cold_index.h`, `core/persistent_memory_malloc.h`,
`core/light_epoch.h`, `core/read_cache.h`, `core/log_scan.h` and the
checkpoint state files that the sections below cite. Nothing of FASTER was
built or run.

**The two papers were not read again for this review.** `arxiv.org` and
`microsoft.com` are not reachable from the review's sandbox. Every claim
below that rests on a paper only (the 96 MiB against 3 GiB of compaction
memory, the 1 byte per cold key, the 20% memory crossover) is taken from the
brief and marked "paper". Every claim about behaviour was checked in the code.

The brief against the code:

- The line numbers of the brief are right: `InternalCompactWithLookup` at
  `faster.h:3592`, `InternalCompact` at `3803`, `InternalConditionalInsert`
  at `4018`; in `f2.h`, `Read` at `302`, `Delete` at `577`, `Checkpoint` at
  `619`, `Recover` at `695`, `CheckSystemState` at `857`.
- The tag sizes are right: 14 bits hot (`hash_bucket.h:175`), 3 bits cold
  (`hash_bucket.h:212`).
- The record header is 8 bytes with no checksum (`record.h:41-45`): a 48-bit
  previous address, 13 bits of checkpoint version, and the invalid, tombstone
  and final bits.
- "8 bytes of RAM per live key" is an approximation. A hot bucket is 64 bytes
  with 7 entries and an overflow pointer (`hash_bucket.h:318-325`), the table
  is sized in buckets, and keys that share a bucket and a tag share one
  entry. The real number depends on the load.
- The cold index `Grow` does throw "Not Implemented" (`cold_index.h:168-175`).

## The ideas

### 1. An index that does not store keys

**What it is.** A FASTER index entry is 8 bytes: a 48-bit log address, a
14-bit tag, a tentative bit (`hash_bucket.h:175-182`). Keys that collide on
bucket and tag are chained through the `previous_address` of each record
(`record.h:41`), and the reader compares the key in the record. The tentative
bit makes the insert of a new tag safe between threads
(`mem_index.h:344-353`).

**Which measured problem.** 181 bytes of RAM per key.

**Why the mechanism does not fit.** FASTER drops the key from the index
because keys are large and of any shape. Our key is a `u64` position: 8
bytes, the size of a whole FASTER entry. Hashing it and keeping a tag would
save nothing and would add collisions. And the chain in the log breaks CTRL:
one damaged record would hide every older record of its chain, and the
identity of a record would depend on another record.

**What does fit.** The habit behind it: the index holds where a record is,
and the log holds what it is. Our keydir does the opposite. Of the 88 bytes
of a `Located`, the batch, index, count, kind and position are already in
the entry header and in the hint record, and the entry CRC covers all of
them. What a read needs is the pair, the offset, the length and the CRC.
What fault aiming needs is the hint record's slot.

Two layouts, measured ([the measurement](#keydir-measurement)):

| keydir entry | in the `BTreeMap` | in pages of 256 positions |
|---|---|---|
| today: `Located`, 88 B | 181 B per key | |
| address, length, CRC, hint slot, and the `Id`: 44 B | 100 B per key | 48 B per key |
| address, length, CRC, hint slot: 20 B | 56 B per key | 24 B per key |

"Pages of 256 positions" is a `BTreeMap<position / 256, Box<[slot; 256]>>`.
It stores no key at all: the position is the index. That is what FASTER
wants from its hash and cannot have: no collision, by construction. It fits
a log, where positions are dense. For a journal with sparse positions it
wastes memory (one page per lonely key), so it needs a rule, for example a
page only where a run is dense and the B-tree elsewhere. The smallest
version is the slim entry in the same `BTreeMap`: 181 to 56 bytes per key,
with no new structure.

**What it weakens.**

- `State::Live { id, len }` and `State::Corrupt { id }` are answered from
  memory today. With the 20-byte entry, the `Id` of a live entry needs a read
  of its hint record. With the 44-byte entry nothing changes for the caller.
- Today the keydir is a third copy of the identity. If an entry and its hint
  both rot while the journal is open, `ReadError::Damaged` still names the
  `Id` from memory, and the fault shows as `DoubleFault` only at the next
  open. With a slim keydir it shows at the read. That is more honest, but it
  is a new error on the read path, and the simulation's oracle must know it.
- The read check `header.ident == at.ident` (`journal.rs:979-983`) becomes
  "the position matches and the header CRC matches". A misdirected read that
  returns another valid entry of the same journal at the same position passes
  with chance 2^-32. Keeping the batch number and the index in the batch
  (10 more bytes) makes it exact again; the batch number alone does not,
  because one batch may put the same position twice.

**Verdict: adapt.** Slim the keydir entry. Do not hash, do not tag, do not
chain. Whether the `Id` stays in memory is Pierre's call (question 1).

### 2. The cold index on disk

**What it is.** F2 packs cold index entries in chunks of 32 (256 bytes,
`cold_index.h:38-39`) and stores the chunks as values of a second small
`FasterKv`. RAM keeps one entry per chunk; the paper counts about 1 byte per
cold key. A cold read is two I/Os, each index update is a read-modify-write
of a chunk, and the index cannot grow (`cold_index.h:168-175`).

**Which measured problem.** None yet. After idea 1 a key costs 24 to 56
bytes. A journal of a consensus role is bounded by its floor.

**What it breaks.** A chunk in a log is a mutable-by-rewrite structure that
32 keys depend on. One bad block costs 32 addresses. They could be rebuilt
from the hint files, so nothing is lost for good, but the open could no
longer say "this is what the device holds" without the scan it has today.
It also makes a read cost two I/Os, and a commit a read.

**Smallest version.** Our hint files already are an index on disk. If RAM
ever is the limit, the next step is not F2's chunks: it is to keep in memory
only the pairs that are read, and to load the hint file of an old pair on
demand.

**Verdict: reject for now.** Reopen only if a real journal does not fit in
RAM at 24 bytes per key.

### 3. Hot and cold logs

**What it is.** `F2Kv` is two `FasterKv` and a background thread
(`f2.h:857`). All writes go to the hot log. Compaction of the hot log moves
live records to the cold log; compaction of the cold log moves them to its
own tail. Reads go hot, then cold (`f2.h:302-333`). A delete always writes a
tombstone at the hot tail, because a live copy may be in the cold log
(`f2.h:577-581`). The trigger is a size budget times a percentage
(`f2.h:797-799`).

**Which measured problem.** Merge write amplification. Measured: 1.1 per
byte copied. Not measured: how many times a long-lived entry is copied over
its life. With a prefix merge into the active pair, a cold entry is copied
once per turn of the log, so with a fraction `u` of the store live and cold,
the steady state is about `1 / (1 - u)` bytes written per byte of new data.

Two facts about our store change the picture:

- The "death spiral" of the F2 paper is about memory: compaction pushes hot
  records out of the in-memory part of the log. We have no in-memory log.
  Our only cost is the repeated copy.
- A consensus log dies by its floor. `truncate_prefix` empties the oldest
  pairs whole, and they are deleted with no copy at all. For that shape the
  write amplification of merge is zero, and there is nothing to split.

So the idea pays only for a journal that holds long-lived positions under
constant overwrite of others (a registry, a key-value use).

**What it would take here.** A second chain of pairs, the old generation.
The rules fall out of our replay order, and they are F2's rules:

- The old generation replays before the young one. That is correct because a
  merge always takes the oldest young pair, and a live entry there is older
  than every other young write.
- A tombstone that leaves the young generation must move to the old one,
  because it may hide an old entry. A tombstone merged inside the old
  generation's oldest pair is dropped. F2 does exactly this: hot-to-cold
  carries tombstones, cold-to-cold skips them (`faster.h:3883`).
- The fence chain, the high-water mark and the "first pair kept" of the
  metainfo each become two.

That is a format change and a second recovery path, for a workload nobody
has measured.

**Smallest version.** Report, per pair, the live bytes and the total bytes
(the keydir already counts live positions per pair). Then the caller can
measure the copy rate of its own workload, and a merge trigger like
bitcask's `needs_merge` or F2's budget can be written outside the journal.

**Verdict: defer the split; adopt the statistics.** The brief expected that
this is one of the cheapest wins. For the consensus log it is not needed,
and for a key-value use it is not cheap (question 4).

### 4. Lookup-based compaction and conditional insert

**What it is.** `InternalCompactWithLookup` (`faster.h:3592`) scans only the
oldest region with a page iterator (`faster.h:3613`, `log_scan.h:455`). For
each record, `InternalConditionalInsert` (`faster.h:4018`) appends it at the
tail only if the index chain holds no newer record for the key between the
record's address and the tail; if the chain changed under it, the copy is
marked invalid and the insert runs again (`faster.h:4172-4181`). Then the
log is truncated (`faster.h:3523`). Memory is bounded by the pages in
flight (paper: about 96 MiB instead of 3 GiB).

**Where we are.** We already have "oldest first, a budget per call, delete
last", and the copy is atomic (one batch). Our keydir is exact, so "is this
record live?" is one lookup, and no conditional insert is needed: nobody
else writes while `merge` holds `&mut self`.

But our merge runs the scan the wrong way round. It does not scan the oldest
pair; it scans the **keydir** for positions that point into the pair
(`merge.rs:73-79`). Each call walks the whole keydir at least once, and once
more for each pair it passes through, whatever the budget. At 1 million keys
a call with a small budget still visits 1 million entries, and a caller that
merges in small steps pays it at every step. It also reads each entry with
its own call (`merge.rs:91`). (A first aid that costs one line: the keydir
already counts the live positions of each pair, so a pair with none need not
be walked.)

**The fit.** Walk the hint file of the oldest pair, in order, with a cursor
that survives between calls (the scrub already has one). For each put
record, ask the keydir: does this position still point at this pair and this
offset? If yes, copy it. That is bitcask's own merge (`out_of_date`) and the
shape of F2's. The cost of a call becomes proportional to the records it
passes, live and dead, and is bounded by one pair. The
hint record carries the `Id`, so the merge does not need the keydir to hold
it, which makes idea 1 easier. The data is read in runs (see change 1).

**What it weakens.** No property, but one case needs care. The walk finds
each entry by adding up the lengths before it, as the open does
(`recover.rs:273-313`). A damaged hint record falls back to the entry
header. When a hint and its entry are both damaged in a sealed pair, the
walk cannot place the rest of that batch; today's merge can, because it
takes offsets from the keydir. Nothing is lost (the pair stays while a
position points into it), but the new merge must fall back to the keydir
for that batch, or it stalls.

**Verdict: adopt the structure, reject the conditional insert.**

### 5. In-place updates (HybridLog)

**What it is.** The log has a stable region on disk, a read-only region in
memory and a mutable region in memory where a record is updated in place
(`persistent_memory_malloc.h:664-673`: `read_only_address`,
`safe_read_only_address`, `head_address`, `flushed_until_address`).
Durability is what the last checkpoint holds.

**What it breaks.** All three CTRL properties at once. A record that can
change after it is appended cannot be checksummed at append time. A hint
record can no longer prove that its entry was durable before it. And "a
commit never rewrites a sector that holds acknowledged data" is the reason a
torn write can only be the last batch. It also ends `commit` as an
acknowledgement: a consensus role must not answer before its vote is on
disk.

It is also the only idea that speaks to our third weak spot (a lone small
commit writes 8 KiB), and the answer is no: the 8 KiB is one fresh block in
each file, and it is the price of the two properties above. The cure stays
with the caller: batch.

**Verdict: reject.**

### 6. Checkpoints instead of a scan or hint files

**What it is.** A fuzzy snapshot of the index, the log addresses at its
start and end (`checkpoint_state.h:61-67`, `100-103`), and a replay of the
log between them. F2 checkpoints the hot store, then the cold store, under
one token (`f2.h:619`, `checkpoint_state_f2.h`), and recovers both
(`f2.h:695-725`).

**Which measured problem.** Open time: 0.4 µs per key, 401 ms at 1 million
keys, of which the hint read is 61 MiB. That is not a problem at the sizes a
consensus role holds.

**What it weakens.** A snapshot of the keydir is derived data, so a damaged
one is not a loss: the open would fall back to the hint files. The cost is
elsewhere. Today the open walks every hint record, and that walk is what
finds a lost batch, a pair that ends before its fence, or a hint and an
entry both damaged. An open that trusts a snapshot skips that walk for the
old pairs, so those faults wait for the next scrub. "The open reports what
the device holds" becomes "the open reports what the snapshot said". And the
snapshot needs its own two copies, its own version and its own simulation
faults.

**Smallest version.** We have most of it. The fences already make a sealed
pair cheap to judge, and the hint file is an incremental checkpoint. What is
left to take is small:

- read the last batch's entries in one read, not two per entry;
- read a hint file in bounded pieces, not whole and then copied
  (`recover.rs:332`). The open holds the largest hint file once, twice
  during the copy, plus one `u64` per record (`recover.rs:119-128`). At the
  default file size (64 MiB) that is small. At the largest allowed
  (`MAX_FILE_SIZE`, 16 GiB) a hint file of small entries can be about as
  large as its data file.

**Verdict: defer the snapshot; adopt the two fixes.** Reopen if a real
journal opens in more than a second (question 5).

### 7. Read cache

**What it is.** A second in-memory log of records read from disk; index
chains pass through it (`read_cache.h:22`, `hash_bucket.h:186-187`). F2
guards a rare race where the cache could hold an older version
(`f2.h:336-343`).

**Fit.** The journal reads through the page cache by default
(`JournalConfig::direct_io` is `Disabled`, `journal.rs:66-73`). A consensus
role reads its tail, which is warm. With direct I/O there is no cache, and
then a cache of whole blocks outside the journal is simpler than a cache
inside the index.

**Verdict: reject.**

### 8. Epoch protection and latch-free structures

**What it is.** A table of per-thread epochs and a drain list of deferred
actions (`light_epoch.h:120-128`, `180`, `230`). It is what lets FASTER move
its region boundaries and truncate its log under running threads.

**Fit.** We have one owner and a deterministic simulator. Every interleaving
that epochs exist to make safe is excluded by `&mut self`. Epochs would add
states that the simulator cannot order (real threads), for no measured
contention.

**Verdict: reject.**

## Anomaly check

| Anomaly | Verdict |
|---|---|
| Lost update in the fuzzy region | Cannot happen |
| An old version overwrites a newer one during compaction | Cannot happen |
| False absence: a reader holds a location while merge retires the file | Cannot happen today; opens with a reader beside the writer |
| A tombstone dropped too early | Cannot happen |

One carve-out holds for the whole table. It is not a merge anomaly, but it
has the same effect: when the open drops the last batch as torn (the
exception under [Durability](#durability), and the fault
[found on the way](#found-on-the-way-a-witnessed-batch-dropped-in-silence)),
the clears of that batch are undone and the older version of each position
it overwrote is live again.

**Lost update in the fuzzy region.** Cannot happen because no record is ever
updated in place and there is one writer. An overwrite is a new entry; the
keydir moves to it after both durable writes (`journal.rs:1286-1288`).

**An old version overwrites a newer one.** Cannot happen because `merge`
holds `&mut self` from the moment it reads the keydir to the moment the
batch of copies is applied. No write can land between the read of an entry
and its copy. After a crash the replay order gives the same answer: the copy
is a later batch than its original and holds the same value, and any write
after the merge is a later batch than the copy. If the batch of copies is
torn, it is absent and the originals stay; if it is durable and the metainfo
is not, both exist and agree.

**False absence.** Cannot happen because a `read` borrows the journal, and
`merge` and `commit` need it exclusively; the compiler refuses the
interleaving. F2 needs a truncation counter and a second look
(`faster.h:2299`, `1029`, `3523`) for what the borrow gives us free. This
one opens the day the journal offers a reader that works beside the writer,
for example a long catch-up `replay` that must not block commits. Then a
reader can hold a pair number and an offset while a merge deletes the pair.
The cure is known and small: the reader keeps the pair's open file (an
unlinked file stays readable), and checks the keydir again when a read
fails. It should be designed with that reader, not before (question 6).

**Tombstone lifetime.** Precisely: a `Clear` is dropped when its pair is
deleted, and a pair is deleted when no live position points into it or into
any older pair, and the metainfo that says so is durable. A `Clear` can only
hide entries that were written before it, so they are in its own pair before
it, or in an older pair. All of them are deleted with it or before it. A
merge copy does not escape this: a position is copied only while it is live,
so no `Clear` after its last put exists yet, and a `Clear` written later is
later than the copy too.

What would resurrect a key: deleting a pair out of order (a middle pair that
holds a `Clear` while an older pair still holds an entry it hides), or a
metainfo that goes back to an older "first pair kept". The first is why a
merge by "the pair with the most dead bytes" is not possible without
carrying tombstones (idea 3). The second is detected, not prevented: a
header that names a deleted pair the metainfo still keeps refuses the open
(`journal.rs:727-734`), and an entry stamped later than the metainfo is
`MetaUpdateLost`. The stamp check is narrow: it runs only on the entries the
open reads, which are the last batch and the entries whose hint is damaged
(`recover.rs:295`, `439`).

One window is open by design and worth knowing: a merge reads an entry,
checks its CRCs, and the commit computes new CRCs from the bytes in memory
(`merge.rs:91-100`). A bit that flips in RAM in between gets a valid
checksum. A first write has the same window in the caller's buffer. Carrying
the original payload CRC through the copy would close it for merges.

## Found on the way: a witnessed batch dropped in silence

Found by reading `recover.rs`, by the fresh-context reviewer of this file,
and checked again by reading. **It is not reproduced by a test.**

The crate docs say that one intact hint record of a batch witnesses the
batch, and that a witnessed batch with a hint and its entry both damaged is
`OpenError::DoubleFault`. The scan does less:

- `batch_size` looks for a valid hint of the batch only in its **first** hint
  block, 64 records (`recover.rs:225-232`), then in its first entry header.
- `Hints::later_than` sees only records of a **later** batch
  (`recover.rs:150-153`).

So take the last batch of the log, with more than 64 writes and no metainfo
update after it. Damage its first hint block (one 4 KiB sector) and its
first entry header. Hint records 64 and up are intact, so the batch is
witnessed. But the scan finds no size for it, no later batch and no
high-water mark at or above it, and it stops there (`recover.rs:350-363`):
the batch is taken for the end of the log and dropped, and
`Recovery::torn` stays false. That is two faults on one batch, so the
honest answer is to refuse the open, not to lose an acknowledged batch in
silence. The cure is small: look for a valid hint of the batch in every
hint block up to the end of the file before the scan decides that nothing
names it.

## Proposed changes

Ranked by benefit over cost. None is started. Before the list, one fix that
is not an improvement: the fault of the section above (small, and it needs a
test that aims at the first hint block and the first entry header of a large
last batch).

| # | Change | From | Gain | Effort | Risk |
|---|---|---|---|---|---|
| 1 | Read entries in runs: the last batch at open, `replay`, the merge input, the scrub | `log_scan.h` (pages, not records) | Open reads 128 KiB, not 8 MiB, for a full last batch; replay and merge of small entries read each block once, not once per entry | small | low: same checks on the same bytes |
| 2 | Merge walks the oldest pair's hint file with a cursor, and asks the keydir if each record is live | idea 4; bitcask `out_of_date` | A call costs the records it passes, not the size of the keydir | medium | low to medium: same output batch, same retire rule; needs the keydir as a fallback for a batch with a double fault |
| 3 | Slim keydir entry, in the same `BTreeMap` | idea 1 | 181 to 56 B per key (100 if the `Id` stays) | medium | medium: `state()` and the damaged read path change; oracle to update |
| 4 | Read hint files in bounded pieces at open | idea 6 | Open memory no longer grows with the largest hint file | small | low |
| 5 | Per-pair live and total bytes in a public report | idea 3; bitcask `needs_merge`; `f2.h:797` | The caller can decide when to merge and can measure the copy rate | small | low |
| 6 | Keydir in pages of positions for dense runs | idea 1 | 56 to 24 B per key (100 to 48 with the `Id`) | medium | medium: two representations, or a rule for sparse journals |
| 7 | Carry the payload CRC through a merge copy | anomaly check | Closes the RAM window of a merge | small | low |

Deferred, each with the fact that would reopen it:

- **Generational merge** (idea 3): a journal with long-lived positions whose
  measured copy rate is high.
- **Keydir snapshot** (idea 6): an open that takes more than a second.
- **Hint files loaded on demand** (in place of idea 2): a journal that does
  not fit in RAM at 24 bytes per key.

Rejected: tags and chains in the log (1), F2's cold index (2), conditional
insert (4), in-place updates (5), the read cache (7), epochs (8).

Seen on the way, not from FASTER: a roll is on the commit path and costs up
to 67 ms (two new files, a directory sync). It is one commit in
`max_file_size / batch size`, and it sets the worst-case commit latency.

## Open questions for Pierre

1. **Does paros need `state(position)` to give the `Id` with no read?** If
   yes, the keydir keeps it (100 or 48 bytes per key). If a read of the hint
   record is acceptable, it goes (56 or 24).
2. **Is a check by position and header CRC enough for a read**, or must the
   keydir keep the batch number and the index so that the check stays exact
   (10 more bytes per key)?
3. **How many live positions does one role's journal hold between its floor
   and its tail, and how many journals does one process open?** That decides
   whether changes 3 and 6 are worth their risk now.
4. **Will any journal hold long-lived positions** (a registry, a key-value
   use)? Only then the generational merge is worth a design.
5. **What is the budget for an open?** 0.4 s per million keys today.
6. **Is a reader beside the writer planned** (a catch-up replay that does not
   block commits)? It is the one change that brings FASTER's anomalies with
   it.
7. **Should the journal decide when to merge**, or only report (change 5) and
   leave the decision to the caller, as today?

## Keydir measurement

The program below counts live heap bytes for 1 million positions inserted in
rising order. Its first number reproduces the 181 bytes per key of
`journal-numbers.md`, so the others can be read on the same scale. Run:
`rustc -O --edition 2024 main.rs && ./main` (rustc 1.100.1, x86-64 Linux).

```text
size_of Located 88 WithId 44 Slim 20
BTreeMap ascending, bytes/key: Located 180.9  WithId 99.6  Slim 55.6
pages of 256 by position, bytes/key: WithId 48.1  Slim 24.1
```

```rust
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LIVE.fetch_add(l.size(), Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Relaxed);
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static ALLOC: Counting = Counting;

#[derive(Clone, Copy)]
#[allow(dead_code)]
enum Kind { Put = 1, Clear = 2 }
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct Ident { kind: Kind, index: u16, count: u16, len: u32, batch: u64, position: u64, id: [u8; 24] }
/// Today's keydir entry (`journal.rs:164-171`).
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct Located { file: u64, ident: Ident, offset: u64, entry_crc: u32, hint_at: u64, damaged: bool }
/// Address, length, CRC, hint slot, and the `Id`: `state()` needs no read.
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct WithId { file: u32, offset8: u32, len: u32, entry_crc: u32, hint_slot: u32, id: [u8; 24] }
/// Address, length, CRC, hint slot.
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct Slim { file: u32, offset8: u32, len: u32, entry_crc: u32, hint_slot: u32 }

fn tree<V: Copy>(n: u64, v: V) -> f64 {
    let before = LIVE.load(Relaxed);
    let mut map = BTreeMap::new();
    for p in 0..n { map.insert(p, v); }
    let after = LIVE.load(Relaxed);
    drop(map);
    (after - before) as f64 / n as f64
}

fn pages<V: Copy>(n: u64, v: V) -> f64 {
    let before = LIVE.load(Relaxed);
    let mut map: BTreeMap<u64, Box<[Option<V>; 256]>> = BTreeMap::new();
    for p in 0..n {
        map.entry(p >> 8).or_insert_with(|| Box::new([None; 256]))[(p & 255) as usize] = Some(v);
    }
    let after = LIVE.load(Relaxed);
    drop(map);
    (after - before) as f64 / n as f64
}

fn main() {
    let ident = Ident { kind: Kind::Put, index: 0, count: 1, len: 0, batch: 0, position: 0, id: [0; 24] };
    let located = Located { file: 0, ident, offset: 0, entry_crc: 0, hint_at: 0, damaged: false };
    let with_id = WithId { file: 0, offset8: 0, len: 0, entry_crc: 0, hint_slot: 0, id: [0; 24] };
    let slim = Slim { file: 0, offset8: 0, len: 0, entry_crc: 0, hint_slot: 0 };
    println!("size_of Located {} WithId {} Slim {}", size_of::<Located>(), size_of::<WithId>(), size_of::<Slim>());
    let n = 1_000_000;
    println!("BTreeMap ascending, bytes/key: Located {:.1}  WithId {:.1}  Slim {:.1}",
        tree(n, located), tree(n, with_id), tree(n, slim));
    println!("pages of 256 by position, bytes/key: WithId {:.1}  Slim {:.1}", pages(n, with_id), pages(n, slim));
}
```

The pages hold `Option<slot>`, which costs 4 bytes per slot; a reserved
value for "empty" would bring the pages to 20 and 44 bytes per key.

The pair number is 32 bits here and 64 on disk: a journal that opens once a
second reaches 2^32 pairs after 136 years, and the keydir can hold the number
relative to the oldest pair. The slim layouts hold the damaged flag in a
spare bit of that number.

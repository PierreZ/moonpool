# moonpool-journal

A write-ahead journal that implements CLSTORE, the local storage layer of
*Protocol-Aware Recovery for Consensus-Based Storage* (Alagappan et al.,
FAST '18), laid out like [bitcask](https://github.com/basho/bitcask). It
detects damage, tells a crash apart from corruption, and names what was
damaged. A replication layer can then repair the entry from its peers
instead of truncating the log.

The journal uses only moonpool's local provider traits, which every `Send`
provider also implements. The same code runs over `TokioStorageProvider` in
production, over `CompioStorageProvider` on a thread-per-core runtime, and
over `SimStorageProvider` in simulation. Over a `Send` provider the journal
and its futures are `Send`.

## Why

A log that finds a bad checksum usually truncates there. That is correct for
a write that a crash cut at the tail. It is wrong for an acknowledged entry
that rotted: truncation can erase committed data across the whole cluster.
This journal keeps the identity of every entry twice: in the entry's header,
and in a hint record in another file. When the entry fails its checksum, the
hint proves that it was written and says which entry it was.

## Quick start

```rust
use moonpool_core::TokioStorageProvider;
use moonpool_journal::{Batch, ID_SIZE, Journal, JournalConfig, JournalId};

let provider = TokioStorageProvider::new();
let config = JournalConfig::default();
let mut journal = match Journal::<_>::open(provider.clone(), "wal", JournalId(7), config).await? {
    Some((journal, _recovery)) => journal,
    None => Journal::<_>::create(provider, "wal", JournalId(7), config, b"vote=none").await?,
};

// Positions go in any order; each put is (key, stamp, id, payload). The
// metainfo lands after the entries.
let mut batch = Batch::new();
batch.put(9, 1, [3; ID_SIZE], "set y=9").put(4, 2, [3; ID_SIZE], "set x=4").set_meta("vote=3");
journal.commit(batch).await?;

// Byte keys: a key-value store, same calls.
let mut kv = Journal::<_, Vec<u8>>::create(provider, "kv", JournalId(8), config, b"").await?;
let mut batch = Batch::new();
batch.put(b"user/42".to_vec(), clock.now(), [0; ID_SIZE], "{..}");
batch.clear(b"tmp/".to_vec().., clock.now());
kv.commit(batch).await?;
```

## Features

| Type or method | Role |
|---|---|
| `Journal<P, K = u64>` | `create`, `open` (recover), `commit`, `read`, `replay`, `keys`, over any `LocalStorageProvider`; `Send` when `P` is. `K` is `u64` (positions) or `Vec<u8>` (byte keys up to `MAX_KEY`, 4 KiB) |
| `Journal::replay` / `Replay` | The keys of a range, in order, up to a limit in bytes, each with what a read answers, and the key where the limit stopped it |
| `Key` | The sealed trait of the two key types: bytes on disk, compared as bytes |
| `Journal::peek_meta` | Read a closed journal's metainfo without recovery, repair or sync (`u64` keys). Only an open makes the value safe to act on |
| `Batch` | What one commit makes durable, whole or not at all: `put`, `clear`, `truncate_prefix`, `set_meta` |
| `JournalConfig` | The size at which a data file rolls (`max_file_size`, bitcask's knob); the step by which the active files grow ahead with zeros (`grow_step`); the bytes of a hint file that an open reads at once (`hint_window`); the bytes of entries in one stretch (`stretch`); one place in memory for each key (`exact_index`, off); the longest key (`max_key_len`); direct I/O; the shard the journal is one copy of (`shard`): each put is then declared to the simulator with `record!`, its key's record id the identifier (the position, or a 64-bit hash of a byte key), so damage costs one key, not the whole copy, and a snapshot put with `Batch::put_for` costs each key that it replaced |
| `Id` / `JournalId` | The caller's 24-byte identity per entry; the journal's own identity |
| `State` / `Entry` / `Recovery` | What a key holds, known without a read (`Empty`, `Live`, or `Corrupt` with the identity and the stamp that survived); an entry read back (key, stamp, id, payload); what opening found and repaired |
| `Journal::damaged` | The keys whose entry is known damaged, with their identity, without a walk of all keys |
| `Journal::layout` / `Layout` / `Region` | Async: the identity, and the file and byte range of a key's hint record, its copy in the key area (long keys), and its entry, for diagnostics |
| `Journal::pairs` | The numbers of the file pairs on disk |
| `destroy` | Deletes a journal that the caller gives up. A crash that cuts the deletion leaves the whole journal, `OpenError::MetaLost` or nothing, never a shorter journal |
| `OpenError` / `CommitError` / `ReadError` / `Durable` | Operating errors versus evidence of damage (`OpenError::is_evidence`) |

- **Keys in any order.** An entry is a key, a stamp and an opaque `Id`,
  written in any order, with gaps and overwrites. Entries are appended in
  arrival order, and the keydir in memory leads each key to its latest
  entry. Keys compare as their bytes on disk; a `u64` key is
  8 bytes big-endian, so byte order is numeric order.
- **Memory by runs of keys, not by key.** The entries of the last stretch
  (`JournalConfig::stretch` bytes) have one place each in memory. When a
  stretch closes, each run of live keys that follow one another becomes one
  extent. Positions written in order take one extent for a whole stretch;
  positions in no order take one each, and byte keys keep one place each. A read of an old key reads the hint
  records of its stretch, then the entry; the last few stretches read stay
  in memory. `exact_index` keeps one place for each key instead.
- **A stamp on every write.** `put` and `clear` take a `u64` stamp, the
  caller's (a time, a logical clock, a versionstamp), as bitcask keeps a
  timestamp. Reads and damage reports return it; a merge keeps it.
- **A batch is whole or absent** after a crash.
- **Tombstones and a floor.** `clear` removes any range of keys, with any
  bounds, an unbounded end too. `truncate_prefix` raises the floor and deletes
  from the front the file pairs that hold nothing live.
- **Metainfo.** The caller's node-unique state (a promise, a vote) is up to
  4 KiB, in two copies in its own file. A crash can leave a batch durable
  without its metainfo, never the metainfo without its batch. A commit
  reads both copies back before it answers, and writes a wrong one again, so
  that one misdirected write cannot leave the old value behind. The read
  comes from the device where the file system has direct I/O.
- **Two faults are evidence, not a crash.** A hint record and its entry both
  damaged in a batch that something else proves durable (an intact hint of
  the batch, a damaged hint that was written, a later batch, the next pair's
  header, the metainfo's high-water mark) refuse the open (`DoubleFault`) instead of dropping an
  acknowledged entry. An entry stamped later than the metainfo proves that
  the metainfo lost an update (`MetaUpdateLost`). A running journal that
  needs such an entry answers `DoubleFault` too, from a read, a commit or a
  merge, and names the key.
- **An open reads what the device holds.** A commit can fail because the
  kernel could not write its pages back (fsyncgate); the kernel then marks
  those pages clean. So an open syncs each file, then drops its cached
  pages, before it reads it.
- **Durable writes, no copy.** Each commit is two durable writes
  (`pwritev2(RWF_DSYNC)` on Linux): the entries, then their hint records,
  each from a block-aligned buffer the commit encoded in place.
- **A full disk is not a failure.** A batch that does not fit answers
  `CommitError::NoSpace`: it is absent, and the journal still takes commits.
  A floor raise alone needs no room and frees some, and an open needs none:
  a file of 32 KiB, the reserve, pays for the new pair.
- **Crash hints.** A commit names its moments with `moonpool_buggify::hint!`.
  They are no-ops in production; in a simulation the simulator may reboot
  the process at one of them.

- **Merge.** `merge(budget)` copies the live entries of the oldest pairs
  into the active pair, as one batch, then deletes each pair that holds
  nothing live, once the metainfo that lets it go is durable (bitcask's
  merge). Each call goes on from a cursor in the oldest pair, so it costs
  the stretches it passes, not the size of the keydir. The copies of a call
  lie in key order, after the largest one. Loop until the pairs that were
  old at the start are gone, not until only one pair is left. A damaged
  entry is reported and keeps its pair. `needs_merge()` says when a merge
  is worth its writes: 60 % of the bytes that the batches take are dead or
  padding (bitcask's `frag_merge_trigger`), from `merge_from` bytes on
  (8 MiB). A commit of one small record is nearly all padding, and a merge
  packs many of them into one batch. It says so too when a journal with
  few live bytes collected many small pairs (each open starts one), and when
  a dead record is damaged.
- **Scrub.** `scrub(budget)` reads the journal back from the device in
  steps: it rewrites a damaged metainfo or file header copy from the value
  the open holds, writes a damaged reserve again, rebuilds a damaged hint
  record from its entry, and reports
  a damaged live entry, before a second fault on the same twin makes the
  next open refuse.

## On disk

```text
<dir>/meta                   metainfo copy A (blocks 0-1) and copy B (blocks 16-17)
<dir>/<N, 20 digits>.data    the entries of pair N (72-byte header, key, payload), appended
<dir>/<N, 20 digits>.hint    their 128-byte hint records, then each batch's key area, appended
<dir>/reserve                32 KiB of filler, given back when the disk is full
```

As in bitcask, each open starts a new pair (unless no batch went into the
last one), and a pair rolls once its data file passes `max_file_size`. Block 0 of both files holds a copy of the pair's
header, which fences the pair before it: its last batch and where its two
files end. Every batch starts on a fresh 4 KiB block in both files, so a
commit never writes a sector that holds acknowledged data. The active
pair's files grow ahead of the batches by steps of zeros (up to
`grow_step`), written durable, so a commit's durable write syncs its own blocks and not the
file's size and block allocation; the zeros read as nothing at open. Every
CRC is seeded with the journal's id. A hint record holds a key of up to 56
bytes; a longer key goes to its batch's key area, after the batch's hint
records. Every key is also in its entry, so either copy rebuilds the other.
The format is version 9.

## Feature flags

`compio-providers` runs `tests/compio_filesystem.rs` and the `backends`
example over `CompioStorageProvider`; the journal itself needs no backend.
The crate depends on `moonpool-core` with `default-features = false`. Enable
`moonpool-core/tokio-providers` in your application to use the real
filesystem.

## Testing

`tests/journal.rs` runs the journal on the simulator's storage:

- positions in any order, the floor and tombstones, the metainfo copies,
  rolls and deleted pairs;
- one test per row of the recovery table, aimed with `Journal::layout`:
  a rebuilt hint, a `Corrupt` entry under a valid hint, a hint and an entry
  both damaged in a witnessed batch (`DoubleFault`), a lost batch, a lost
  pair, a metainfo older than a stamp (`MetaUpdateLost`), a damaged header;
- a commit that fails on a failed writeback (fsyncgate), then a restart with
  no power loss: the restart never reads the failed batch from the page
  cache;
- crash loops under two fault models (the paper's sector-atomic model, and
  moonpool's full model with lost, latent and shorn sectors), with crashes
  inside recovery, floor raises and merges that delete pairs, scrubs, rolls,
  one hint rotted between rounds, and restarts right after a failed commit. The oracle
  accepts no damage at all on acknowledged data, and a batch is whole or
  absent.

`JOURNAL_CRASH_SEEDS` raises the seed count. `JOURNAL_CRASH_SEED` replays one
seed.

`tests/byte_keys.rs` runs a journal of byte keys: keys of every length the
format cares about (empty, prefixes of each other, 56 and 57 bytes, 4 KiB),
clears with every kind of bound, a floor between prefix keys, the stamp
kept through reopen, merge and scrub, a key area rotted and rebuilt, a long
key lost in both copies, and a journal opened under the other key type.

The simulation (`moonpool-sim-examples`, `sim-journal`) draws per seed
whether the journal is keyed by `u64` or by bytes, maps each position to a
byte key that keeps their order, and checks every stamp it reads back.

## Examples

`examples/accept_log.rs` runs the journal on the real filesystem. A Paxos
acceptor stores accepts at their slots in arrival order, restarts, finds one
rotted accept reported with its ballot, and repairs it as if from a peer.
Then it raises the floor and merges its old file pairs away, and a scrub
rebuilds a hint record that rotted while the journal ran:

```sh
cargo run -p moonpool-journal --example accept_log
```

`examples/bench.rs` measures commits on the real filesystem. Each writer
owns one journal and commits back to back for a fixed duration. It reports
throughput, commit latency percentiles and fairness between writers, and
`--csv` writes a time series with the page-cache dirty bytes.
`--max-file-kib N` makes pairs roll often, `--truncate-every N` raises the
floor so pairs are deleted, and the report gives the latency of the commits
that rolled. Run it in release mode on the disk under test (the default
directory is under `target/`; tmpfs is refused):

```sh
cargo run --release -p moonpool-journal --example bench -- \
    --writers 4 --record-size 4096 --batch 1 --duration 10
```

`examples/numbers.rs` gives the numbers of the store: durable writes,
syncs and bytes per commit for several batch shapes, commit latency, the
write amplification of a merge at 10%, 50% and 90% live, the time and bytes
read of an open from 10,000 to 1,000,000 keys, and the keydir's memory per
key. Every file call goes through a counting provider, so the counts are
exact. The numbers of one run, and how they compare with bitcask, are in
[`docs/benchmarks/journal-numbers.md`](../../docs/benchmarks/journal-numbers.md):

```sh
cargo run --release -p moonpool-journal --example numbers
```

`examples/backends.rs` runs the same journal on Tokio and on compio, on the
real filesystem: sequential durable appends, concurrent writers, and the
recovery of a large journal, buffered and with direct I/O. It prints the
environment and the results as Markdown:

```sh
cargo run --release -p moonpool-journal --features compio-providers \
    --example backends -- --duration 5
```

`crates/moonpool-sim-examples/src/journal.rs` runs the journal inside a full
simulation, with one node crashed over and over by attrition, on a faulty
disk (damage must be reported, never hidden) and on an honest disk (no
damage may be reported at all), and a hash chain that a lost, repeated or
reordered entry breaks. On half of the seeds the disk fills up now and then:

```sh
cargo xtask sim run journal
```

## Documentation

- [API documentation](https://docs.rs/moonpool-journal)
- [A Crash-Aware Journal](https://pierrez.github.io/moonpool/part5-building-on-top/08-journal.html) in the Sim Book

# moonpool-journal: the numbers of the bitcask store

What the bitcask store (format 9, byte keys and stamps) costs on a real disk: syncs and bytes per
commit, commit latency, the write amplification of a merge, the time of an
open as the journal grows, and the memory of the keydir per key. The last
section compares each number with what `basho/bitcask` does at `d84c8d9`.

## Summary

- **A commit is two durable writes**, whatever its size: the entries, then
  their hint records. A commit that sets the metainfo or raises the floor
  adds two (the two metainfo copies). A roll adds a directory sync. No
  commit calls `fsync`: each durable write is one `pwritev2(RWF_DSYNC)` on
  Linux. (Where `RWF_DSYNC` is not supported, the Tokio provider falls back
  to a write and an `fdatasync` inside the call; the counter cannot see
  that.)
- **A small commit syncs its own blocks, not the file's size.** The
  active files grow ahead of the batches by steps of zeros, written
  durable (`JournalConfig::grow_step`, 256 KiB), so a batch lands in space
  the file already holds and its durable write moves no file size and no
  block allocation. On this disk that halves a small commit: p50 0.35 ms
  to 0.18 ms for one 128-byte record, and one journal commits about 2.3
  times as often (section [Growing ahead](#growing-ahead)). A write of
  more than a quarter of a step (64 KiB) appends instead.
- **Small commits pay for whole blocks, twice.** Every batch starts on a
  fresh 4 KiB block in both files, so one 128-byte record takes 8 KiB, and
  the zeros written ahead of it take 8 KiB more: 16 KiB written (write
  amplification 129.8; 64 before the growth ahead). Batching removes it:
  64 records of 128 B write 48 KiB (6.0), 64 records of 4 KiB write 1.1
  times their payload (they append).
- **Commit latency** on this disk is about 0.13 to 0.8 ms at p50 and 0.7
  to 2.6 ms at p99. A roll to a new pair costs up to about 8 ms in these
  runs (new files and a directory sync; 67 ms in an earlier run).
- **A merge writes about 1.2 bytes per payload byte it copies**, from 10%
  to 90% live: the entry headers and keys, the hint records and the padding
  of each batch to a block. It frees what is dead (40.9 MiB down to 6.0 MiB
  at 10% live).
- **A merge call costs what it passes, not the keydir.** With a budget of
  64 KiB (512 small entries), one call takes about 1.4 to 1.5 ms at 100,000
  and at 1,000,000 keys, where it took 6.0 and 28.6 ms when each call
  walked the whole keydir. It goes through the oldest pair, stretch by
  stretch, from a cursor kept between calls.
- **An open costs about 0.7 µs per key at 1 million keys** (679 ms; 318 ms
  in format 7). It reads every 128-byte hint record (twice the 64 bytes of
  format 7, for the stamp and an inline key of up to 56 bytes) and every
  entry of the last batch.
- **Entries are read in runs**, not one by one: the last batch at open,
  `replay`, the input of a merge and a scrub read entries that sit close
  together with one call. A replay of a million 64-byte records reads
  138 MiB in 140 calls (0.49 s), where it read 3.9 GiB in a million calls
  (30 s).
- **A journal of positions written in order holds about half a byte per key**
  in memory: 0.5 MiB for a million keys, where one place for each key took
  215 MiB. A closed stretch of the data file (32 KiB) keeps one extent for
  each run of keys, not one place for each key. A `u64` key that follows no
  other takes a run of its own: about 63 bytes for positions written in random
  order. Byte keys have no runs, so each has its place: 270 bytes per key for
  16-byte keys. With `JournalConfig::exact_index` a `u64` key costs 225 bytes.
- **A replay of old keys reads their hint records too**: 260 MiB in place of
  138 MiB for a million keys of 64 B.
- **Byte keys cost their length on disk and at open.** At a million keys,
  16-byte keys open in 910 ms and read what u64 keys read (they fit in the
  hint record); 64-byte keys go to the batch's key area and open in
  1,245 ms, reading 183 MiB.

## Reproduce

```text
cargo run --release -p moonpool-journal --example numbers
```

The example is `crates/moonpool-journal/examples/numbers.rs`. Every file
call goes through a counting wrapper around `TokioStorageProvider`, so the
counts of syncs and bytes are exact. A global allocator that counts live
heap bytes measures the keydir. `--quick` runs small sizes; CI runs it that
way so the example keeps working. `--path` must be on the disk under test;
the default is under `target/`. The tables below are the example's output
as printed; ratios are rounded to one decimal.

Commit throughput with many writers is `examples/bench.rs`; the comparison
of Tokio and compio, buffered and direct, is `examples/backends.rs`
([journal-backends.md](journal-backends.md)).

## Environment

| | |
|---|---|
| machine | a cloud sandbox VM (Firecracker guest), 4 vCPUs, Intel Xeon @ 2.10GHz |
| kernel | 6.18.44 |
| filesystem | ext4, the guest's root filesystem on virtio-blk |
| build | release |
| date | 2026-12-14, moonpool `main` at `ac0c46a` plus byte keys and stamps (format 9); the Growing ahead section 2026-12-12 at `3deb393` plus `grow_step` |

**This is not a database host.** A sync here takes a few hundred
microseconds, so the host very likely absorbs flushes in a write-back cache
(inferred, not checked). On an NVMe device the sync is a larger or smaller
part of each commit depending on power-loss protection. The counts (syncs,
bytes, bytes per key) do not depend on the machine; the times do.

## Commits

2,000 commits per shape, one journal, back to back. Counts are per commit.
Write amplification is bytes written over payload bytes.

| batch | durable writes | fsyncs | dir syncs | bytes written | write amplification | p50 µs | p99 µs | max µs |
|---|---|---|---|---|---|---|---|---|
| 1 × 128 B | 2.0 | 0.0 | 0.0 | 16609.3 | 129.8 | 126 | 1075 | 1620 |
| 1 × 4 KiB | 2.1 | 0.0 | 0.0 | 24768.5 | 6.0 | 152 | 733 | 8887 |
| 64 × 128 B | 2.1 | 0.0 | 0.0 | 49246.2 | 6.0 | 176 | 968 | 2827 |
| 64 × 4 KiB | 2.1 | 0.0 | 0.0 | 287098.9 | 1.1 | 791 | 2643 | 6703 |
| 1 × 4 KiB + metainfo | 4.1 | 0.0 | 0.0 | 41152.5 | 10.0 | 272 | 1048 | 3229 |
| 1 × 4 KiB, roll every 64 KiB | 2.6 | 0.0 | 0.1 | 25083.9 | 6.1 | 158 | 2237 | 8047 |

These rows were measured on format 9 (2026-12-14). The rows of format 7,
with the files growing ahead, wrote 32,928, 274,674 and 32,961 bytes for
the 64 × 128 B, 64 × 4 KiB and metainfo rows: the 72-byte headers and
128-byte hint records of format 9 push a batch of 64 small records over
another block in each file, and the metainfo is two blocks per copy now.
Before the growth ahead (the PR that adds `grow_step`) The same run on the code before it, on the same
VM, gave p50 354, 506, 527, 926 and 649 µs for the first five rows, with
the bytes written halved (8,192, 12,288, 16,384, 270,365 and 20,480).

Where the bytes go, for one 4 KiB record: the entry is a 72-byte header, its
key and the payload, padded to two blocks (8 KiB); its hint record is 128
bytes, padded to one block (4 KiB); the zeros the two files grew by ahead of them
are as many bytes again, written once per step (about 0.1 more durable
writes per commit). A metainfo update writes two blocks per copy.
A roll writes the new pair's headers (one block per file) and syncs the
directory; at a 64 KiB file size, about one commit in eight rolls (the
1,020 extra bytes per commit over the 1 × 4 KiB row, at 8 KiB per roll).

## Growing ahead

`examples/bench.rs`, 150-byte records (one per commit unless noted), each
writer on its own journal, 5 s per run, the code before and after the
change run in turn on the same VM, 2 or 3 runs each, means:

| writers | shape | commits/s before | commits/s after | p50 µs before | p50 µs after |
|---|---|---|---|---|---|
| 1 | 150 B | 1,743 | 3,974 | 472 | 185 |
| 4 | 150 B | 6,430 | 10,052 | 574 | 321 |
| 16 | 150 B | 11,261 | 15,095 | 1,254 | 810 |
| 100 | 150 B | 15,163 | 15,870 | 5,051 | 5,168 |
| 4 | 4 KiB | 5,920 | 9,221 | 604 | 323 |
| 4 | 64 × 128 B | 5,471 | 6,561 | 651 | 439 |
| 4 | 64 × 1 KiB | 3,925 | 4,473 | 853 | 695 |

Why: a profile of one writer (`perf`, the code before) spent about 40% of
its time in the file system syncing the inode and the block allocation
that each append changed (`ext4_write_inode`, `fsync_buffers_list`), on top
of the data blocks. This root filesystem has no ext4 journal, so each of
those is one more synchronous write; on a journaled ext4 or xfs it is a
journal commit. A batch that lands in zeros the file already holds changes
neither. With 100 writers the device queue is full either way, so the gain
is small; the p99 rises a little where a commit pays for the next step of
zeros.

## Merge

32,768 records of 1 KiB, 64 per commit, files rolling at 2 MiB (16 sealed
pairs). Then the dead positions are cleared (one tombstone per run of dead
positions), and `merge` is called with a budget of one file until every pair
that was sealed before the merge is gone. Write amplification is every byte
the merge wrote (entries, hint records, metainfo) over the payload bytes
it copied. Live keys that are already in the active pair are not copied. The table is
format 9; the prose below compares runs of format 7, where each pair held
less (16 sealed pairs, 36.6 MiB on disk).

| live | pairs merged | calls | payload copied | bytes written | write amplification | syncs | bytes read | read calls | disk before | disk after | time ms |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 10% | 17 | 2 | 3.1 MiB | 3.8 MiB | 1.2 | 11 | 26.7 MiB | 1655 | 40.9 MiB | 6.0 MiB | 111 |
| 50% | 17 | 9 | 16.7 MiB | 20.3 MiB | 1.2 | 60 | 41.9 MiB | 283 | 40.9 MiB | 22.4 MiB | 171 |
| 90% | 17 | 15 | 27.8 MiB | 33.9 MiB | 1.2 | 102 | 40.0 MiB | 326 | 40.9 MiB | 35.9 MiB | 162 |

Each call commits one batch of copies (two durable writes) and the metainfo
that lets the merged pairs go (two more); deleting files and rolling onto
new pairs add directory syncs, about 6 syncs per call in all. The merge
reads the live entries of each input pair in file order, in runs: entries
that sit at most one block apart are read with one call, up to 1 MiB per
call, and each entry's CRCs are checked in memory before it is copied. A
run reads no further than the call's budget and its batch can take, so a
merge with a small budget does not read 1 MiB for one entry. At 50% and
90% live, about 50 read calls read the input (one call per entry before:
17,352 and 28,920 calls, 84.7 and 141.2 MiB, 603 and 1,002 ms; now 35.1
and 33.5 MiB, 117 and 137 ms).
At 10% live, the runs read the dead entries between two live ones when
the gap is one block or less: 22.8 MiB read where one read per live entry
read 15.5 MiB, in 1,298 calls instead of 3,174, and 89 ms instead of 140.

The merge finds the live entries by walking each input pair's hint records,
so it now also reads the hint files: about 2 MiB more in all, and about 190
more read calls (in this run the first hint read of a pair was one block,
and each next one twice as large, up to 1 MiB; a merge now reads whole
stretches, which this run does not measure). The bytes and calls above are
this run's; the times are within the noise of this disk (the same run on the code
before the cursor: 103, 117 and 197 ms).

## Merge calls on a large keydir

A journal of N live records of 64 B, 1024 per commit, files rolling at 2 MiB, then 50 `merge` calls with a budget of 64 KiB each: the cost of one call, which copies about the same entries whatever N is.

| keys | pairs | copied per call | µs per call | bytes read per call | read calls per call |
|---|---|---|---|---|---|
| 100000 | 7 | 456 | 1392 | 151.8 KiB | 8.1 |
| 1000000 | 66 | 456 | 1479 | 151.8 KiB | 8.1 |

Before the cursor, each call walked the whole keydir to find the live
entries of the oldest pair, so its cost grew with the keydir: 5,959 µs per
call at 100,000 keys and 28,617 µs at 1,000,000 keys (64.0 KiB read in one
call per call, the same example on `dd1464a`). Now a call reads the hint
records from where the last one stopped and asks the keydir about each
one, so it costs the same at both sizes. It reads about 59 KiB of hint
records per call for 512 entries (32 KiB of records): the doubling hint
reads go past the last entry the budget takes, and each call reads again
the block the last one stopped in.

## Open

A journal of N records of 64 B, 1,024 per commit, default files (64 MiB),
closed and opened again.

| keys | data + hint files | pairs | open ms | µs per 1,000 keys | bytes read | read calls |
|---|---|---|---|---|---|---|
| 10000 | 2.7 MiB | 2 | 7 | 774.0 | 1.4 MiB | 6 |
| 100000 | 26.0 MiB | 2 | 77 | 775.9 | 12.3 MiB | 6 |
| 1000000 | 259.5 MiB | 4 | 679 | 679.5 | 122.2 MiB | 124 |

The open syncs each file and drops its cached pages first, so it reads the
device, not the page cache. Then it reads every hint record (128 bytes per
key: 122 MiB at a million keys), 1 MiB at a time (`JournalConfig::hint_window`)
in each pair but the last, whose hint file it reads whole, and every entry
of the last batch, in runs: one read for the whole last batch when it is
1 MiB or less. The runs above end on partial batches (784, 672 and 576
records of 128 bytes each with their headers: 98, 84 and 72 KiB). Before
this change each entry of the last batch was read on its own, header then
payload, each through a whole 4 KiB block: 6.8, 11.4 and 65.6 MiB read in
1,573, 1,349 and 1,160 calls, and 52, 86 and 401 ms. A full last batch of
1,024 records of 64 B read 8 MiB; it now reads 128 KiB.

## Keydir memory

The live heap bytes of the process after the open, minus before it, with
the journal held: the keydir and the table of pairs.

| keys | heap held by the open journal | bytes per key |
|---|---|---|
| 10000 | 10.6 KiB | 1.1 |
| 100000 | 54.7 KiB | 0.6 |
| 1000000 | 482.6 KiB | 0.5 |

These positions were written in order, so each stretch of 32 KiB is one
extent. With one place for each key (`JournalConfig::exact_index`, and every
version before the extents) the same run gives 2.1, 21.5 and 214.7 MiB: 225
bytes per key.

The open itself holds more for a moment: the hint window, and for the last
pair its whole hint file. With extents the peak is 2.5, 25.2 and 17.1 MiB.
Before them, the peak of live heap bytes during the open, minus
the bytes before it, measured on one machine on the same day, with each hint
file read whole and then in windows:

| keys | hint files read whole | in windows of 1 MiB |
|---|---|---|
| 10000 | 4.0 MiB | 3.8 MiB |
| 100000 | 38.3 MiB | 34.7 MiB |
| 1000000 | 338.9 MiB | 223.3 MiB |

The first two journals hold one pair with records, which is the last one, so
the open reads it whole. At a million keys the open holds 9 MiB beside the
keydir, not 124 MiB. Two runs of each took 588 and 519 ms before, 559 and
514 ms after.

The keydir holds one `Located` for each key of the last stretch, and for each
key that is known damaged. A `Located` holds the pair number,
the whole identity of the write (kind, index and count in its batch, length,
batch, the caller's 24-byte `Id` and 8-byte stamp), the entry's offset, its
CRC, the offset of its hint record and, for a long key, the offset of the
key in the key area. With the B-tree's node overhead, that is 225 bytes per
u64 key (181 in format 7, without the stamp and the key's place). A byte
key adds a `Vec<u8>`: its 24-byte header and its bytes on the heap.

## Byte keys

The open table for a journal of 1000000 byte keys of 64 B records, 1024 per commit: keys of 16 bytes fit in the hint record, keys of 64 bytes go to the batch's key area. Heap is measured as for the keydir above.

| key bytes | data + hint files | open ms | bytes read | heap held | bytes per key |
|---|---|---|---|---|---|
| 16 | 267.1 MiB | 910 | 122.2 MiB | 257.8 MiB | 270.3 |
| 64 | 373.9 MiB | 1245 | 183.3 MiB | 303.5 MiB | 318.3 |

A 16-byte key costs no more disk or read than a u64 key at open: it
sits in the 128-byte hint record. A 64-byte key is past the 56 inline
bytes, so each batch writes its keys again in a key area after its hint
records (with a CRC per key), and the open reads that area too: 61 MiB
more at a million keys. The entry keeps a copy of its key, so a damaged
key area is rebuilt from the entries.

## Replay and scrub

A journal of N records of 64 B, 1024 per commit, default files (64 MiB), opened again. Then `replay(..)` reads every position, and `scrub` is called with a budget of 1 MiB until it ends a pass. The scrub counts include its syncs and its reads of the metainfo, the file headers and every hint record.

| keys | replay ms | replay bytes read | replay read calls | scrub calls | scrub ms | scrub bytes read | scrub read calls |
|---|---|---|---|---|---|---|---|
| 10000 | 2 | 1.4 MiB | 2 | 3 | 10 | 2.7 MiB | 36 |
| 100000 | 29 | 13.8 MiB | 14 | 25 | 83 | 26.4 MiB | 300 |
| 1000000 | 485 | 137.9 MiB | 140 | 245 | 881 | 263.3 MiB | 2941 |

Replay reads the live entries of each pair in file order, in runs, then
answers in position order. Scrub reads the entries of each batch in runs.
Before this change both read each entry on its own, through whole blocks
(replay: one read of the header and payload; scrub: two, header then
payload):

| keys | replay ms | replay bytes read | replay read calls | scrub calls | scrub ms | scrub bytes read | scrub read calls |
|---|---|---|---|---|---|---|---|
| 10000 | 282 | 39.1 MiB | 10000 | 2 | 595 | 78.8 MiB | 20026 |
| 100000 | 3084 | 390.6 MiB | 100000 | 17 | 5801 | 787.8 MiB | 200202 |
| 1000000 | 29733 | 3906.3 MiB | 1000000 | 163 | 59707 | 7877.4 MiB | 2001962 |

With extents, a replay reads the hint records of each old stretch before its
entries, each stretch once also when many writers interleave. On another
machine, one run before and one after:

| keys | ms before | ms after | bytes before | bytes after | calls before | calls after |
|---|---|---|---|---|---|---|
| 10000 | 5 | 26 | 1.4 MiB | 2.6 MiB | 2 | 42 |
| 100000 | 70 | 148 | 13.8 MiB | 26.0 MiB | 14 | 405 |
| 1000000 | 640 | 1836 | 137.9 MiB | 259.9 MiB | 140 | 4047 |

A replay of a million keys read 3.9 GiB in a million calls (30 s); it then
reads 138 MiB in 140 calls (0.49 s; 122 MiB in 123 calls in format 7, with
64-byte hint records). The bytes read are now close to the
bytes on disk.

## Stretches

The same journal with one place for each key (`JournalConfig::exact_index`)
and with stretches of 32, 64 and 128 KiB (`JournalConfig::stretch`), opened
again. Then 1,000 calls of each kind, one at a time: the read of one old
record, a commit that writes one old key again (it cuts an extent), and a
commit that raises the floor by one batch. One run, all rows on one machine
(4 CPUs, ext4). The page cache is empty after the open and fills with the
calls.

1000000 records of 64 B, 1024 per commit:

| index | heap held | bytes per key | open ms | old read p50 µs | p99 µs | read calls | bytes read |
|---|---|---|---|---|---|---|---|
| one place for each key | 214.7 MiB | 225.1 | 740 | 122 | 584 | 1.0 | 4.1 KiB |
| 32.0 KiB | 482.6 KiB | 0.5 | 829 | 524 | 1473 | 2.0 | 36.1 KiB |
| 64.0 KiB | 254.2 KiB | 0.3 | 812 | 698 | 1708 | 2.0 | 64.1 KiB |
| 128.0 KiB | 132.7 KiB | 0.1 | 847 | 995 | 1980 | 2.0 | 120.1 KiB |

| index | cut p50 µs | p99 µs | read calls | bytes read | floor p50 µs | p99 µs | read calls | bytes read |
|---|---|---|---|---|---|---|---|---|
| one place for each key | 466 | 2791 | 0.0 | 0.0 KiB | 1232 | 3663 | 2.0 | 16.0 KiB |
| 32.0 KiB | 754 | 2937 | 1.0 | 32.0 KiB | 409 | 2697 | 2.0 | 16.0 KiB |
| 64.0 KiB | 1328 | 3815 | 1.0 | 60.0 KiB | 1453 | 3941 | 2.9 | 71.9 KiB |
| 128.0 KiB | 1625 | 4243 | 1.0 | 116.0 KiB | 2087 | 5039 | 3.0 | 128.0 KiB |

20000 records of 100 B, 1 per commit:

| index | heap held | bytes per key | open ms | old read p50 µs | p99 µs | read calls | bytes read |
|---|---|---|---|---|---|---|---|
| one place for each key | 4.4 MiB | 230.1 | 131 | 103 | 582 | 1.0 | 4.0 KiB |
| 32.0 KiB | 295.8 KiB | 15.1 | 128 | 270 | 1216 | 2.0 | 36.0 KiB |
| 64.0 KiB | 149.9 KiB | 7.7 | 135 | 243 | 1266 | 2.0 | 68.0 KiB |
| 128.0 KiB | 76.6 KiB | 3.9 | 147 | 364 | 1433 | 2.0 | 132.0 KiB |

| index | cut p50 µs | p99 µs | read calls | bytes read | floor p50 µs | p99 µs | read calls | bytes read |
|---|---|---|---|---|---|---|---|---|
| one place for each key | 335 | 2523 | 0.0 | 0.0 KiB | 679 | 2889 | 2.0 | 16.0 KiB |
| 32.0 KiB | 429 | 2871 | 1.0 | 32.0 KiB | 419 | 2133 | 2.1 | 20.0 KiB |
| 64.0 KiB | 428 | 2895 | 1.0 | 64.0 KiB | 557 | 3389 | 2.1 | 20.0 KiB |
| 128.0 KiB | 598 | 2867 | 1.0 | 128.0 KiB | 525 | 2629 | 2.0 | 20.1 KiB |

What the numbers say:

- **Memory follows the disk, not the keys.** A stretch twice as large halves
  the heap. In the first journal a stretch of 32 KiB holds 256 keys, in the
  second one 8, because a commit of one small record takes a block.
- **An old read is two reads**: the hint records of its stretch, then the
  entry. The first one grows with the stretch.
- **A commit that cuts an extent reads its hint records once**, before it
  writes.
- **A floor over whole extents reads nothing more than the exact index.** The
  two reads of 16 KiB in every row read back the two copies of the metainfo. With 64
  and 128 KiB, the stretches of the first journal do not end where its batches
  end, so most of its floors cut an extent. In the second journal each floor
  moves by one key, so with every size most floors cut an extent too: the
  first cut of a stretch reads its hint records, and the next ones find them
  in memory. That one read, spread over the floors of a stretch, is the 4 KiB
  above the 16.
- **The open takes 10 to 14 % longer** with stretches in the first journal
  (one run). It reads every hint record with every index, so a larger stretch
  does not make it shorter.

The times of the commits move by a factor of two between runs on this disk, so
compare their read calls and bytes. The default stays 32 KiB: 64 KiB saves 0.2
bytes for each key of a packed journal, and an old read takes about a third
longer.

## Against bitcask

Read in `basho/bitcask` at `d84c8d9`: `src/bitcask_fileops.erl`
(`write/4`, `hintfile_entry/5`, `create_file/3`), `include/bitcask.hrl`,
`src/bitcask.app.src`, `c_src/bitcask_nifs.c`. The bitcask figures below
come from the source, not from a run.

| | bitcask | moonpool-journal |
|---|---|---|
| file growth | appends: each synced write moves the file's size too | the active files grow ahead by steps of zeros, written durable; a batch lands in them and syncs only its blocks; a write of more than a quarter of a step appends |
| syncs per write | `sync_strategy` `none` (the default): no sync, the OS writes back. `o_sync`: the data file and the hint file are both opened `O_SYNC`, so each `put` is two synchronous writes. `{seconds, N}`: a timer syncs | two durable writes per **batch**, always; a batch of any size is whole or absent after a crash |
| bytes per entry | 14-byte header (CRC, timestamp, key size, value size) + key + value, appended with no padding | 72-byte header (with the caller's stamp) + key + payload, 8-byte aligned; each batch padded to a 4 KiB block in both files |
| hint record | 18 bytes + key (timestamp, key size, total size, tombstone bit, offset); one CRC over the whole hint file | 128 bytes with its own CRC, the whole identity and the stamp, and the key inline up to 56 bytes (a longer key goes to the batch's key area, with its own CRC): one damaged hint names one entry |
| keydir per key | a `malloc` of the 32-byte `bitcask_keydir_entry` (file id, total size, offset, epoch, timestamp, key size) + the key, and a pointer slot in a khash table. For an 8-byte key, about 60 to 70 bytes (estimated from the structs and glibc's rounding) | about 0.5 bytes for positions written in order, 63 in random order (measured): one extent for each run of keys in a stretch. A 16-byte key costs 270: byte keys have no runs |
| merge trigger | `needs_merge/2`: fragmentation ≥ 60% or dead bytes > 512 MiB trigger; files with ≥ 40% fragmentation, > 128 MiB dead or < 10 MiB join the merge | `needs_merge()`: dead bytes and padding ≥ 60% of the bytes that the batches take, and at least `merge_from` (8 MiB) of them; the caller then calls `merge(budget)`, whose input is always the oldest pairs |
| merge output | new data and hint files written beside the writer, then the old files deleted | the copies are one batch in the active pair, whole or absent; old pairs go once the metainfo that lets them go is durable |
| open | reads each hint file (falls back to the data file without one) | syncs and drops the cache of each file, reads each hint record, and every entry of the last batch, in runs |
| merge, live or dead | `out_of_date/8` asks the keydir of each entry the fold meets: same timestamp, file id and offset | the merge asks the keydir of each hint record: same pair and same hint record; a walk that misses a live key names it, `DoubleFault`: both its copies are lost |
| fold, merge input | `fold_file_loop/8` reads the whole data file in chunks of 64 KiB, doubled while one entry does not fit, up to 128 MiB, dead entries too | the merge walks the input pair's hint records from a cursor kept between calls (one block, doubled per read up to 1 MiB) and asks the keydir of each; it reads only the live entries, in runs of up to 1 MiB, with gaps of one block or less read through; an entry larger than a run is read alone |
| one `get` | one `pread` of the entry's total size, from the keydir | the same for a key of the last stretch, or of the last few stretches read; else first a read of the hint records of its stretch |

What the numbers say against bitcask:

- **Commits.** With `o_sync`, bitcask pays two synchronous writes per
  `put`; this journal pays two per batch, so it matches bitcask for single
  records and wins as soon as the caller batches. With `none`, bitcask
  pays nothing and may lose acknowledged writes at a power loss, which a
  consensus log cannot accept.
- **Small records.** Bitcask packs records with no padding; this journal
  pads each batch to a block in both files so that a commit never rewrites
  a sector that holds acknowledged data. For one small record per commit
  that is 64 times the payload; for batches it falls to 1 to 2.
- **Memory.** For positions written in order, the journal holds far less than
  bitcask, and about the same in random order. A byte key costs about three
  to four times bitcask's, because its entry keeps the full identity, the
  stamp and the offset of the hint record.

## For the next review

Measured here, not changed yet:

1. **A byte key costs 270 bytes or more.** The identity lives in the hint
   record and the entry header too.
2. **Small commits write 16 KiB.** Padding is the price of never rewriting
   an acknowledged sector, and the zeros written ahead double it. A caller
   that commits one small record at a time should batch.

# moonpool-journal: the numbers of the bitcask store

What the bitcask store (format 7) costs on a real disk: syncs and bytes per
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
- **Small commits pay for whole blocks.** Every batch starts on a fresh
  4 KiB block in both files, so one 128-byte record writes 8 KiB (write
  amplification 64). Batching removes it: 64 records of 128 B write 16 KiB
  (2.0), 64 records of 4 KiB write 1.0 times their payload.
- **Commit latency** on this disk is about 0.33 to 0.8 ms at p50 and 0.7
  to 2.4 ms at p99. A roll to a new pair costs up to 67 ms (new files and a
  directory sync).
- **A merge writes about 1.1 bytes per payload byte it copies**, from 10%
  to 90% live: the entry headers, the hint records and the padding of each
  batch to a block. It frees what is dead (36.6 MiB down to 5.1 MiB at 10%
  live).
- **An open costs about 0.4 µs per key at 1 million keys** (401 ms). It
  reads every 64-byte hint record and every entry of the last batch.
- **The keydir holds 181 bytes per key**, flat from 10,000 to 1,000,000
  keys.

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
| date | 2026-12-11, moonpool `main` at `d977421` plus this example |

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
| 1 × 128 B | 2.0 | 0.0 | 0.0 | 8192.0 | 64.0 | 374 | 1109 | 4275 |
| 1 × 4 KiB | 2.0 | 0.0 | 0.0 | 12288.0 | 3.0 | 333 | 701 | 2289 |
| 64 × 128 B | 2.0 | 0.0 | 0.0 | 16384.0 | 2.0 | 442 | 1179 | 3527 |
| 64 × 4 KiB | 2.0 | 0.0 | 0.0 | 270364.7 | 1.0 | 808 | 2365 | 7523 |
| 1 × 4 KiB + metainfo | 4.0 | 0.0 | 0.0 | 20480.0 | 5.0 | 468 | 1019 | 2943 |
| 1 × 4 KiB, roll every 64 KiB | 2.2 | 0.0 | 0.1 | 13307.9 | 3.2 | 335 | 1300 | 67199 |

Where the bytes go, for one 4 KiB record: the entry is a 64-byte header and
the payload, padded to two blocks (8 KiB); its hint record is 64 bytes,
padded to one block (4 KiB). A metainfo update writes one block per copy.
A roll writes the new pair's headers (one block per file) and syncs the
directory; at a 64 KiB file size, about one commit in eight rolls (the
1,020 extra bytes per commit over the 1 × 4 KiB row, at 8 KiB per roll).

## Merge

32,768 records of 1 KiB, 64 per commit, files rolling at 2 MiB (16 sealed
pairs). Then the dead positions are cleared (one tombstone per run of dead
positions), and `merge` is called with a budget of one file until every pair
that was sealed before the merge is gone. Write amplification is every byte
the merge wrote (entries, hint records, metainfo) over the payload bytes
it copied. Live keys that are already in the active pair are not copied.

| live | pairs merged | calls | payload copied | bytes written | write amplification | syncs | disk before | disk after | time ms |
|---|---|---|---|---|---|---|---|---|---|
| 10% | 16 | 2 | 3.1 MiB | 3.5 MiB | 1.1 | 11 | 36.6 MiB | 5.1 MiB | 153 |
| 50% | 16 | 9 | 16.9 MiB | 19.3 MiB | 1.1 | 60 | 36.6 MiB | 20.8 MiB | 728 |
| 90% | 16 | 15 | 28.2 MiB | 32.1 MiB | 1.1 | 102 | 36.6 MiB | 33.6 MiB | 1164 |

Each call commits one batch of copies (two durable writes) and the metainfo
that lets the merged pairs go (two more); deleting files and rolling onto
new pairs add directory syncs, about 6 syncs per call in all. The time is the I/O: the merge reads each live entry once,
in file order, and checks its CRCs before it copies it.

## Open

A journal of N records of 64 B, 1,024 per commit, default files (64 MiB),
closed and opened again.

| keys | data + hint files | pairs | open ms | µs per 1,000 keys | bytes read |
|---|---|---|---|---|---|
| 10000 | 1.9 MiB | 2 | 52 | 5271.8 | 6.8 MiB |
| 100000 | 18.4 MiB | 2 | 86 | 860.1 | 11.4 MiB |
| 1000000 | 183.2 MiB | 3 | 401 | 401.4 | 65.6 MiB |

The open syncs each file and drops its cached pages first, so it reads the
device, not the page cache. Then it reads every hint record (64 bytes per
key: 61 MiB at a million keys) and every entry of the last batch. **The last
batch costs more than its size:** each of its entries is read on its own,
header then payload, each through a whole 4 KiB block, so about 8 KiB per
entry. A full last batch of 1,024 records of 64 B reads 8 MiB for 128 KiB of
entries. The runs above end on partial batches (784, 672 and 576 records:
6.1, 5.3 and 4.5 MiB). Reading the last batch's data range in one read
would remove it; it is listed for the next review below.

## Keydir memory

The live heap bytes of the process after the open, minus before it, with
the journal held: the keydir and the table of pairs.

| keys | heap held by the open journal | bytes per key |
|---|---|---|
| 10000 | 1.7 MiB | 181.2 |
| 100000 | 17.3 MiB | 181.0 |
| 1000000 | 172.6 MiB | 181.0 |

The keydir is a `BTreeMap<u64, Located>`. A `Located` holds the pair number,
the whole identity of the write (kind, index and count in its batch, length,
batch, position and the caller's 24-byte `Id`), the entry's offset, its CRC
and the offset of its hint record. With the B-tree's node overhead, that is
181 bytes per key.

## Against bitcask

Read in `basho/bitcask` at `d84c8d9`: `src/bitcask_fileops.erl`
(`write/4`, `hintfile_entry/5`, `create_file/3`), `include/bitcask.hrl`,
`src/bitcask.app.src`, `c_src/bitcask_nifs.c`. The bitcask figures below
come from the source, not from a run.

| | bitcask | moonpool-journal |
|---|---|---|
| syncs per write | `sync_strategy` `none` (the default): no sync, the OS writes back. `o_sync`: the data file and the hint file are both opened `O_SYNC`, so each `put` is two synchronous writes. `{seconds, N}`: a timer syncs | two durable writes per **batch**, always; a batch of any size is whole or absent after a crash |
| bytes per entry | 14-byte header (CRC, timestamp, key size, value size) + key + value, appended with no padding | 64-byte header + payload, 8-byte aligned; each batch padded to a 4 KiB block in both files |
| hint record | 18 bytes + key (timestamp, key size, total size, tombstone bit, offset); one CRC over the whole hint file | 64 bytes with its own CRC and the whole identity: one damaged hint names one entry |
| keydir per key | a `malloc` of the 32-byte `bitcask_keydir_entry` (file id, total size, offset, epoch, timestamp, key size) + the key, and a pointer slot in a khash table. For an 8-byte key, about 60 to 70 bytes (estimated from the structs and glibc's rounding) | 181 bytes (measured): the identity of each write stays in memory |
| merge trigger | `needs_merge/2`: fragmentation ≥ 60% or dead bytes > 512 MiB trigger; files with ≥ 40% fragmentation, > 128 MiB dead or < 10 MiB join the merge | none: the caller calls `merge(budget)` |
| merge output | new data and hint files written beside the writer, then the old files deleted | the copies are one batch in the active pair, whole or absent; old pairs go once the metainfo that lets them go is durable |
| open | reads each hint file (falls back to the data file without one) | syncs and drops the cache of each file, reads each hint record, and every entry of the last batch |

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
- **Memory.** The keydir costs about three times bitcask's per key, because
  each entry keeps its full identity and the offset of its hint record.

## For the next review

Measured here, not changed in this PR:

1. **Open reads the last batch entry by entry**, two block-aligned reads per
   entry. One read of the batch's data range would cut 8 MiB to 128 KiB for
   a full batch of 1,024 records of 64 B. Replay reads every entry the same
   way.
2. **The keydir holds 181 bytes per key.** The `Id` (24 bytes) and the
   batch identity live in the hint record and the entry header too; a
   keydir that keeps only the pair, the offset, the length and the CRC
   would be closer to bitcask's size, at the price of a read of the hint
   when the identity is needed (a damaged read, a merge).
3. **Small commits write 8 KiB.** Padding is the price of never rewriting
   an acknowledged sector. A caller that commits one small record at a
   time should batch.

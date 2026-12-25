# moonpool-journal on Tokio and compio

The same `moonpool-journal` code (the bitcask store, format 7) on two
storage backends, on a real filesystem:

- **Tokio**: `TokioStorageProvider` on a multi-thread runtime. Every file
  operation is a blocking syscall on Tokio's blocking pool, so each one hands
  off between threads. A durable write is a single `pwritev2(RWF_DSYNC)`.
- **compio**: `CompioStorageProvider` on one compio runtime, which is one
  thread. File operations are submitted to `io_uring`. A durable write is a
  write followed by an `fdatasync`. The write of a direct file is
  the call of the Tokio backend, on a blocking thread, so that it holds a
  killed process until it ends. The `compio direct` rows below are older than
  that. On 2026-12-25, on another host, it gave 4 % more appends/s with one
  writer and 20 % more with 16 (4 KiB records, two runs of 4 s).

Both runs use the same journal configuration and the same payloads.
Neither backend was tuned. Every commit is two durable writes (the entries,
then their hint records). For what one commit, merge or open costs in syncs
and bytes, see [journal-numbers.md](journal-numbers.md).

## Reproduce

```text
cargo run --release -p moonpool-journal --features compio-providers \
    --example backends -- --duration 5
```

The example is `crates/moonpool-journal/examples/backends.rs`. It prints the
environment table and the result tables below as Markdown.

- `--backends`, `--workloads`, `--sizes` and `--writers` each narrow the
  matrix.
- `--path` must be on the disk under test. The default is under `target/`.
- The process drops the page cache before each recovery run when it is
  allowed to write `/proc/sys/vm/drop_caches`. Otherwise the recovery table
  says it ran warm.

## Environment

| | |
|---|---|
| kernel | 6.18.44 (a Firecracker guest) |
| CPU | Intel Xeon @ 2.10GHz, 4 vCPUs |
| filesystem | ext4, the guest's root filesystem |
| device | `/dev/vda`, virtio-blk (vendor `0x1af4`). The guest reports it as rotational, which says nothing about the host's device. |
| compio driver | `IoUring`, not the polling fallback |
| direct I/O | available. `DirectIo::Required` opened every file. |
| date | 2026-12-11, moonpool `main` at `d977421`, one run of 5 s per cell |

**This is a cloud sandbox VM, not a database host.** A sync here takes a few
hundred microseconds, so the host very likely absorbs flushes in a
write-back cache (inferred, not checked). On a real NVMe device the sync is
a different part of each commit, and the backends' difference changes in
proportion.

## Sequential durable appends (one writer, one record per commit)

| backend | I/O | record | appends/s | MiB/s | p50 µs | p99 µs | p99.9 µs |
|---|---|---:|---:|---:|---:|---:|---:|
| compio | buffered | 128 B | 2124 | 0.2 | 426 | 1062 | 3057 |
| tokio | buffered | 128 B | 2268 | 0.2 | 362 | 1237 | 6271 |
| tokio | direct | 128 B | 2985 | 0.3 | 294 | 958 | 2563 |
| compio | direct | 128 B | 2654 | 0.3 | 356 | 761 | 2034 |
| compio | buffered | 4 KiB | 2112 | 8.2 | 411 | 1179 | 2999 |
| tokio | buffered | 4 KiB | 2328 | 9.0 | 365 | 1287 | 3093 |
| tokio | direct | 4 KiB | 2869 | 11.2 | 296 | 1031 | 3547 |
| compio | direct | 4 KiB | 2619 | 10.2 | 360 | 876 | 2535 |
| compio | buffered | 64 KiB | 2112 | 132.0 | 409 | 1250 | 3315 |
| tokio | buffered | 64 KiB | 1882 | 117.6 | 418 | 1477 | 10983 |
| tokio | direct | 64 KiB | 2623 | 163.9 | 320 | 1022 | 2811 |
| compio | direct | 64 KiB | 2416 | 151.0 | 378 | 895 | 2483 |

## Concurrent writers (4 KiB records)

N journals commit at once. `commit` takes `&mut self`, so N journals means
N appends in flight. On Tokio the runtime has min(N, cores) workers; on
compio all N run on its one thread.

| backend | I/O | writers | appends/s | MiB/s | p50 µs | p99 µs | p99.9 µs |
|---|---|---:|---:|---:|---:|---:|---:|
| compio | buffered | 4 | 4330 | 16.9 | 844 | 2345 | 5719 |
| tokio | buffered | 4 | 6988 | 27.2 | 538 | 1144 | 2805 |
| tokio | direct | 4 | 7496 | 29.2 | 494 | 1161 | 2775 |
| compio | direct | 4 | 6466 | 25.2 | 548 | 1507 | 7111 |
| compio | buffered | 16 | 4685 | 18.3 | 3257 | 6383 | 31759 |
| tokio | buffered | 16 | 12553 | 49.0 | 1155 | 3197 | 4903 |
| tokio | direct | 16 | 11921 | 46.5 | 1161 | 3561 | 29567 |
| compio | direct | 16 | 6610 | 25.8 | 2231 | 5459 | 15519 |

## Recovery (256 MiB of 4 KiB records, cold page cache)

Each run builds a fresh journal with Tokio, writes back every dirty page
(`sync`), drops the page cache, then times `Journal::open` (which reads
every hint record and the last batch's entries) and a full `replay(..)`
(which reads and checks every entry). Each cell is the median of 3 runs,
then the slowest run.

| backend | I/O | entries | open ms | replay ms | replay MiB/s |
|---|---|---:|---:|---:|---:|
| tokio | buffered | 65536 | 34 / 39 | 3025 / 3933 | 84.6 |
| compio | buffered | 65536 | 27 / 30 | 511 / 669 | 500.6 |
| compio | direct | 65536 | 32 / 33 | 3203 / 3604 | 79.9 |
| tokio | direct | 65536 | 36 / 39 | 6075 / 6795 | 42.1 |

## What the run says

This is about the run of 2026-12-11, so about the old `compio direct`.

- **One writer: the two backends are within about 15%.** Direct I/O is
  faster than buffered on both, by 10 to 40%. Tokio direct has the lowest
  median (about 300 µs); compio direct has the lowest tails.
- **Many writers: Tokio wins.** At 16 journals Tokio commits 1.8 to 2.7
  times as many appends/s. The comparison is fair to the defaults, not to a
  thread-per-core design: Tokio spreads the work over 4 workers and its
  blocking pool, while compio runs all 16 journals on one thread.
- **Open is cheap on both** (27 to 39 ms for 65,536 entries): it reads
  64-byte hint records, not the entries.
- **Replay is where the backends part.** A replay reads each entry on its
  own, header then payload, through whole blocks. compio buffered keeps
  those reads in flight on the ring (500 MiB/s); Tokio pays a blocking-pool
  handoff per read (85 MiB/s buffered, 42 MiB/s direct). With direct I/O
  every small read goes to the device, which is the slowest case for both.

## Easy wins

These were not applied, so the tables stay untuned.

- **Replay reads.** A replay, and an open's read of the last batch, read
  each entry with two block-aligned reads. Reading a run of entries in one
  read would help every backend, and Tokio most (see
  [journal-numbers.md](journal-numbers.md), "For the next review").
- **compio durable write in one submission.**
  `CompioStorageFile::write_at_durable_aligned` is a write and then an
  `fdatasync`: two ring round trips. A write with `RWF_DSYNC` in the SQE, or
  a linked write and fsync, would remove two round trips from every commit
  (one per durable write). This is for a buffered file. The durable write of a
  direct file is already one call, and it must stay off the ring.
- **compio on more than one core.** Run one runtime per core and pin each
  journal to one of them. This is the deployment compio is built for, and
  the concurrent workload does not use it.

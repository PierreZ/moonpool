# A Crash-Aware Journal

<!-- toc -->

`moonpool-journal` is a write-ahead journal built on nothing but the provider
traits and [`BlockFile`](../part2-foundations/07-provider-traits.md). It
implements CLSTORE, the local storage layer of *Protocol-Aware Recovery for
Consensus-Based Storage* (Alagappan et al., FAST '18), with the file layout
of [bitcask](https://github.com/basho/bitcask). It is a real crate:
production hands it `TokioStorageProvider`, tests hand it the simulator's
disk, and the code is the same. It is also the worked example of testing a
storage engine under `Chaos::Storage`.

## The Problem It Solves

A log that finds a bad checksum usually truncates there. For a write that a
crash cut at the tail that is correct: the entry was never acknowledged. For
an entry that was acknowledged and later rotted, truncation silently throws
away committed data. In a replicated system, the node that truncated can
then win an election and erase that data cluster-wide. The two cases look
identical if all the log has is the entry.

CLSTORE does three things about it. It **detects** damage (checksums, and a
medium error read as damaged bytes). It **disentangles** a crash from
corruption: every entry has a persist record stored apart from it, and a
damaged entry whose record survived was written, so it is corruption, not a
torn write. And it **identifies** what was damaged: the record carries the
entry's identity, so a replication layer knows what to fetch from a peer.

## Keys, Stamps and Ids

The journal knows no protocol. An entry is a **key**, a **stamp** and an
opaque 24-byte `Id`, all three chosen by the caller. The key is a `u64`
**position** (`Journal<P>`, the default) or bytes (`Journal<P, Vec<u8>>`,
up to `MAX_KEY`, 4 KiB): a log or a key-value store. A Paxos acceptor puts
its slot in the position and its ballot in the id. A Raft log puts its
index and term. Keys are written in any order, with gaps, and overwritten:

```rust,ignore
use moonpool_journal::{Batch, Journal, JournalConfig, JournalId};

let mut journal = Journal::<_>::create(provider, "wal", JournalId(0xACCE), JournalConfig::default(), b"promise=0").await?;
let mut batch = Batch::new();
batch
    .put(7, now(), ballot_id(3), "set x=7")    // a new slot
    .put(4, now(), ballot_id(2), "set w=4")    // a lagging acceptor catching up
    .put(9, now(), ballot_id(5), "set y=10")   // a re-accept at a higher ballot
    .set_meta("promise=5");                    // the node-unique state
journal.commit(batch).await?;
```

The **stamp** is a `u64` the caller gives with every put and every clear,
as bitcask keeps a timestamp with each entry: a time, a logical clock, an
FDB-style versionstamp. It has no default. The journal stores it twice (in
the hint record and in the entry), returns it in `Entry`,
`State::Corrupt` and `ReadError::Damaged`, keeps it through a merge, and
never makes one up or compares two. `Journal::state` answers without a read,
so for an entry believed intact (`State::Live`) it says no more than that:
read the entry for its identity, its stamp and its payload.

Keys compare as their bytes on disk, as in bitcask: shorter first when one
is a prefix of the other. A `u64` key is its 8 bytes big-endian, so byte
order is numeric order, and in memory it stays a `u64`: a journal of
positions pays nothing for keys it does not use. The `Key` trait is sealed
to these two types, because the keydir orders keys in memory and the
journal reads ranges and the floor from disk, and the two orders must
agree. A journal opened as the other key type is refused
(`OpenError::WrongKeyType`).

```rust,ignore
let mut kv = Journal::<_, Vec<u8>>::create(provider, "kv", JournalId(9), config, b"").await?;
let mut batch = Batch::new();
batch.put(b"user/42".to_vec(), versionstamp, id, profile);
batch.clear(b"session/".to_vec()..b"session0".to_vec(), versionstamp); // a prefix
kv.commit(batch).await?;
let part = kv.replay(b"user/".to_vec()..b"user0".to_vec(), 1 << 20).await?;
for (key, read) in part.entries { /* .. */ }
// `part.next`: the key where the limit of 1 MiB stopped it, or `None`.
```

`Batch::clear(range, stamp)` removes keys (a Raft suffix truncation). It
takes any range, with included, excluded and unbounded bounds: `5..` and
`5..=u64::MAX` reach the last position. One clear is one tombstone,
whatever the range holds. `Batch::truncate_prefix(floor)` drops every key
below a floor. A key longer than `JournalConfig::max_key_len` is refused
before anything is written (`CommitError::KeyTooLarge`).
`Batch::set_meta` replaces the metainfo (at most `META_MAX` bytes, just under
4 KiB). A batch holds at most `MAX_BATCH_RECORDS` writes, and after a crash
it is **whole or absent**.

## Layout: Bitcask's Files

Bitcask writes each value once, to the end of a data file, and keeps in
memory a **keydir** from each key to where its latest value lives. (The
journal keeps less than one entry per key: see the end of this section.) Next to
each data file, a hint file holds one small record per value, so a restart
rebuilds the keydir without reading the values. The journal takes that shape
and makes the hint record CLSTORE's persist record:

```text
wal/meta                       metainfo copy A (blocks 0-1) and copy B (blocks 16-17)
wal/00000000000000000003.data  entries: a 72-byte header, the key, then the payload
wal/00000000000000000003.hint  one 128-byte hint record per entry, then the batch's key area
wal/reserve                    32 KiB of zeros, given back when the disk is full
```

A **hint record** holds the entry's kind, the key's length and CRC, the
caller's stamp, the `Id`, the batch, its index and the batch's count, the
payload's length, the entry's offset and CRC, the key itself when it is at
most `INLINE_KEY` (56) bytes, and a CRC of its own. A `u64` key is always
inline. A longer key goes to the batch's **key area**, which follows the
batch's hint records, in write order; bitcask writes the key into each hint
whatever its length. The **entry header** repeats that identity with its
own CRC, apart from the payload's, plus the journal's **sequence stamp**:
the metainfo `seq` it was written under. The key follows the header. So an
entry and its hint each name the entry alone, key included, and one of them
is enough: a key area that rots is rebuilt from the entries, and a long
key lost in both copies is a double fault. A **tombstone** is a hint record
and an entry whose key bytes are the range's start and its end, with a flag
per bound.

As in bitcask, each open starts a new pair of files (unless no batch ever
went into the last one), and a pair **rolls** to the next once its data file passes `JournalConfig::max_file_size` (64 MiB by
default; `JournalConfig::small()` rolls at 64 KiB for tests). Block 0 of both
files holds a copy of the pair's **header**. Besides the pair's number, it
**fences** the pair before it: the last batch of that pair and where its two
files end. A sealed pair therefore ends where the next header says, and a
pair missing from the middle is found. Every batch starts on a fresh 4 KiB
block in both files, so a commit never writes a sector that holds
acknowledged data. Every CRC is seeded with the journal's id.

The keydir of bitcask grows with each key. This one grows with each **run**
of keys. The data file is cut in **stretches** of about
`JournalConfig::stretch` bytes. The entries of the last stretch have one
place each in memory. When it closes, each run of live keys that follow one
another becomes one **extent**: the first key, the stretch, the count and
the bytes. A log written in order takes one extent for a stretch, whatever
the number of entries in it. A read of an old position finds its extent,
reads the hint records of the stretch, takes the place of the entry from
them, and reads the entry; the last few stretches read stay in memory. An
overwrite or a `clear` cuts an extent, so a commit may read hint records
too, always before it writes. Byte keys have no runs, so each keeps its place
in memory. `JournalConfig::exact_index` does the same for positions, for a
store that wants no such read.

The hint record on disk is then the only copy of an old entry's identity
beside the entry. A running journal that finds both damaged answers
`DoubleFault` with the key, from a read or a commit, as an open does: it
never says that the key is empty.

One failed checksum is not a verdict yet. A device can serve one read wrong
(from another place, or damaged on the way) while the disk is whole, so a
copy that does not check out is read once more, and only a second failure
counts as damage.

Floor raises and merges give the space back: once no live key points
into the oldest pairs, a commit that writes the metainfo deletes them, and
syncs the directory: no crash brings a deleted pair back, nor the damage that
a merge removed with it. A
pair goes only after every older pair, which is bitcask's rule for
tombstones: a tombstone may go only once no older file can hold what it
cleared.

## Committing: Two Durable Writes

```text
write(entries) durable        one pwritev2(RWF_DSYNC) on Linux
write(hint records) durable
[metainfo copy A durable; copy B durable;   if the batch sets it or raises the floor
 both read back from the device]
```

A hint record is written only once every entry of its batch is durable, so
**one intact hint proves its whole batch**. The metainfo is written after the
batch, so a crash can leave a batch durable without its metainfo, never the
metainfo without its batch: the caller may put in the metainfo anything that
is true only once the batch is on disk. The metainfo also records the
**high-water mark**, the last batch it proves durable.

**Both metainfo copies are read back** before the commit answers, and one that
does not hold the new value is written again. One misdirected write breaks both
copies at once: the write of copy B that lands on copy A damages the new value
there and leaves the old one, valid, in copy B. Without the read, the next open
takes the old value (a promise the caller already gave away) and sees nothing
wrong. Two files would not prevent that, because a device can put a write
anywhere. A crash before the read is over can lose only a value that nobody was
told is durable. The creation, an open that finds one bad copy and the scrub
check both in the same way. A device that does not keep both copies, however
often they are written, fails the commit or the open with an I/O error: with
one good copy left, the next fault would take the value. The meta file is open for direct I/O where the file
system has it, so the read comes from the device and not from the page cache.
Where it has none (tmpfs, or a system that is not Linux) the check may read the
cache, and the cache inside a drive is out of reach everywhere. The two reads
cost about 0.2 ms on a cloud disk, for a commit that writes the metainfo only.

A failed commit poisons the journal. `CommitError::Io` says through
`Durable` whether the batch may be on disk anyway, and the caller reopens. A
commit future dropped before it returns (a timeout, a losing `select!`
branch) is a failed commit too.

The active pair's two files **grow ahead** of the batches, by
`JournalConfig::grow_step` (256 KiB by default, 16 KiB in `small()`): zeros,
written durable, before a batch lands in them. Bitcask appends, so each of
its synced writes also moves the file's size, and the file system syncs the
inode and the block allocation with the data (a journal commit on ext4 and
xfs). A batch here lands in space the file already holds, so its durable
write syncs its own blocks alone (on a copy-on-write file system such as
btrfs or zfs it gains nothing, and costs the zeros). The zeros past the last batch read as
nothing at open: no hint record or entry header decodes from them. The step
doubles from an eighth of `grow_step` up to all of it, stops at `max_file_size` (a batch that crosses it appends),
and a roll or an open trims the zeros no batch reached. The cut is synced, and
each open repeats it on a sealed pair that is still longer than its fence, so a
crash before that sync keeps the dropped bytes only until the next open. A write of more than
a quarter of a step appends instead, as bitcask does: zeros under it would
cost about as much as the sync they save. Hint records never append: their
blocks are on the disk before any entry is. On the
cloud disk of the bench this halved the latency of a small commit
([journal-numbers.md](https://github.com/PierreZ/moonpool/blob/main/docs/benchmarks/journal-numbers.md)).

A commit encodes its entries and hints in place, in block-aligned
`AlignedBuf`s, and hands them to the zero-copy `BlockFile` writes: the
kernel reads the journal's own buffer, and a direct-I/O file never copies it.

### When the Disk Is Full

A batch that does not fit answers `CommitError::NoSpace`. The journal cuts
off what it wrote of the batch, durably, so the batch is absent now and after
every later open. The journal is not poisoned. A merge answers the same when
its copies do not fit. The caller frees space, then commits again. Raising
the floor is one way, and a batch of a floor raise alone needs no room: it
overwrites a metainfo copy in place, then deletes the pairs that hold nothing
live.

For that the journal must be open, and an open starts a new file pair. The
space comes from the **reserve**, a file of 32 KiB that an open or a roll
deletes when the new pair does not fit. One rule makes this enough: a pair
takes a batch only while the reserve is there. So an open that finds no
reserve finds a last pair with no batch in it, and goes on with that pair.
A damaged header copy anywhere does not change this: its twin serves, and the
open writes every damaged copy again, except on a full disk. A pair with no
batch in it gets both copies again; when the disk is full, its first batch
writes the missing one first (a scrub that the full disk stops there counts
it in `Scrub::headers_unrepaired`).
An open may also have to write back the hints of a batch that a crash cut
after its entries. Those hints need no room either, because a commit puts
their blocks on the disk before the entries.

A process that shares the disk can still take the reserve's space in the
moment between its deletion and the new pair. No journal can prevent that:
the open then fails with an I/O error and works once there is room.

### Hints Inside a Commit

A commit names its moments with `moonpool_buggify::hint!`: "journal: entries
durable, hints not written", "journal: batch durable, metainfo stale" and
"journal: new file pair written, directory not synced" and "journal: files
grown, batch not written". They are no-ops in
production. In a simulation the simulator may reboot the process at one of
them, so the crash loops land on each boundary of the protocol, not only
where a random crash falls.

## Recovering

An open first syncs each file and drops its cached pages, so it reads only
what the device holds. A commit can fail because the kernel could not write
its pages back (fsyncgate). The kernel then marks those pages clean, and a
restart without a power loss would read the failed batch as written. Then
the open reads the hint files pair by pair and rebuilds the keydir. It reads
a hint file `JournalConfig::hint_window` bytes at a time (1 MiB by default,
8 KiB in `small()`), so it does not hold the whole file in memory. Only the
hint file of the last pair is read whole: a crash may have torn its last
batch, and what follows a damaged batch says whether it is the last. It reads
an entry only where its hint is damaged, and every entry of the last batch.

Where the journal reads many entries (the last batch at open, `replay`, the
input of a merge, a scrub), it reads them **in runs**: entries that sit at
most one block apart are read with one call, up to 1 MiB, and each one is
then checked in memory, with the same checks as a read of it alone. A
block the medium fails to read is zero-filled, so only the entries that
touch it are damaged. The journal finds that block by reading the run again in
halves, so one bad block in a run of 256 costs each read of it
about 16 calls more. A read can also come back wrong once over a disk that
is whole, so what does not check is read once more, with one call. The hint
records and the long keys beside them go the same way: the journal reads them
again before it takes one for damaged and goes to its entry. A `replay` reads the hint
records of all the stretches that it needs in runs too, also when every second
block holds the records of other keys. So the count of the
disk calls does not follow the count of the keys, which matters on a disk of a
hundred operations each second, because the owner of the journal waits for
each of them. Bitcask folds a file the same way, in chunks
(`fold_file_loop/8`), but reads every entry of the file; here the keydir
or the hint records say which entries to read.

A batch is **witnessed** when something other than its own damaged parts
proves it durable: an intact hint of it, a damaged hint beside an entry
header that was written, a later batch, the fence in the next pair's header,
or the high-water mark. A damaged hint is a witness because a commit writes
its hints only once its entries are durable: a crash that tears the hints
leaves every entry whole. A crash in a commit can damage only
the last batch, before anything witnesses it. So the verdicts are:

| Entry | Hint record | Verdict |
|---|---|---|
| intact | valid | live |
| intact | damaged | live; the hint is rebuilt from the entry, and written back unless its block holds the good hint of a damaged entry |
| payload damaged, header intact | valid, or the batch witnessed | `State::Corrupt`: reported with its identity, never dropped |
| damaged | damaged, batch witnessed | `OpenError::DoubleFault`: the open refuses |
| any part damaged | damaged, last batch not witnessed | torn by a crash: the batch is dropped whole |

A sealed pair that ends short of its fence, or a log that ends before the
high-water mark, is `OpenError::LostBatch`. An intact entry stamped later
than the metainfo proves that the metainfo lost an update
(`OpenError::MetaUpdateLost`). The open checks the stamps of the entries it
reads. A file or a metainfo damaged beyond its twin is `OpenError::BadFile`
or `OpenError::MetaLost`, and an intact header of another format version is
`OpenError::UnsupportedVersion`. `OpenError::is_evidence` tells these
verdicts from an I/O error.

One acknowledged batch can still be dropped: the last one, when every hint
of it reads back as zeros, an entry of it is damaged and nothing else
witnesses it. Its bytes then look exactly like a commit that a crash cut
before it wrote the hints. A caller that must not lose it sets the
metainfo in its commit, which records the batch as the high-water mark.

A caller that gives a refused journal up deletes it with
`moonpool_journal::destroy(&provider, dir)`. A crash can cut a deletion in
half, and a journal that lost only some of its files must not open: `destroy`
deletes the meta file first, makes that durable, then deletes the rest. What a
crash leaves is then the whole journal, `OpenError::MetaLost` (call `destroy`
again) or no journal. In a simulation it also says `record::give_up`, so the
copy counts as lost from the first delete on.

## Merging: The Oldest Pairs Forward

An overwrite or a tombstone leaves a dead entry behind, and a pair with one
live entry left cannot be deleted. `Journal::merge(budget)` is bitcask's
`merge`: it copies the live entries of the oldest pairs into the active pair,
about `budget` bytes per call, then deletes each pair that holds nothing live
any more.

```rust,ignore
let merge = journal.merge(1 << 20).await?;
for (key, id) in merge.damaged {
    // As for a damaged read: fetch it from a peer and write it again.
}
```

The copies are an ordinary batch, so a crash leaves all of them or none,
and the old entries stay live until the batch is durable. The pair is
deleted only after the metainfo that lets it go is durable, and that
metainfo's high-water mark covers the batch of copies: the copies are
witnessed before their originals are gone. Tombstones are never copied,
because the input is always the oldest pairs and nothing older is left for
them to hide. A damaged entry is read, reported in `Merge::damaged`, marked
`State::Corrupt`, and keeps its pair; the merge goes no further until the
caller writes the position again or clears it. `Merge::done` says that only
the active pair is left. Do not loop until it holds: live data larger than
one pair never fits in the active pair, so such a loop copies it for ever.
Loop until the pairs that were old at the start are gone from
`Journal::pairs`.

`Journal::needs_merge` says when a merge is worth its writes, as bitcask's
function of the same name does. It is true when 60 % of the bytes that the
batches take (`written_bytes`) are not those of live entries (`live_bytes`),
from `JournalConfig::merge_from` bytes on. The padding of a batch counts as
dead: a commit of one small record takes a block in each file, nearly all of
it padding, and a merge packs many such records into one batch. It is also
true when a journal with few live bytes collected many small pairs, since
each open starts one, and while it holds stale damage. Such a journal often
has most of its bytes in the active pair, so the merge closes that pair first
when it holds at least half of them. Call `merge` once after a commit when
`needs_merge` is true:

```rust,ignore
journal.commit(batch).await?;
if journal.needs_merge() {
    journal.merge(1 << 20).await?;
}
```

The journal cuts the log of each pair in **stretches** of about 32 KiB of
entries (`JournalConfig::stretch`, 4 KiB in `small()`), as Redpanda cuts a
segment, and keeps in memory where each one starts. A call goes through the
oldest pair stretch by stretch: it reads the hint records of a stretch back,
and asks the keydir of each write whether its key still points at that very
write. A cursor survives between calls. So a call costs the stretches it
passes, not the size of the keydir, and a call that has met every live key of
the pair (the keydir counts them per pair) reads no further.

A write whose hint record is damaged comes from its entry, as at an open. The
merge reads the hint records and the long keys again first, because bytes can
read wrong once and then right. When the hint record and the entry of a write
are both damaged, nothing says how long the write was, so nothing says where
the next ones are. The merge then takes the rest of the stretch in another
way. A valid hint record says where its entry is, and that is true also when a
disk wrote the record to a wrong place. The merge also searches the data file
for entry headers, and the key areas for the long keys that the records name by
their checksum. So it finds each write that still has one copy.

A write that lost both copies stops nothing when no key points at it. When a
key does, the merge has met fewer keys of the pair than the keydir counts, and
it answers `CommitError::DoubleFault` with that key: the next open would refuse
too. A live entry that is known damaged is reported by every call, until the
caller writes it again or clears it.

The copies of one call lie in key order in their batch, so keys that came out
of order are in order after a merge. The largest copy goes first: the last one
owns the padding of the batch.

A copy keeps the payload CRC of its original entry. The merge checks the
entry when it reads it; the commit computes the CRC of the bytes it is
about to write and refuses the batch when they differ from the carried
one (`CommitError::CopyChanged`), so a bit that flips in memory between
the read and the write never gets a fresh, valid checksum. Nothing of the
batch is written (a roll before it may have started a new, empty pair),
the originals stay live and the journal stays usable: the next merge goes
on from the same cursor. The carried value is the one the copy's header
holds, so a flip after that check, in the buffer the disk gets, is found
by the next read of the copy. That window is detected, not closed: the
same commit lets the original's pair go, so the copy reads as damaged and
comes back from a peer.

Where it follows bitcask (`bitcask:merge/3`, `merge_files/1`,
`merge_single_entry/6`, `out_of_date/8`, `inner_merge_write/6` at
`d84c8d9`) and where it differs:

| bitcask | here |
|---|---|
| folds each input data file in chunks, dead entries too, and copies an entry the keydir still points at (`out_of_date/8`: same file, same offset) | reads the input pair's hint records back, stretch by stretch, from a cursor kept between calls and copies an entry the keydir still points at (same pair, same offset, same identity and header CRC); reads only what it copies, in runs |
| one merge folds each input file whole | a call stops at its budget and the next one goes on from the cursor; it stops reading hints once it met every live position of the pair |
| a file whose fold fails is skipped and stays | a write comes from its entry when its hint record is damaged; a merge refuses when a live write lost both |
| writes into separate merge files beside the writer | one owner: the copies are a batch in the active pair, whole or absent |
| a copy keeps the entry's timestamp | a copy keeps the caller's stamp |
| `prefix` or `full` merge drops tombstones; `partial` forwards them | always the oldest pairs: tombstones are dropped |
| a file whose fold fails is skipped, CRC errors skipped | a damaged entry is reported and keeps its pair |
| files deleted later, once no iterator reads them | files deleted once the metainfo that lets them go is durable, then the directory synced |
| `inner_merge_write/6` calls `bitcask_fileops:write/4`, which computes a new CRC over the copy's bytes | the copy keeps its original payload CRC, and the commit refuses bytes that no longer match it |

## Scrubbing: One Fault Before the Second

An open reads the hint records and the last batch's entries, and a read
checks one entry. A fault elsewhere waits for the next open, when a second
fault on its twin may have come too: two damaged metainfo copies are
`MetaLost`, a damaged hint and its damaged entry are `DoubleFault`.
`Journal::scrub(budget)` finds the first fault while its twin still holds.
Bitcask has no scrub; each structure here has a twin, and the scrub uses it:

- each **metainfo copy** that is not the value the open holds is rewritten
  from it, one copy at a time, so even two damaged copies come back;
- each **file header copy** that is not the header the pair holds is
  rewritten, when the walk comes to the pair;
- the walk then goes batch by batch, oldest pair first, as an open does,
  and reads every hint record and every entry, live or dead. A damaged live
  entry is marked `State::Corrupt` and reported in `Scrub::damaged`, unless
  a `read` or a `replay` already found it: those answer `ReadError::Damaged`
  and mark the entry corrupt too, so a caller that reopens after a damage and
  replays it is not told again at its next scrub. A write of the key ends the
  mark; a reopen forgets it (it lives in memory). `Journal::damaged` lists
  the marked keys without a walk of all of them. A
  damaged hint record is rebuilt from its entry's header, and its 4 KiB hint
  block is rewritten when it holds no good hint of a damaged entry, so a torn
  rewrite loses nothing an open cannot rebuild (`Scrub::hints_repaired`;
  otherwise `Scrub::hints_unrepaired`). When the block is of a last batch that
  nothing else witnesses, the scrub first writes a metainfo whose high-water
  mark names the batch, so a torn rewrite cannot make an open drop it. A block of a key area is rewritten
  the same way, from the keys in the entries it holds.
- the **padding of a batch**, the rest of its last hint block, of its last
  key area block and of its last data block, and the few zeros between two
  entries that align the second to 8 bytes, is read by nothing else. When
  the padding of a hint or key area block does not read as the zeros a commit
  wrote, the scrub writes the block again (`Scrub::padding_repaired`), when
  every entry the block names is intact and the write that owns the padding
  (the batch's last one, or the last one with a long key) is a live put. It never writes a **data
  block** again: the block holds entries, an entry has no second copy on this
  node, and a power loss that tears the write would lose it. Damage in the
  padding of an entry is stale (next point), and a merge copies the entries out.
- the **zeros that the active files grow ahead**, past the last batch, are
  read by an open, which looks there for the last batch, and by nothing else.
  A pass ends with them. When they do not read as zeros, the scrub cuts both
  files at the last batch (`Scrub::grown_repaired`), as a roll does, and the
  next commit grows them again.
- damage that nothing repairs, an entry that no key points at any more,
  the padding of an entry, or hint padding that only a dead entry owns, is
  **stale**: the pair is noted (`Scrub::stale`,
  `Journal::holds_stale_damage`). The open still reads a dead entry, so one
  more fault there makes it refuse: the caller merges until
  `holds_stale_damage` is false, and the merge closes the active pair first
  when it is the one that holds it.

The meta file's blocks between its two copies hold filler and no open reads
them. The scrub checks them and writes them again only when they are damaged,
so damage there does not stay for good. The filler is not zeros, because a
write that the device lost reads as zeros. A pass over a journal that is
whole writes nothing.

Each call goes on where the last one stopped, checks at least one batch (or the
file headers of the last pair, when no batch is left), and sets `Scrub::pass_done` at the end of a pass. No call reads more because the
journal has many files. Each file is synced and its
cached pages dropped before it is read, so the scrub sees the device. A hint
record and its entry both damaged is `ScrubError::DoubleFault`: the next open
would refuse too, and the caller rebuilds from its peers. A failed rewrite
poisons the journal, as a failed commit does.

An open writes the hint region of each tail batch back whole, also when it
rebuilt nothing: a crash can tear the rest of the last hint block while the
hint records survive, and no read checks those bytes. In every other batch
it writes back the blocks with a hint record or a long key that it had to
rebuild, by the rule of the scrub: a block that holds the good hint of a
damaged entry stays as it is, because a torn write could take the last copy of
what that entry was. So a write that lost its hint, to damage or to a crash
that cut an earlier open, has two copies of its identity again after the open
(`Recovery::hints_rewritten`).

## Records: Each Key on Its Own

A journal that is one copy of a replicated log names its shard in
`JournalConfig::shard` (the name the program gives to `shard!`). Each put
is then declared with `record!` as a record of that shard, its key's
`Key::record_id` the identifier (the position itself, or a 64-bit FNV-1a
hash of a byte key: two keys with one hash count as one record, which
makes the fault engine stricter, never more lenient): its hint record, its
copy in the key area when the key is long, and its entry. The
simulator can then damage position 7 on one replica and position 8 on
another, and count each loss against its own position, where a disk with
no declaration costs the whole copy at the first fault (see
[Aimed Faults](../part3-building/33-aimed-faults.md)).

A log that folds its first positions into a snapshot and clears them puts the
snapshot with `Batch::put_for(key, stamp, id, payload, replaced)`, where
`replaced` is the range of record ids that it took the place of. The bytes on
the disk are those of a `put`. In a simulation, damage in the snapshot then
costs this copy of each of those positions, also after a merge, a scrub or an
open wrote it again.

```rust
use moonpool_journal::JournalConfig;

let config = JournalConfig {
    shard: Some("orders".to_string()),
    ..JournalConfig::default()
};
```

Three places write a record, and each declares what it writes: a commit
(after it grows the files, so the grow's zeros do not take the keys; a
merge's copies pass here), the open that writes back the rebuilt hints, and a scrub that repairs a hint block. The padding of a
batch, the rest of its last block in each file, goes to its last write
when that write is a put, and the padding of a key area to its last long
key. A rewrite of hint records declares each live
record again, hint record and entry: the simulator moves the entry's
bytes to the new declaration, so the record stays whole without a write
of its entry. A live record whose entry is damaged is declared again
too, so the simulator counts the damage that the journal reports for that
key. A dead record is never declared again: its last
declaration would hide the live copy in a later pair.
File headers, the meta file, the grow's zeros and clear records carry no
key, and damage there costs the whole copy.

Without a shard (the default) the journal declares nothing: a store whose
positions are not the same record on every replica.

`JournalConfig::claims` names more shards that the store is one whole copy
of, with no record declared, such as a member of a set and of the pool the
set is drawn from. The journal claims its meta file for each of them
(`record::claim`) at create and at open, as it does for its shard: a wipe
empties those copies until a journal is created there again, and damage
with no key in its directory costs each of them. `JournalConfig::families`
names prefixes instead (`record::claim_family`): the store counts for every
shard whose name starts with one, also a shard declared later, such as a
booking per caller.

A journal that names no shard but claims copies declares each put's entry
as a record with no shard, which counts for every shard claimed in its
directory. It also declares each twin that the open reads either copy of
as one record with no shard: the meta file's two copies (identifier
`u64::MAX - 1`) and the two copies of each file pair's header, block 0 of
the data file and of the hint file (identifier `u64::MAX - 1 - n` for pair
`n`), declared when the pair is created and when a scrub rewrites a copy.
A store that repairs nothing (`shard!(.., repairs = false)`) reads around
damage with no key in its directory, so only these records tell the simulator that damage
on both copies of a twin loses the store. Damage with no key in both files
of a pair costs the store too: past the last batch, wrong bytes in the data
file and in the hint file look like an acknowledged batch that lost both
copies, and the open refuses with a double fault. So does the damaged entry
of a position that was written again later, once its hint is damaged too.
Beside a last batch that a crash tore, damage with no key in the hint file
costs the store too, until the header of the next pair is durable: the empty
hint blocks of that batch, once damaged, look like the hints of an
acknowledged one, and the open refuses with a double fault. An open that
keeps such a batch, because one fault alone looks like an acknowledged batch,
declares its damaged entries again before it writes that header: from then on
every open keeps them, and a read of one reports it. The copy counts as lost
until the position is written again, or is cleared and a merge deletes the
file pair. A journal that
names its shard declares no header, so there the simulator does not see
this. Outside a simulation nothing is
declared and the arguments are never built.

## Testing It Under Chaos::Storage

The integration tests in `tests/journal.rs` run on `SimWorld` storage with
`StorageConfiguration::fast_local()`. One test per row of the recovery table
aims a bit flip with `Journal::layout(key)`, which returns the file and
the byte range of the key's hint record, of its copy in the key area when
it is long, and of its entry, as `Region`s (`path`, `bytes`).
`tests/byte_keys.rs` does the same for a journal of byte keys: keys of
every length the format cares about, clears with every kind of bound, a
floor between prefix keys, stamps through merge and scrub, a rotted key
area, a long key lost in both copies, and the wrong key type. A harness can also weight random storage faults
toward one structure with a `FaultFocus` spot:

```rust,ignore
let layout = journal.layout(position).await?.expect("a live position");
let focus = FaultFocus::new()
    .background(0.1)
    .spot(&layout.record.path, layout.record.bytes.clone(), 8.0)
    .spot(&layout.entry.path, layout.entry.bytes.clone(), 4.0);
```

The open refuses a record whose hint and entry header are both damaged,
live or not: a record that no position names any more (an overwritten put,
a clear, a put below the floor) stays on disk until merge deletes its pair,
and the open still reads it.

The crash loops in `tests/support/mod.rs` commit random batches, merge and
scrub with random budgets, cut the writer off mid-commit, mid-merge or
mid-scrub with `simulate_crash_for_process`, sometimes crash
inside recovery itself, rot one hint record (whose entry is intact) while the
node is down, and judge every reopen against a ledger of what was
acknowledged and what was in flight. They run under two fault models:

- **The paper's:** every unsynced sector ends up old or new, plus clean
  crashes and correlated rollbacks.
- **Moonpool's full physics:** sectors lost, latent read faults and shorn
  writes on top, with failed syncs and lost directory entries.

Both also fail writebacks and sometimes restart the process with no power
loss right after a failed commit. The oracle accepts no damage at all: no
`Corrupt` at an open, no damaged read, every acknowledged position returned
exactly, and the batch in flight whole or absent. When its metainfo landed,
the batch is whole. `JOURNAL_CRASH_SEEDS` raises the seed count and
`JOURNAL_CRASH_SEED` replays one.

The full simulation is `journal.rs` in `moonpool-sim-examples`
(`cargo xtask sim run journal`). One process owns the journal.
`Chaos::Attrition` crashes it over and over with `prob_wipe: 0.0`, since a
wiped disk is data loss no local journal can recover from. The node runs on
three disks in turn. On the **faulty disk**,
`Chaos::Storage(ChaosMode::Random)` runs every fault family but a failed
disk. Rot, EIO, misdirected and phantom writes are on, and a `JournalStrike`
fault injector adds the double faults the random families almost never
reach: it reads where the last acknowledged batch lives from the records
the journal declared (`record_copies`), rots one byte of a hint and one of
its entry (or of every hint and the first entry), then crashes the node. One batch in sixteen is wider than a hint
block (33 to 96 puts); on such a batch the strike may instead rot every
record of the first hint block and the first entry's header. The records
past that block still witness the batch: random faults spare the hint files
while a wide batch commits, and its records past the first block until the
next open. So the oracle holds the open to a refusal: the batch is never
dropped as a torn tail.

The node's memory dies with it, so what it acknowledged lives in a `Ledger`
published in the iteration's `StateHandle`. A lone node cannot repair rot, so
on the faulty disk the check is a **reporting oracle**: for each acknowledged
`(position, id)`, after every open, the replay returns the exact payload, or
`ReadError::Damaged` with that position and that id, or the open refuses
with an evidence variant of `OpenError`. It never returns other bytes, an
older id as the current one, or nothing. The one exception is the last
batch dropped above, after a strike:

```rust,ignore
assert_always!(written, "a position returns only its acknowledged value or one in flight");
assert_always!(at == position && named, "damage names the position and an id written there");
assert_always!(kept, "an acknowledged entry is returned or reported damaged, never forgotten");
assert_always!(count == 0 || count == survivors.len(), "a batch is whole or absent after a crash");
```

In the last line, a put of the batch in flight that answers `DoubleFault` is
reported lost, not missing. The check accepts that report only when the
simulated disk shows both copies of the write at that position damaged;
otherwise the put did not land, and the batch is torn. When the position also
held an acknowledged value, the answer does not say which of the two writes
was lost, so the put is left out of the count.

The node then plays a replication layer from the ledger, as a peer would: it
writes a damaged acknowledged entry again, clears a damaged entry nothing
acknowledged, and rebuilds the whole journal when an open refuses. The repair
is a batch in flight like any other, so a crash can cut it.

With rot always possible, every damage report is plausible, also one the
journal caused itself. So the node runs again on an **honest disk**
(`Disk::Honest`), with only the families that never change bytes a sync
reported durable: crashes with their torn, lost and shorn sectors, failed
writes, syncs and writebacks, short transfers, lost directory entries and slow disks.
Nothing on this disk explains damage, so there is no exception left: no
read is damaged, no entry is `Corrupt`, no open refuses, and nothing
acknowledged is dropped.

A failed sync is an operating error, not a verdict. What the node does next
is drawn: it opens the journal again in place, or dies with the page cache
kept (`RebootKind::KillKeepCache`), or loses power. The run must reach the
state where a kill kept sectors that a failed writeback left off the device:
the binary fails unless the simulator reports "disk: a kill kept sectors
that a failed writeback stranded" on the honest disk. With the cache drop of
the open removed, three of the four runs fail.

Now and then the node merges or scrubs instead of committing, with a random
budget. Neither changes what a position holds, so nothing is in flight, and
no new exception is added to either oracle: a crash anywhere in them must
keep every acknowledged entry. After each one, in the same life, a stricter
check runs: the journal holds exactly the acknowledged positions, each reads
its acknowledged value, and on the faulty disk a damaged one is reported
under its acknowledged id; on the honest disk a merge or a scrub never finds
damage, and a scrub never finds a double fault. A merge with no limit on
its budget that met no damage must have freed every older pair, and the
directory holds the files of the live pairs and no other, here and after
every open. On some seeds the merge's
`COPY_FLIP` site flips one bit of one copy before the commit, as failing
memory would; the merge must refuse it, every run must reach "a merge
refused a copy that changed in memory", and the check that follows finds
each entry with its exact value. The node writes the damaged
entries again from the ledger. Bugs planted on purpose show that the checks
refuse them: a merge that gives its copies a fresh CRC ("a live journal
reads each position's acknowledged value" fails on both disks), one that
writes the carried CRC without the check (the honest disk reports damage),
deleting the merged pairs before their metainfo is durable (an
honest-disk open refuses), forgetting one live entry of a merged pair,
putting each copied payload at the next position (the chain's "a block sits
at its own position" fails too), and a scrub that reports a sound entry
damaged (honest disk). An open that looks for the size of a batch only in
its first hint block drops that wide batch in silence: the faulty disk
fails with "a position returns only its acknowledged value or one in
flight".

The node also sends the inputs that a careful caller sends rarely or
never (`journal_edges.rs`). Each seed turns on a random subset of them,
with a random rate. Some batches the journal takes: two puts at one
position (the later one wins), a clear of an empty range, from below the
floor or to `u64::MAX`, a floor at or below the one in force (it never goes
down), empty metainfo or exactly `META_MAX` bytes of it, a payload larger
than a file pair, a put 2^40 positions up or at `u64::MAX` (a run must
see a clear remove it). The ledger and the oracles judge these like any
batch. Other batches the journal
refuses before it writes anything, each with its exact error: a put below
the floor, or below the floor its own batch raises (`BelowFloor`),
`META_MAX + 1` bytes of metainfo (`MetaTooLarge`), and
`MAX_BATCH_RECORDS + 1` writes (`BatchTooLarge`). After each refusal an
empty batch commits and nothing changed. A read of a position that holds
nothing answers `Empty`; a replay of a part, of an empty range or of a
reversed range returns exactly the acknowledged positions in it, read at once
or in parts of a drawn limit; a merge
or a scrub runs with a budget of zero or of `u64::MAX`; at a boot an open
under another journal's id never opens the files and a create over the
journal answers `AlreadyExists`; and the commit after a failed one answers
`Poisoned`. Each run of the random writer, on both disks, must send every
one of them.

Then both disks run again with a second writer, `ChainNode`
(`journal_chain.rs`), which writes a **hash chain**. The block at position
`p` carries `n = p + 1`, the hash of the chain before it, and a nonce. The
writer keeps no copy of the chain: before each batch it reads the last block
back from the journal and links to it. A journal that lost, repeated or moved
a block makes the writer link to the wrong place. After every open the chain
on disk is judged from the disk alone: no hole from the floor to the last
block, each block at its own position, each block linked to the one before.

A third disk checks that the declarations are true. The **keyed disk**
has the honest disk's families, and its strikes (`KeyStrike`) aim by the
records the journal declared, never by its format: they ask the simulator
for the copy of each record on the disk (`record_copies`), then rot one
byte of one location of a record, one byte of each of two locations, or
one byte anywhere in a file that holds records, and crash the node. Now and then
the node also rots one or both copies of a write while the journal runs, a
live one or a dead one, so that a merge or a scrub meets the damage before an
open does: a merge may refuse only a live write that lost both. Before
each open the node asks the simulator what the disk shows, counted in
records (`record_damage`). When no whole copy is lost, the open must not
refuse, and the journal may report damage only on the positions whose
record the disk shows damaged. When a whole copy is lost, the reporting
oracle of the faulty disk applies. After each commit, on the honest and
keyed disks, the first byte of each put's hint record and of its entry
must carry the key of its position (`record_at`). The run must reach each
kind of strike, an open that keeps the copy past a lost record, the open's
rewrite of hints and a scrub's repair. With the commit's declaration
removed, every seed fails; the open's and the scrub's declarations each
have a test in `tests/journal.rs` that fails without them.

Each seed of every run draws what the journal is keyed by: `u64`
positions, or byte keys through a map that keeps the order of the
positions (`journal_store.rs`), so the ledger and the oracles stay the
same. Position 0 is the empty key, and the others have every length the
format cares about: inline, exactly 56 and 57 bytes, in the key area, and
exactly 4 KiB; each run must put each kind. Every put's stamp is drawn
from its id out of an alphabet a careless journal mishandles (zero,
`u64::MAX`, rising, falling, the position, one value for all), and every
entry and every damage report read back must carry it ("an entry keeps
the stamp its put gave it"). A byte journal also gets a key of
`MAX_KEY + 1` bytes, refused as `KeyTooLarge`. On the keyed disk, a
long key's copy in the key area is a third location for the strikes to
rot.

On half of the seeds the disk also fills up (`journal_space.rs`): now and
then a fault injector limits it for a few seconds to what the journal uses
and up to 256 KiB more. The node then drops the batch that got `NoSpace` from
its ledger, so an open that finds any of it fails the run. It raises its
floor, which must never answer `NoSpace`, or restarts first, and that open
must not ask for room, on any of the disks. The oracle can refuse the error
too: `NoSpace` on a disk with room for everything the commit could write
fails the run. Four broken journals each fail it: one with no reserve, one
that always starts a new pair, one that leaves a refused batch in the files,
and one that reports a full disk for no reason. The run also found that an
open could need room for the hints of a cut batch, on one seed in 1,200.

The keyed run found a bug in the open when hint records grew to 128 bytes:
a crash in an unsynced growth can leave a hint file that ends inside a
block, and the open counted only whole blocks, so a hint record written
before that end read as never written. Under a rotted entry the open then
refused a double fault that the simulator counted as one lost record. The
open now reads such a file to its end, then zeros.

The five runs are `faulty`, `honest`, `keyed`, `chain-faulty` and
`chain-honest`, and 8 seeds of each run twice under the determinism canary.
`cargo xtask sim run journal -- --run honest --seeds 5000` runs one of them on
more seeds, and `--seed <seed>` replays one seed
([the flags](../part3-building/05-running.md#the-flags-of-a-simulation-binary)).

## On a Real Disk

`accept_log.rs` (`cargo run -p moonpool-journal --example accept_log`) runs
the same journal on the real filesystem through `TokioStorageProvider`, in a
temporary directory. A Paxos acceptor stores accepts at their slots in
arrival order with the ballot as identity and its promise as metainfo, then
restarts and replays. Then it flips one byte of an acknowledged accept
behind the journal's back. Reading it reports the slot damaged with the
ballot its hint kept, the acceptor writes a peer's copy at the same slot,
and a reopen comes back clean. Then the acceptor raises the floor past the
slots it applied and merges until one pair is left: every open started a
new pair, and the merge copies the live slots forward and deletes the old
pairs. Last, a hint record rots while the journal runs; a scrub reads the
journal back from the device and rebuilds the hint from its entry, so the
next open finds nothing to repair. Nothing in the crate names the
simulator: the provider is the only thing that changes.

`numbers.rs` gives the store's numbers on the real filesystem (`cargo run
--release -p moonpool-journal --example numbers`). A wrapper around the
provider counts every file call, so the syncs and bytes are exact: a commit
is two durable writes whatever its size, a small commit writes a block in
each file, a merge writes about 1.2 bytes per byte it copies, an open reads
every 128-byte hint record (and the key area of batches with long keys), and
the keydir holds about 225 bytes per `u64` key, plus the bytes of a byte key.
One run, and the comparison with bitcask's sync strategies, record sizes and
keydir, is in
[`docs/benchmarks/journal-numbers.md`](https://github.com/PierreZ/moonpool/blob/main/docs/benchmarks/journal-numbers.md).

`bench.rs` measures commit throughput with many writers, and `backends.rs`
runs the same journal on Tokio and on compio, buffered and with direct I/O
(`cargo run --release -p moonpool-journal --features compio-providers
--example backends`), with the numbers in
[`docs/benchmarks/journal-backends.md`](https://github.com/PierreZ/moonpool/blob/main/docs/benchmarks/journal-backends.md).
Measure on your own disk.

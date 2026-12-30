# Shards and the Fault Engine

<!-- toc -->

## One Rule for Every Fault

Random faults are blind. Give attrition enough seeds and it wipes two of three replicas a few seconds apart. Give the disk enough seeds and it damages the same record on every copy. The run then fails, but no correct design survives that run, so the failure tells us nothing.

The fix is not a budget per injector. A budget that counts dead processes does not see a wiped disk that came back empty, and a veto that a harness writes for one fault does not see the others. Moonpool has **one fault engine** (`moonpool_sim::engine::Engine`). It decides every reboot, every hold-down, every wipe and every storage fault with one rule. The network is not judged: partitions, clogs and resets stay random.

The engine needs two facts. The **harness** says, for each process group, who gives the rule. The **code under test** says, with `shard!`, which machines hold which data. The engine then refuses each fault that would leave a piece of data with fewer copies than its rule needs.

## Who Gives the Rule

Each process group takes one `GroupFaults` value, set right after its `.processes()` or `.cluster()` call:

```rust
use moonpool_sim::engine::Kind;
use moonpool_sim::{GroupFaults, Keep, SimulationBuilder};

SimulationBuilder::new()
    // Clients hold nothing: any fault, at any time (the default).
    .processes(2, || Box::new(Client))
    .faults(GroupFaults::Random)
    // TigerBeetle-style: the harness gives the rule once.
    .processes(6, || Box::new(Replica))
    .faults(GroupFaults::Static(Keep::Majority))
    // The code moves its data: it gives its rules with `shard!`.
    .processes(5, || Box::new(StorageNode))
    .faults(GroupFaults::Dynamic)
    // Matchmakers must never lose a disk: reboots only.
    .processes(3, || Box::new(Matchmaker))
    .faults(GroupFaults::Dynamic)
    .only(&[Kind::Reboot]);
```

| `GroupFaults` | Who gives the rule | What the engine does |
|---|---|---|
| `Random` (default) | Nobody. The group holds nothing to protect. | Any fault, at any time. When the code declares a shard there after all, the engine keeps its rule from that call on. |
| `Unprotected` | Nobody, whatever the code declares. | Any fault, at any time. |
| `Static(keep)` | The harness, once. The group is one shard, named `group <name>`, whose members are the machines of the group. | Faults up to `keep`, from time zero. |
| `Dynamic` | The code, with `shard!`, at each change. | Faults up to the rules declared now. |

Each machine of a `Dynamic` group is held with `Keep::All` until a declaration names that machine: the code may hold data there that it has not declared yet, so no wipe, hold-down or failed disk lands there, while reboots still do. This holds also for a machine the group spawns later, unless a declaration named it before it booted. A machine that a declaration named and that a later call leaves out of every shard is a spare and takes any fault.

`Unprotected` is for a harness that must be able to lose every machine, such as a demo where a person stops them one after the other. The engine records a shard that the code declares only on machines of such groups, so `Shards` shows it, but does not judge it: no fault waits for it, the checks of the engine leave it out, and `slack` and `lost` know nothing of it. One member in another group is enough for the engine to judge the whole shard. Do not use it in a campaign of a system that must keep its data: the engine then takes the last copy.

A machine's copy of a shard is its whole disk. This is true for a shard the code declares, for a `Static` group's shard, and for the hold of a `Dynamic` group on the machines no declaration named yet. The copy is damaged while any file on the disk holds a damaged sector, a crash lost a directory entry, or the disk failed. It is dirty while any file holds a write or a directory entry that is not synced. So a storage fault anywhere on that disk is a damage of the copy, and the engine judges it.

On a machine held for a `Dynamic` group, damage to any record costs the hold its copy, also when the record names a shard that has no member there yet: a spare writes the records of the shard it will join. So a crash of a held machine that would lose an unsynced write over a recorded one is refused, and the machine is killed with its page cache kept. A held machine with nothing unsynced still takes the crash.

A lost directory entry costs the shards of its store: each shard with a record or a claim in that directory, or in a file lost there. When there are none, it costs every shard of the machine, until the code writes a record or claims a file there. A shard that owned the store once keeps the cost: a delete does not move it to the other shards of the machine. When only a claimed family names the store and no shard of the family is on the machine yet, the loss costs nobody until a shard of the family comes, and then it costs that shard. A shard with `repairs = false` pays when it loses the last file that was claimed for it, with no record left: nothing of its copy is there any more. The entry counts until a file has that name again. It also ends when the code deletes every file with a record or a claim that the crash left there, leaves the directory empty, syncs it, and holds nothing else of those shards on the disk. The store is then gone by the code's own act, and the copy counts as empty. When the crash left no such file, nothing shows that the code dropped its store, and the loss stays.

A directory whose own name is lost takes the files in it along, at any depth. It is a store of its own: it costs the shards that these files name, and shares no shard with the entries lost beside it. When the files of one directory in it name no shard, it costs every shard of the machine too. This one entry stands for each name lost in it, and all these losses end when the code creates the directory again; nothing else ends them. A directory with no file that names a shard counts as a lost file with no key does. A directory with no file in it held nothing, and neither did a new file with no byte in it, when its directory, which is not the root of the disk, holds only such files (a store creates its files before its first record says whose they are). Such a loss is free when the machine holds a record or a claim at the crash, and else it ends with the first record or claim that the code writes there. The files that a store left when the code gave it up (`record::give_up`) cost nothing there either.

A `Static` group has no code that says a wiped copy is whole again. A wiped machine of a `Static` group stays lost for the rest of the run. More faults on that same machine cost nothing, but the group has one copy less to lose.

`.only(kinds)` limits the kinds the engine may use on the last group. `Kind` has four values: `Reboot`, `Stop`, `Wipe` and `Damage`. A group without `Damage` gets no storage fault of any family on its disks, which is the right setting for a store whose fault behaviour is not decided yet. A group without `Reboot` takes no attrition, hint or outage crash. `.only(&[])` turns every engine fault off for the group. The network still reaches it.

## Declaring a Shard

A **shard** is a named piece of data that a set of machines holds. The code declares it with the `shard!` macro from `moonpool-buggify`, re-exported as `moonpool_sim::shard!`:

```rust
use moonpool_buggify::shard;
use moonpool_buggify::shard::Keep;

let a = ["10.0.1.1", "10.0.1.2", "10.0.1.3"];
let b = ["10.0.1.2", "10.0.1.3", "10.0.1.4"];
shard!("journal/orders", keep = Keep::Majority, members = a); // the rule, once
shard!("journal/orders", members = a, next = b);              // a move: both sets hold
shard!("journal/orders", members = b);                        // the move is done
shard!("journal/orders", sets = [&a, &b]);                    // the same as members = a, next = b
shard!("journal/orders", members = a, epoch = 4u64);          // a call of epoch 4
shard!("journal/orders", gone);                               // the shard is gone
```

Four rules hold:

1. **Each call is the whole truth for that name.** The last call wins and overwrites the topology, from any caller. Call `shard!` from the place that decides the members, so that a late call does not bring back an old set. When several callers can declare one shard (a leader and the leader that deposed it), each call gives an `epoch`, such as the caller's ballot: the run drops a call whose epoch is below the highest epoch the shard saw, also after the shard is gone, and counts it in `ShardCounts::stale`. A call of the same epoch overwrites, and a call with no epoch always does. `epoch` takes any value that converts into a `u128` (`u8` to `u128`: a bare literal needs a suffix such as `7u64`, and a `usize` a cast), so a ballot `(round, node)` is `(round << 64) | node`. Epochs must only grow over the whole life of a name in a run: a new owner whose counter starts again would see all its calls dropped, so give a new incarnation a new name.
2. **The shard remembers its rule.** The first call gives `keep`. A later call without `keep` keeps the rule, and a call with it changes the rule. A first call with no rule is an error of the code under test: the run reports it as an `assert_always!` violation.
3. **A call that adds a machine says it holds a whole copy, unless the disk can say it.** A machine that is still catching up is not a member yet. For a shard whose records the code names (`record!`), the disk is the proof: a machine a call adds holds no copy until a record of the shard lands on its disk, and a wiped machine holds a copy again as soon as one does. A machine wiped before a move added it, whose process never writes again, so stays lost. For a shard with no record, a machine wiped earlier counts as a copy again once a call adds it back (a call after one that did not list it). A call that lists it as the last call did refills nothing.
4. **Members are addresses the simulator knows.** `members` and `next` take any iterator of items that convert into `Replica`: `&str`, `String`, `IpAddr` or `SocketAddr`. A plain IP (`"10.0.1.1"`) or an IP and a port (`"10.0.1.1:4500"`) both name the process at that IP.

With `next`, the shard is moving. Until a later call without `next`, the set `members` and the set `next` must both keep their copies. `sets = [a, b, c]` gives any number of sets, and each must keep its copies: Matchmaker Paxos, for one, keeps every older configuration until a garbage collection retires it. `members = a, next = b` is `sets = [a, b]`. `ShardState::sets` holds them in order, `members()` is the first, and a refusal names the set that would break (`Refusal::Rule { set, .. }`: 0 for the members, 1 for the next set).

Code that needs a memory across its calls (the highest leader seen, the configurations still in force, the last set it declared) keeps it in `moonpool_buggify::run::with(|state: &mut T| ..)` (re-exported as `moonpool_sim::run`). The store holds one value per type, starts each run from `T::default()`, and is inert outside a simulation, so a seed replays alone: a `thread_local!` of the code would carry the last run's value into the next one.

Outside a simulation the macro does nothing. No sink is installed, the arguments are not evaluated, and nothing is recorded, so the call can stay in production code.

## What Keep Means

`Keep` is a shape that names no machine. The engine applies it to each set of each shard, also when the size of the set changes:

| `Keep` | Copies a set of `n` must keep |
|---|---|
| `Majority` | `n / 2 + 1` |
| `AllBut(k)` | `n - k`, never below zero |
| `All` | `n` |
| `AtLeast(k)` | `k`, capped at `n` |

## When a Copy Is Lost

A **copy** is what one machine holds for one shard. The engine counts a copy as lost when:

- its machine is **stopped**: down with no time to come back. A hold-down (`FaultContext::crash`), a self-crash with no restart delay and a retired machine are stops. The copy comes back with the restart.
- its machine has a **wipe** that is decided and has not landed yet. The engine judged that wipe on the shards of its moment; if a `shard!` call before it lands needs the copy (a spare booked for a move, a rule that asks for more), the call cancels the wipe and the kill lands as a crash that keeps the disk. Without that, the wipe would land on a copy the code now needs, and a wiped copy never comes back. A wipe the code causes itself is never cancelled.
- the copy is **empty**: a wipe landed, or a call added the machine to a shard whose records the code names. For such a shard it stays lost until a record of the shard lands on the machine's disk. For a shard with no record, it stays lost until a `shard!` call adds the machine back: the code drops it, rebuilds the copy, and lists it again. A call that names it as the last call did refills nothing, so a set restated while a member is gone (a move away from it, a renewal) keeps that copy lost.
- the copy is **damaged**, as read off the disk: a damaged byte that no record names (see [Records](#records-a-copy-finer-than-a-disk)), a failed disk, or a lost directory entry. The copy is clean again once the damaged bytes are rewritten, truncated or deleted. [Above](#who-gives-the-rule) is when a lost entry ends.
- its machine has a **crash** that is decided and the copy is **dirty**: a crash could tear a byte or a directory entry that is not synced, and that tear would damage the copy.

One **record** of a copy is lost on its own when its bytes are damaged, or dirty under a decided crash, while the rest of the copy is whole.

A machine that is down with a time to come back keeps its copies. A reboot is a pause, not a loss.

Its copies do not count for every next fault, though. A wipe, a stop, a reboot, or damage on a shard that repairs nothing (`shard!(.., repairs = false)`) may take a copy for good, so the rule must hold on the copies that run: such a fault waits while a set's slack rests on a copy that is not back yet. Damage the code repairs is different: it takes nothing for good, and the copy that reboots is back before the code needs it. So a clean copy on a machine that is down or going down counts for that damage. A copy on a machine whose crash the engine paid for (a disk error it admitted, which the code answers with a crash of its own) counts for nothing until that crash lands: the code writes until then, and the crash may tear those writes.

With no record declared, a copy is the machine's whole disk, so damage to any byte of it costs every shard the machine holds a copy of. That is conservative, and it is simple to reason about. It fails safe: a byte the simulator knows nothing about is never free to break.

## Records: a Copy Finer Than a Disk

Whole copies leave chaos on the table. A journal of a thousand slots on three machines can lose slot 1 on the first machine, slot 2 on the second and slot 3 on the third, and every slot still has a clean majority. TigerBeetle's simulator damages its replicas this way, in a helix. With whole copies, the first damage costs the first machine its copy and the engine refuses the second.

The code names finer pieces with `record!`, said just before the writes of their bytes:

```rust
use moonpool_buggify::record;

// Slot 43 of the shard: its identity in the hint file and its data in the
// data file, written next.
record!("journal/orders", 43, [("j/0001.hint", 128..192), ("j/0001.data", 4096..8192)]);
hint.write_at(128, &identity).await?;
data.write_at(4096, &entry).await?;
```

A **record** is one identifier of a shard, the same on every member (a Paxos slot, a page number). Its **locations** are the byte ranges of one store that hold it. The simulator keeps the declaration, and when a write of the same process covers a location, the bytes of that location take its key. From then on the key belongs to the bytes:

1. **A key lives and dies with its bytes.** An overwrite, a truncate or a delete removes it. A rename moves it. A crash keeps the keys of the bytes the disk keeps. A wipe removes all of them. When the code itself takes a key away (it overwrites the bytes with other keys, truncates them, deletes or renames over their file, or declares the record again over them), the location is **retired**: the code moved on, and the location is not damaged for that. An overwrite or a truncate retires it for good once a sync, or a crash that keeps it, makes it durable. When a crash or a failed writeback takes the later bytes back before that, the code gave nothing away and the location is not retired: with its key back it holds the record again, and without it the record is torn. A retired location that keeps some of its key (a later batch wrote over its padding) still holds the record.
2. **No key costs the shards of the directory.** Damage to bytes with no key costs the whole copy of each shard with a key in the same directory, or of every shard on the machine when the directory has no key. A shard with `repairs = false` reads around such damage in the directory of its store, so it pays only for damage in a file of no store, such as the manifest of a machine. It pays when a fault lands there, and until the code writes the bytes again and syncs them, deletes the file and syncs the directory, or makes a store of that directory that no crash can take away: the first files of a new store come before its first record. What a crash takes from such a file costs it nothing: the code did not sync it. A misdirected read of such a file strikes too, but the disk is right: when the bytes asked for hold no record, it costs only until the program reads those bytes right, writes them, or ends its boot. A key the code forgets is safe. When the directory holds only abandoned keys (rule 6), the damage costs the shards of those keys: the store there is no copy, and its keys still say whose it is.
3. **A record is all its locations.** A location is bad when it is damaged, or when it never landed while its declaration is no longer being written and the code did not retire it. A location that never landed is not bad either once a later declaration took its bytes and these are durable (a sync ended, a crash left them on the disk, or the code deleted the file for good): the code used the place for another record. Until then a crash can take the later bytes back, and the location is bad. A declaration is being written until its owner's boot ends. A record with a bad location is damaged. A second bad location of one declaration costs the whole copy, also for an old declaration still on the disk.
4. **The last complete declaration is the copy.** In one store, the last declaration of an identifier whose locations all landed is the copy of that identifier. A declaration with a location the code retired stands in the way of the older ones: the code no longer holds the record there. One that the code never finished writing (some location of it never landed whole) does not, also when the code cuts away or writes over a part of it: the code never held the record there, so the older declaration is still the copy. A declaration still being written whose landed bytes are damaged is the copy it will be: damaged. A rewrite of the record repairs it.
5. **A declaration again adopts what it covers.** When the code declares an identifier again over bytes that carry an earlier key of the same record in the same store, each run of that key takes the new key at once, and the owner's next write that lands there keeps it. So does an earlier write of the record that lands late. A write that fails changes nothing: the code can make it again with no new declaration. A journal that rewrites a hint record declares the hint and its entry, and the entry it does not rewrite is already in the new declaration. The code says which bytes it keeps with `Location::kept(path, bytes)`: it holds the record from that call on, so no end of the boot abandons the declaration. When a write lands there all the same, and a declaration of another record still waits for those bytes, they go to that record, unless a later declaration of the kept one waits for them too. When a crash had cut the earlier write there, no write fills the hole any more, and the hole is damage: the record is damaged, by an act of the code and not by a fault, until the code writes it again. The hole can be the whole location: a crash left no byte of the entry, and the journal still knows the record from its hint. A crash can also tear the sector beside the entry, in its padding: an entry that still reads as it was written is no hole. Keep only bytes that an earlier declaration of the same record named, because any other bytes count as a hole. A hole costs that record, not the rest of the store, and a fault on the bytes of a hole costs that record too. When the code declares the record again to write it in place, the hole stays until all of that write is there. A boot that ends before the write, or a crash that takes it back, leaves the record damaged. Bytes that another record took before the code kept the location (a later batch over its padding) are no hole once they are durable, unless a crash had cut the record before. On a machine that no `shard!` call names it costs the whole copy, as any damage there.
6. **A declaration that never lands is abandoned.** When its process crashes, is wiped or exits before every location landed, or a crash tears one of its locations, the declaration is abandoned and its keys count as no key. The repair of a hole in place is not abandoned (rule 5): the record stays damaged. A boot that ends with no crash (a kill that keeps the page cache, the kill at the end of a grace, a restart in place) abandons the declarations its process was still writing, and the engine judges that end like a fault: when the abandoned keys would cost a copy the rule needs, the end does not happen. The same judgement pays for a record that a short write left half written: the program wrote it again in place, the disk moved only the first bytes, and the boot ends before the program writes the rest. That record counts as damaged from the decision on, until a write covers the rest. The program may finish a short write from an earlier byte (a journal writes whole blocks). When it does so in the same boot and up to the same end, the bytes it writes two times stay part of their records. Once such an end is decided, the disk makes no write of that boot short.
7. **A record can hold others.** A snapshot of slots 0 to 42 is the machine's copy of each of them once the code deleted their own records. The code says so with `record!(shard, id, locations, stands = Stands::For(0..43))`. While that copy is damaged, the machine holds none of those identifiers, also one whose own record is still on the disk. This is also so for a record that the code writes after the snapshot, so code must not write an identifier of the range again. The range belongs to the declaration, so a newer copy of the record brings its own. Code that writes the record again as it is says `Stands::AsBefore`. A repair in place names the bytes that it keeps (`Location::kept`) and then holds what the copy there holds, also when a crash cut that copy, and any other rewrite (a merge) holds what the last whole copy holds. A record that the code deletes without new bytes (a tombstone) costs what it holds until its bytes are gone.
8. **Each identifier follows the rule of its shard.** The shard's `Keep` holds for each identifier on its own. A member that never received the identifier counts as kept. An unreadable sector costs every key in its 4 KiB page.

The **price** of a storage fault is what it changes in that view of the disk: the records it damages, and the whole copies it costs. The engine judges each record it damages, and each record that a damaged one holds and that another machine may have lost, as `Fault::Record(ip, shard, id)` and each whole copy as `Fault::Damage(ip, shard)`, and the fault lands only when every one is allowed. Rot, a torn or misdirected write, a phantom write, an unreadable page, a failed writeback and a lost directory entry are all priced this way. A record that names no shard, in a store that no shard claims yet (a store writes its first record before `record::claim`), may belong to any copy: when a fault leaves nothing of it to read, every shard of the machine pays its copy, also with `repairs = false`. A fault that lands on a machine whose crash is already decided pays for what the crash makes of it: the price is the worse of the disk with the keys as they are now and the disk with the keys of the last sync, because the crash can take an unsynced key along. The disk with each unsynced write torn counts too: the crash can keep one sector of a record and lose another, and the damage is then on bytes with no key. The same holds for a directory entry that a crash loses. A crash is priced with the names that are not durable gone, and also with those names kept; it is priced by its dirty bytes and the writes it cuts in flight before the engine admits it, old or new: a dirty sector that held nothing durable (past the durable end, or durable zeros with no key and no fault mark, the space a journal grows before it writes) loses only a write that was never durable, so its tear costs nothing, and the crash leaves it with no key of that write. This holds only when the write overwrote nothing durable in place: a fresh sector in a run of dirty sectors that holds durable bytes, or keyed by a declaration that also has bytes on such a sector, tears with the rest of the write and is priced as before. A latent fault on a fresh sector commits the write with its keys and corrupts it, so a store reads a record that landed and is corrupt: the engine judges it apart when the crash lands, and when it refuses, the sector loses its bytes instead. A write over a fresh sector and another unsynced one can lose one and keep a latent fault on the other: its declaration tears, and the corrupt bytes it kept hold no key, so as soon as one declaration of the machine is keyed on two such sectors, the engine judges the crash's latent faults on fresh sectors as the loss of the whole copy of each shard keyed in that directory. The crash can also keep every sector of that write and corrupt one, so the engine judges the declaration as landed whole too: a store that repairs nothing then loses its copy when no location of the record reads. A later write of the same record past the durable end does not save it, because the crash can lose that write. The same crash can lose the unsynced keys beside corrupt bytes that have none, so these are judged with the keys of the last sync too. A write still in flight is priced whole; a failed writeback reverts bytes but keeps the file's length. A write that a failed writeback stranded in the cache stays lost for the engine until the code writes those bytes again: the next cache drop (an open of a `moonpool-journal` does one) or crash takes the bytes back, and nothing else judges that. A misdirected read leaves the disk as it was, so it is priced as damage of the bytes the read asked for. The code acts on what it read (a journal marks the record corrupt and writes it again), so the keyed bytes the read asked for stay marked damaged until the code writes them again or its boot ends: each record there counts as damaged. The next boot reads the right bytes and has no reason to write them. A store that repairs nothing and keeps its copy goes on with another location of the record and never writes this one again, so there the mark also ends when the program reads the bytes right. This holds also on a machine that no `shard!` names at that moment, because its store reads its records before a declaration takes the machine in: a shard that takes it in later counts those records damaged there until the mark ends. A store that repairs nothing (`shard!(.., repairs = false)`) refuses its copy for good on what it read, so when the read costs such a copy, all the bytes asked for stay marked damaged, with the other locations of those records that it read wrong before, and the engine keeps counting the copy lost. Bytes that read wrong for some boots (`corrupt_reads`, or the `WrongReads` family) cost the same as rot while the fault lasts. When it ends, the copy counts again if the store still holds it. A store that repairs nothing and lost its copy to what it read refused it for good, so what it read wrong stays marked. A read of a file of no store, such as the manifest of a machine, is no such refusal: rule 2 says when it ends. Such a store reads around wrong bytes that hold no record, with two exceptions. The first is damage in two files that share a declaration, as the header of a pair names its data file and its hint file. The journal reads around damage in one of them with the help of the other. With wrong bytes past the last entry and past its hint, it cannot tell the empty space from an acknowledged batch that lost both copies, so it refuses to open. An old entry that a later one replaced needs its hint too. So the damage in the second file costs the copy, when one of the two holds no record. The second exception is damage beside a write that a crash cut. A journal cannot tell damage in the empty hint blocks of a torn last batch from a second fault in an acknowledged batch, so it refuses to open. A declaration is cut when a boot ends before it is written, when a crash or a failed writeback takes some of its bytes back, when the disk refuses its write, or when the program closes its file halfway. From then on, damage on bytes with no record costs the copy in each other file that shares a declaration with the file of the cut one (the header of a pair names its data file and its hint file). A declaration that spans both files cuts neither: a twin is read from its other copy. It ends when a record is durable and whole in files created later in that directory, as the header of the next pair is. A crash that would cut a declaration beside such damage pays for it too. A fault that lands while a crash of its machine is decided and not landed yet is priced with that crash, and a fault mark past a file's durable end counts as if the crash kept the unsynced length. The random families roll their coins first and ask the engine only when a coin hits, so a verdict never moves the stream. A crash can take several names. The engine tries the loss of each one in turn, on the disk that the losses before it left: it compares what that disk shows with and without the name, also with every write torn that this crash can still tear, and puts the name back when the rule does not allow the difference. So a name that takes the last claim of its directory along also pays for the damaged records with no shard that stay there: nothing says whose they are any more. When an older file comes back in place of a newer one, or with no byte in it, the price also counts the name as lost with nothing in its place.

A store that holds no record yet is still a copy: an empty journal on a machine a call added. The code says so with `record::claim(shard, path)` once the file is on the disk (moonpool-journal claims its meta file at create and at open). While the disk holds that file the machine has a copy of the shard, and its directory belongs to the shard: damage with no key there (the journal's metainfo) costs that shard alone, also at a moment the store holds no record, as after a compaction into new files. One store may be a copy of several shards, such as a member of a set and of the pool it is drawn from: the code claims the same file once for each shard, and damage there costs each of them. When the names cannot be known in advance (a shard per caller, or per call, that the store must count too), the code claims a whole family once with `record::claim_family(prefix, path)`: the file then counts for every shard whose name starts with the prefix, also one declared after the claim, on each machine that the shard names. When the last shard of the family ends, the damage that its store shows then costs no other shard on the machine. A new fault on a store with no damage costs every shard there, as before the first shard of the family, because a later shard may count that store. A wipe removes the claim, and only a new claim or a record that lands gives the copy back. A directory a crash lost costs its copy until the code creates it again.

A store that writes one batch in two files says so with `record::unit(|| [(path, bytes), ..])`, just before the first write. The keys alone do not show each cut of such a batch: a tombstone is no record, and a crash between the two files leaves whole entries with no hints and no write to miss. A unit is not a record, and damage in it has its usual price while the unit is whole. When the end of a boot, a refused or lost write, or a closed file leaves a part of the unit torn, wrong bytes with no key cost the copy also in a store that repairs nothing: in the file beside the torn part, from the start of the unit there to the end of the file. A part is torn when some of its bytes are there and others are not, or when a crash left garbage there. A part of which nothing is there costs nothing, because it says that the batch was never finished. The fault that ends the boot pays for such damage when it is there already, but not for what it tears itself, unless a part was torn already: when a later boot writes the hints of a torn batch again, a crash that tears them too makes the second fault, and pays for it. Code that read one part whole before it writes the other again says the unit again with that part as `Location::kept(path, bytes)`. The kept part is then whole, whatever a crash tore in bytes that the code never reads (a padding). When the file ends inside that part, it stays whole after the next crashes too, because the bytes past the end are no part of the unit any more. So a tear of the other part is one fault. The other part stays as it is until the new write lands. The files of a unit also stay linked, because an open reads them together: wrong bytes with no key in both cost the copy, as in two files that share a record. The price of a torn part ends when all of it is durable, or when a later record fences it, as for a cut declaration. `moonpool-journal` says it for each batch of a journal that names a shard or claims one, and at an open that writes the hints of the last batch back.

A journal also grows its files with zeros before it writes a batch there. A crash, or a failed write whose length stays, can leave garbage in place of the zeros, and an open that finds it beside damage where the next batch starts cannot tell that from an acknowledged batch. The code says so with `record::grow(|| [(path, zeros), (other, beside)])`, just before the write. Only garbage in the zeros has a price, and only together with wrong bytes on `beside`, in both orders: zeros that are there in part say nothing. The price ends as the one of a unit does.

Code that gives up a write and goes on says `record::withdraw(|| [(path, bytes), ..])` before it cuts the bytes away. A full disk stops a batch in the middle, and its declarations still wait for their writes. Without this call the next write to the same place, such as the zeros that make room for a later batch, finishes them. The simulator then takes such a record for the copy, while the code still reads the older one.

Code that drops a store for good says `record::give_up(directory)` before it deletes the first file. A crash can cut a deletion in half, and the damage that made the code drop the store can go with the first file: what is left then looks like a whole copy with no damage. After the call the machine's copy counts as lost whatever is left in the directory, until the code claims a file or declares a record there again, or renames a file with a record into it. The file that claims the store may go first, so damage in the files that are left costs no other store of the machine when it names no shard. The same holds for a file there whose name a crash took, alone or with the whole directory, so say it also for a directory that is gone. It also holds for a file that the code deleted after the call and that a crash brings back, under any name it had. Without the call, a file that comes back with a record that names no shard may be of any copy of the machine, unless a shard claims a file of its directory. A file that the code creates there later, or opens again with no damage in it, has its price as any other. `moonpool_journal::destroy` says it.

`moonpool-journal` declares its puts this way when it names its shard (`JournalConfig::shard`). Three read-only calls let a test check that a program's declarations are true, on `SimWorld` (by machine), on `SimStorageProvider` (its own disk) and, for the first, on `FaultContext`:

| Method | Returns |
|---|---|
| `record_copies(ip)` | The copy of each record on the disk: per shard, store and identifier, the last declaration whose locations all landed (`RecordCopy`: `shard`, `id`, `locations`, `stands`, and `declaration`, a number that grows each time the program writes the record again). A test aims damage at one record with it. |
| `record_damage(ip)` | What the disk shows, counted in records (`RecordDamage`): the damaged records, the shards whose whole copy is lost, and damage that costs the machine. `costs_copy_of(shard)` says when the program may refuse its copy. Among the damaged records, `reads_wrong` holds those that a read surely shows damaged (on their own bytes: rot, a latent fault, an unreadable sector, or another value left by a write that the disk lost or put elsewhere), with the number of the declaration that wrote the copy. The others can hold the right bytes: a misdirected read showed the program other ones once, or a latent fault struck another record of the sector. So judge "this record is damaged" against `damaged`, and "my store is whole" against `reads_wrong`. |
| `reads_wrong(ip, path, bytes)` | Whether a read of these bytes surely shows damage: rot, a latent fault, an unreadable sector, or another value left by a write that the disk lost or put elsewhere. A byte that such a write left right by chance does not count. For a test that knows which bytes of a record the program needs. |
| `record_at(ip, path, offset)` | The shard and identifier whose key is on one byte, or `None`. |

None of them takes simulated time or draws randomness.

Outside a simulation `record!` does nothing, like `shard!`. In a simulation, a record costs a few hundred bytes of memory while a key of it is on a disk (473 bytes for a record of two locations over 4 KiB, measured by `tests/record_memory.rs`).

## The Rule

After a fault, every set of every shard on the target still keeps at least the copies its `Keep` needs, for the whole copies and for each record some copy lost on its own. A fault that does not lower the count of a set costs that set nothing. So faults pile up for free on a copy that is already lost, and the engine waits for a repair before it takes another copy. Damage can heal (the code repairs the bytes from the rest of the copy), but some faults turn damage into a loss that cannot heal: a wipe erases the copy for good, a stop holds its machine down for a time that nobody knows, and a second fault on a damaged copy can leave nothing to repair it from (a crash tears one of two twin headers, and rot takes the other). For these faults a copy lost only to damage still counts: a wipe or a stop (on every shard of the machine), damage on a copy of the shard that is damaged already, and a reboot of a machine whose damaged copy holds writes a crash may tear. Each must leave every set of the shard with the copies that can heal (not stopped, not wiped, not ruined) that its `Keep` needs, also when the set is already below its rule. A copy is **ruined** while the disk shows it damaged with nothing to rebuild it from: a declaration with two bad locations (a journal's hint record and its entry, on which `moonpool-journal` refuses to open), or a file that held its keys and lost its directory entry. The code may refuse such a copy for good, so it does not count as one that can heal; `RecordDamage::ruined` names these shards. A copy damaged on bytes with no key (a torn header with a twin) can still heal. The rule is on the strict side: two bad locations count as ruin even where the code rebuilds one from the other (a journal rebuilds a long key's hint record and key area from an intact entry). That only refuses more faults until the disk shows the repair.

A fault that the code causes itself is recorded, not judged. A process that crashes itself (`SimContext::crash`, `SimContext::crash_self`) made that decision, so the engine counts it and never refuses it.

A disk error that the code can answer with a crash of its own (a failed write, a failed sync, a failed directory sync, a failed writeback that the next sync reports, an unreadable page, a write or an `allocate` that meets a full disk) is judged when the simulator draws it, at the price of that crash: a crash of the machine over unsynced writes in every copy it holds, each copy taken as whole, whatever the disk shows now: until its crash lands, the code keeps writing and can repair a copy that is lost now (only a damaged copy of a shard that repairs nothing stays lost). When the engine refuses the crash, the error does not land (its coin is still drawn, so the seed replays; a growth the full disk refused fits, and so does the growth of a dropped write, which pays no crash); in a group whose kinds leave out `Reboot`, these errors never land. When it admits it, the crash is paid: until the machine's crash lands, it restarts or the code records a fault of its own there, no other fault counts on the machine's copies, as for a machine going down, and a crash (a reboot) that the code then causes itself is the engine's fault, not the code's. The crash holds its room until it lands: a copy that the code loses itself in the meantime does not get it. The price holds for the rule of that moment: when a `shard!` before the landing asks for more copies, so that a rule needs this machine again, the crash is the code's own loss in that shard. A self-crash that stops the machine for good is more than the paid crash, and is the code's own. A targeted injection is not judged this way.

## How the Engine Chooses

Attrition does not draw a victim and ask. The engine lists what the rule allows and attrition draws from that list (see [Attrition](09-attrition.md)). For each candidate the engine answers an `Aim`:

| Field | Meaning |
|---|---|
| `faulted` | A copy the machine holds is lost already. More faults there cost nothing. |
| `moving` | The machine holds a copy of a shard in a move. |
| `cost` | `Free` (no shard loses a copy), `Copy` (a shard loses one and keeps room), `Edge` (a shard loses its last spare copy). |

These set the weights of the draw. Each seed draws how often it aims at the edge and how often it takes a quorum down by reboots (`Engine::quorums` lists the sets that reboots can take below their rule for a while). There is no setting: one seed lives near the limit, another far from it.

A storage fault still rolls at the I/O it lands on, because it needs that I/O. The engine judges that roll, as below.

## What a Refusal Does

A refusal changes the fault. It never stops the run. Attrition meets few refusals, since it chooses from what the rule allows; scripted faults, hints and storage rolls meet them:

| Fault | When the engine refuses |
|---|---|
| Scripted wipe | It becomes a crash. |
| Crash | It becomes a kill that keeps the page cache: no crash physics, nothing unsynced is lost. |
| Graceful reboot, kill that keeps the page cache | Judged only for the declarations the end of the boot abandons, and the records that a short write left half written; refused, the process keeps running. |
| Hold-down (`FaultContext::crash`) | It becomes a restart in place, judged like a kill that keeps the page cache; refused, nothing happens. |
| `FaultContext::crash_for`, outage victim | It becomes a kill that keeps the page cache, like a crash; the victim stays up only when no reboot is allowed. |
| `hint!` reboot | The hint resolves and the process keeps running. |
| Storage fault | It does not land. |

A machine whose group leaves out `Reboot` takes none of the reboot forms, and a refused hold-down there does nothing. Its disk never fails either, because nothing would replace the disk. A machine the engine knows down (a stop, or a self-crash whose kill has not landed yet) takes no reboot of any form, so no restart brings a stopped machine back. A hold-down of a machine that is down with a time to come back is judged as a stop; a hold-down of a machine already stopped changes nothing.

A refused storage fault still makes its random draw, so the stream of a seed does not depend on the verdict.

## The Engine's Own Checks

The engine checks the run, and either check makes it red:

- **Never beyond the rule.** After every step, no set of a shard is below its rule. The copies are read off the disks at most every 100 ms of simulated time, and also before the engine judges a fault and when a `shard!` call changes the sets, the rule or `repairs`. A call that repeats what the shard has reads nothing, so damage that comes and goes again between two of these reads is not seen. A fault the engine admitted never puts a set there (the simulator stops a machine from writing once its crash is decided, so a copy cannot turn dirty and torn behind the engine's back). The engine keeps who lost each copy and each record, from the moment it is lost until it is back. One read of a copy is one change: when a second damage turns a lost record into a lost copy, the record stays lost by the same cause. A loss is **judged** when the engine admitted the fault, or when it is an act of the code that the rule had room for. It is **the code's own** when the code did it with no room left: a self-crash, a write after it, a retired process, a copy it listed empty or damaged. A hole in a location that the code keeps (rule 5 of [Records](#records-a-copy-finer-than-a-disk)) is an act of the code too. It is **nobody's** when the disk shows damage that no fault admitted. A `shard!` call that takes a set below its rule rests on losses that were judged before, so these become the code's own in that set; a loss of nobody never does. The code's own losses explain a breach only while it lasts: once the set is within its rule again, they count as judged. The check counts the code's own losses as kept, and a set still below its rule then is a breach. What is left is damage that nobody judged, such as `corrupt_bytes_unjudged` past the rule or a direct world injection: `fault engine: no shard goes below its rule`.
- **It settles.** When the quiet tail ends, every shard is back within its rule, whatever put it below: `fault engine: every shard is back within its rule after the faults stop`. The repair must happen in the quiet tail, while the processes still run. In a run whose processes stop before `check()`, the quiet tail is the time between the end of the chaos window and the end of the workloads, so the engine judges before `check()` runs. In a run whose `check()` runs on the live processes (`chaos_until_run_ends`), the quiet tail is `check()` itself, so the engine judges once every `check()` returned, before the processes stop. A copy the code stopped and never restarted fails it.

A must-reach mark, `shard: a shard spends time with no room left`, records that some shard reached the limit.

The printed report sums each shard over the passing seeds: the share of time with room for 0, 1 and 2 or more losses, the faults admitted on its machines, and the faults that waited because it needed the copy. `SimulationMetrics::shards` holds the same per iteration.

A set with no member must keep no copy: `Keep::Majority.needs(0)` is 0. A retired process leaves the shard its group makes (`Static`, or a `Dynamic` group's guard), so the group shrinks.

## Reading the Book

The run keeps every declaration and every verdict in one shard book. `ctx.shards()` on a `SimContext` and `FaultContext::shards()` return a read-only `Shards` view:

| Method | Returns |
|---|---|
| `get(name)` | The `ShardState` now: `keep`, `members`, `next`. |
| `names()` | Every shard declared now, sorted. A `Static` group is `group <name>`. |
| `events()` | Every declaration, oldest first: time, caller, site, rule, members. |
| `counts()` | `ShardCounts`: `declarations`, `moves_started`, `moves_done`, `no_rule`, `unresolved` (a member that names no address: not an IP, and a host the name table does not know; it also fails the run), `allowed` and `refused` per `Kind`, and `recorded`. |
| `slack(name)` | The copies the shard can still lose now, read fresh off the disks. |
| `lost(name)` | The machines whose copy of the shard is lost now (down for good, wiped and not refilled, or damaged), read fresh off the disks: a workload gives the code only replicas it can heal from. |
| `below_rule()` | The sets that keep fewer clean copies than their rule needs now, read fresh off the disks. The run asserts at its end, and at the end of each quiet gap, that there is none. A `shard!` call that asks for more copies can put a shard here with no new fault, so a workload that waits for a healthy system waits until it is empty. The list is true for that moment only: the code must stay within its rules until the run ends. |
| `reports()` | Each shard's `ShardReport` so far: `room` (time with room for 0, 1, 2+ losses), `admitted` and `waited` faults by kind, `declared_by` (the processes that declared it, by IP) and `runs_declared_by_several` (the printed report names the declarers when it is above zero). |
| `resolve_names(table)` | Resolve replicas named `host:port` through a `ScriptedResolver`. |

A workload's `check` reads the counts to prove the engine had work to do:

```rust
async fn check(&mut self, ctx: &SimContext) -> SimulationResult<()> {
    let counts = ctx.shards().counts();
    // A refusal shows the rule was tested, not only declared.
    assert_sometimes!(counts.refused_total() > 0, "the engine refused a fault");
    Ok(())
}
```

A hand-driven test with no `SimulationBuilder` installs a book on its `SimWorld` with `sim.install_shard_book(&machines)`, where `machines` are the IPs the engine may fault. It returns the `Shards` view. Remove the sink with `moonpool_buggify::shard::clear_sink()` when done.

## Aiming Within the Rule

The engine says whether a fault may land. Two more tools shape where random faults land, and one breaks a byte on purpose.

**A fault focus** gives a weight to byte ranges of a process's files and a background weight to every other sector of that disk. Moonpool keeps its fault coordinates simple, **a file plus a flat sector offset**, so the format names the ranges it wants hit:

```rust
// Inside a process: aim this disk's faults at the journal's newest record.
let layout = journal.layout(position).await?.expect("a live position");
let focus = FaultFocus::new()
    .background(0.1) // the zeros, barely
    .spot(&layout.record.path, layout.record.bytes.clone(), 8.0);
ctx.storage().focus_faults(focus)?;
```

Every family rolled per sector or per operation has its probability multiplied by the weight of the sectors it would hit. A weight of 0 makes a sector immune: a dirty sector of weight 0 falls back to the always-legal old-or-new crash resolution. When the durable bytes of such a sector are wrong, the write that healed them stays, at a crash and at a dropped cache, and a crash also keeps the truncation that cut them off. Coins are rolled before the weight is consulted, so a weight never shifts the random stream. A weight never revives a family the configuration leaves at zero. `spot(path, bytes, weight)` adds one range by hand, and `clear_fault_focus()` removes the focus. A focus survives its process's crash and is cleared by a wipe. A process has one focus: a new one replaces the old, so put a zero spot in the same focus as the other weights, and set it again after a wipe.

**Targeted injection** breaks a byte now. `FaultContext::durable_bytes(ip, path)` reads one replica's durable image with no draw and no simulated time, and `FaultContext::corrupt_bytes(ip, path, bytes)` damages exactly those bytes:

```rust
// Inside a FaultInjector: damage three bytes of the first replica only.
let first = &ctx.process_ips()[0];
let image = ctx.durable_bytes(first, "data")?;
let record = find_last_record(&image); // the format's own parsing
ctx.corrupt_bytes(first, "data", record.start..record.start + 3)?;
```

The damage is on the device, and only a write repairs it: a second fault on the same bytes leaves them damaged. Where the file holds an unsynced write, reads still return that write, whole, so those bytes do not count as damaged: the sync of the write heals them, and a crash, or a failed writeback that reverts the cache, uncovers them, damaged.

Some damage goes away. A bad cable gives wrong bytes, and after a restart the same sector reads well. `FaultContext::corrupt_reads(ip, path, bytes, boots)` makes a range read wrong until the process restarted `boots` times. Each read of a boot gives the same wrong bytes, and a write of the range ends the fault at once. Aim it at a store that repairs a record in another place, or goes on without it: when the old record reads right again, the store must not take it back in place of the newer one.

A store that repairs nothing may refuse its copy for good when a record has no location left to read. The engine cannot see that, so from this read on the copy counts as lost, also when the disk serves the right bytes again. It counts again when a later boot reads the bytes right. A crash can come before the store did anything about what it read, and the store then opens the copy and goes on. So a store that gave a copy up must delete it, write it again or leave it alone: do not read a copy that you refused.

The engine judges this damage too. It is not placed on a machine whose group leaves out `Damage`, or when the rule refuses it. `SimWorld::corrupt_process_file_bytes(ip, path, bytes)` is the deliberate form that skips the engine, for a scenario whose outcome is known in advance. The path-global `SimWorld` methods (`corrupt_file`, `fail_file_with_eio`, `clear_file_eio`, `corrupt_durable_out_of_band`) are the test's own act too.

## Which One to Reach For

| You want | Use |
|----------|-----|
| A group that may lose a fixed share of its machines | `.faults(GroupFaults::Static(keep))` |
| Data that moves between machines | `.faults(GroupFaults::Dynamic)` and `shard!` at each change |
| A store that takes no storage fault at all | `.only(&[Kind::Reboot])` on its group |
| A run-wide family off | `storage_fault_mask` |
| A sector that must never break | `FaultFocus::spot(path, bytes, 0.0)` |
| Random faults where recovery has to look | `FaultFocus` with the format's byte ranges (`Journal::layout`) |
| One record on one replica, broken now | `FaultContext::corrupt_bytes` after `durable_bytes` |

All of them compose. The engine judges first, the focus weighs what remains, and a deliberate `SimWorld` injection skips them because the test owns its outcome.

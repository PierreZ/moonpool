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
| `Random` (default) | Nobody. The group holds nothing to protect. | Any fault, at any time. |
| `Static(keep)` | The harness, once. The group is one shard, named `group <name>`, whose members are the machines of the group. | Faults up to `keep`, from time zero. |
| `Dynamic` | The code, with `shard!`, at each change. | Faults up to the rules declared now. |

A `Dynamic` group is held with `Keep::All` until the first declaration that names one of its machines: it loses no copy, so no wipe, hold-down or failed disk lands there, while reboots still do. After that, a machine that no declaration names is a spare and takes any fault.

The shard that a group makes has no layout: a machine's copy of it is its whole disk. This is true for a `Static` group's shard, and for the hold of a `Dynamic` group before its first declaration. The copy is damaged while any file on the disk holds a damaged sector, a crash lost a directory entry, or the disk failed. It is dirty while any file holds a write or a directory entry that is not synced. So a storage fault anywhere on that disk is a damage of the copy, and the engine judges it.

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
shard!("journal/orders", gone);                               // the shard is gone
```

Four rules hold:

1. **Each call is the whole truth for that name.** The last call wins and overwrites the topology, from any caller. Call `shard!` from the place that decides the members, so that a late call does not bring back an old set.
2. **The shard remembers its rule.** The first call gives `keep`. A later call without `keep` keeps the rule, and a call with it changes the rule. A first call with no rule is an error of the code under test: the run reports it as an `assert_always!` violation.
3. **A call lists only whole copies.** A machine that is still catching up is not a member yet. A machine wiped earlier counts as a copy again once a later call lists it.
4. **Members are addresses the simulator knows.** `members` and `next` take any iterator of items that convert into `Replica`: `&str`, `String`, `IpAddr` or `SocketAddr`. A plain IP (`"10.0.1.1"`) or an IP and a port (`"10.0.1.1:4500"`) both name the process at that IP.

With `next`, the shard is moving. Until a later call without `next`, the set `members` and the set `next` must both keep their copies.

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
- its machine has a **wipe** that is decided and has not landed yet.
- the copy is **empty**: a wipe landed. It stays lost until a `shard!` call lists the machine again.
- the copy is **damaged**, as read off the disk. That is a damaged byte in a region the process published for the shard (a `LayoutRegion` whose `shard` names it), a failed disk, or a lost directory entry of a published file. The copy is clean again once the bytes are rewritten, truncated, deleted or no longer published.
- its machine has a **crash** that is decided and the copy is **dirty**: a published byte of the shard, or the directory entry of a published file, is not synced. The crash may tear it.

A machine that is down with a time to come back keeps its copies. A reboot is a pause, not a loss.

The engine judges whole copies. A `stripe` in a `LayoutRegion` does not make the judgement finer: damage to one record of a copy costs the whole copy. That is conservative, and it is simple to reason about.

## The Rule

After a fault, every set of every shard on the target still keeps at least the copies its `Keep` needs. A fault that does not lower the count of a set costs that set nothing. So faults pile up for free on a copy that is already lost, and the engine waits for a repair before it takes another copy.

A fault that the code causes itself is recorded, not judged. A process that crashes itself (`SimContext::crash`, `SimContext::crash_self`) made that decision, so the engine counts it and never refuses it.

## How the Engine Chooses

Attrition does not draw a victim and ask. The engine lists what the rule allows and attrition draws from that list (see [Attrition](09-attrition.md)). For each candidate the engine answers an `Aim`:

| Field | Meaning |
|---|---|
| `faulted` | A copy the machine holds is lost already. More faults there cost nothing. |
| `moving` | The machine holds a copy of a shard in a move. |
| `cost` | `Free` (no shard loses a copy), `Copy` (a shard loses one and keeps room), `Edge` (a shard loses its last spare copy). |

These set the weights of the draw. Each seed draws how often it aims at the edge and how often it takes a quorum down by reboots (`Engine::quorums` lists the sets that reboots can take below their rule for a while). There is no setting: one seed lives near the limit, another far from it.

A storage fault still rolls at the I/O it lands on, because it needs that I/O. The engine judges that roll, as below.

The replicated fault patterns (`ReplicatedFaults`) still guard the published bytes that are in no shard, which the engine does not see. A wipe that would put such a pattern past its tolerance is left out of the list, like a wipe the rule refuses.

## What a Refusal Does

A refusal changes the fault. It never stops the run. Attrition meets few refusals, since it chooses from what the rule allows; scripted faults, hints and storage rolls meet them:

| Fault | When the engine refuses |
|---|---|
| Scripted wipe | It becomes a crash. |
| Crash | It becomes a kill that keeps the page cache: no crash physics, nothing unsynced is lost. |
| Graceful reboot, kill that keeps the page cache | Never judged: they lose nothing. |
| Hold-down (`FaultContext::crash`) | It becomes a restart in place. |
| `FaultContext::crash_for` | No crash. |
| Outage victim | That victim stays up. The others go down. |
| `hint!` reboot | The hint resolves and the process keeps running. |
| Storage fault | It does not land. |

A machine whose group leaves out `Reboot` takes none of the reboot forms, and a refused hold-down there does nothing. Its disk never fails either, because nothing would replace the disk. A machine the engine knows down (a stop, or a self-crash whose kill has not landed yet) takes no reboot of any form, so no restart brings a stopped machine back. A hold-down of a machine that is down with a time to come back is judged as a stop; a hold-down of a machine already stopped changes nothing.

A wiped machine counts as erased for the replicated fault patterns until a `shard!` call lists it again. A machine of a `Random` group is never listed, so its wipe counts for the rest of the run. A refused storage fault still makes its random draw, so the stream of a seed does not depend on the verdict.

## The Engine's Own Checks

The engine checks the run, and either check makes it red:

- **Never beyond the rule.** After every step, no set of a shard is below its rule. The copies are read off the disks at most every 100 ms of simulated time. A fault the engine admitted never puts a set there (the simulator stops a machine from writing once its crash is decided, so a copy cannot turn dirty and torn behind the engine's back). A fault the code causes itself (a self-crash, a retired process) is its own act: the engine records it and leaves out the shards that fault put below their rule on that machine, until they are back within it. What is left is damage that nobody judged, such as `corrupt_bytes_unjudged` past the rule or a direct world injection: `fault engine: no shard goes below its rule`.
- **It settles.** When the workloads are done and before `check()` runs, every shard is back within its rule, whatever put it below. The repair must happen in the quiet tail between the end of the chaos window and the end of the workloads, while the processes still run: `fault engine: every shard is back within its rule after the faults stop`. A copy the code stopped and never restarted fails it.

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
| `counts()` | `ShardCounts`: `declarations`, `moves_started`, `moves_done`, `no_rule`, `allowed` and `refused` per `Kind`, and `recorded`. |
| `slack(name)` | The copies the shard can still lose now, read fresh off the disks. |
| `reports()` | Each shard's `ShardReport` so far: `room` (time with room for 0, 1, 2+ losses), `admitted` and `waited` faults by kind. |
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

## A Map the Format Draws

The engine reads damage off the disk through the regions a process publishes. Moonpool keeps its fault coordinates simple: **a file plus a flat sector offset**. It does not know what a slot, a page or a header is. The format does, so the format draws the map.

`LayoutRegion` in `moonpool-core` is plain data: one named byte range of one file.

```rust
pub struct LayoutRegion {
    pub path: String,          // as the format opens it
    pub bytes: Range<u64>,
    pub kind: &'static str,    // the format's own label: "slot", "header"...
    pub stripe: Option<u64>,   // the replicated record these bytes hold
    pub shard: Option<String>, // the shard these bytes are a copy of
}
```

`kind` lets a harness weigh kinds differently. `stripe` is the key every replica's copy of a record shares, for the replicated fault patterns below. `shard` ties the bytes to a `shard!` declaration, so a damaged byte there costs that copy. A process publishes with `ctx.storage().publish_layout(&regions)`. On a machine that holds no copy of a group's shard, bytes that no region names take damage freely.

`moonpool-journal` is one such format. `Journal::regions()` returns every region a fault could hit, and `Journal::open_published(.., LayoutShard::Striped(shard))` and `Journal::create_published` publish them in a shard before each write. See [A Crash-Aware Journal](../part5-building-on-top/08-journal.md).

## Aiming Within the Rule

The engine says whether a fault may land. Two more tools shape where random faults land, and one breaks a byte on purpose.

**A fault focus** gives a weight to byte ranges of a process's files and a background weight to every other sector of that disk:

```rust
// Inside a process: aim this disk's faults at the journal's live regions.
let focus = FaultFocus::new()
    .background(0.1) // the zeros, barely
    .layout(&journal.regions(), |region| {
        if region.kind == Layout::RECORD { 8.0 } else { 4.0 }
    });
ctx.storage().focus_faults(focus)?;
```

Every family rolled per sector or per operation has its probability multiplied by the weight of the sectors it would hit. A weight of 0 makes a sector immune: a dirty sector of weight 0 falls back to the always-legal old-or-new crash resolution. Coins are rolled before the weight is consulted, so a weight never shifts the random stream. A weight never revives a family the configuration leaves at zero. `spot(path, bytes, weight)` adds one range by hand, and `clear_fault_focus()` removes the focus. A focus survives its process's crash and is cleared by a wipe. A process has one focus: a new one replaces the old, so put a zero spot in the same focus as the other weights, and set it again after a wipe.

**Replicated fault patterns** keep damage to one record inside `tolerance` failure domains at once. `.replicated_storage_faults(ReplicatedFaults::new(DomainLevel::Zone).group("node"))` draws one `FaultPattern` per group and seed: `Minority`, `Striped`, `Rolling` or `Spared` (fewer than two domains). A wiped copy that no `shard!` call lists again counts as damage in its domain for every record. A process still lost that way at the end of the run records a `replica_still_lost` sim fault. Failure domains come from the [`.cluster()`](27-process-groups.md) topology.

**Targeted injection** breaks a byte now. `FaultContext::durable_bytes(ip, path)` reads one replica's durable image with no draw and no simulated time, and `FaultContext::corrupt_bytes(ip, path, bytes)` damages exactly those bytes:

```rust
// Inside a FaultInjector: damage three bytes of the first replica only.
let first = &ctx.process_ips()[0];
let image = ctx.durable_bytes(first, "data")?;
let record = find_last_record(&image); // the format's own parsing
ctx.corrupt_bytes(first, "data", record.start..record.start + 3)?;
```

The engine judges this damage too. It is not placed on a machine whose group leaves out `Damage`, or when the rule refuses it. `SimWorld::corrupt_process_file_bytes(ip, path, bytes)` is the deliberate form that skips the engine, for a scenario whose outcome is known in advance. The path-global `SimWorld` methods (`corrupt_file`, `fail_file_with_eio`, `clear_file_eio`, `corrupt_durable_out_of_band`) are the test's own act too.

## Which One to Reach For

| You want | Use |
|----------|-----|
| A group that may lose a fixed share of its machines | `.faults(GroupFaults::Static(keep))` |
| Data that moves between machines | `.faults(GroupFaults::Dynamic)` and `shard!` at each change |
| A store that takes no storage fault at all | `.only(&[Kind::Reboot])` on its group |
| A run-wide family off | `storage_fault_mask` |
| A sector that must never break | `FaultFocus::spot(path, bytes, 0.0)` |
| Random faults where recovery has to look | `FaultFocus` with the format's `LayoutRegion`s |
| One record on one replica, broken now | `FaultContext::corrupt_bytes` after `durable_bytes` |

All of them compose. The engine judges first, the pattern vetoes, the focus weighs what remains, and a deliberate `SimWorld` injection skips them because the test owns its outcome.

# Testing the Fault Engine

<!-- toc -->

The fault engine decides which faults a run may take, and it says who is to blame when a shard goes below its rule. So what happens when the engine itself is wrong?

It fails in one of two ways, and only one of them is loud. An engine that admits too much breaks a system beyond its rule, and a correct program goes red. We then spend a day in the wrong code. An engine that refuses too much is worse, because nothing goes red. The faults that would find the next bug never land.

A real system is a poor judge of this. When a store of thousands of lines goes red, the store is the first suspect. We need programs with nothing to suspect. Moonpool has two.

## Every Order of Two Things

The first test has no simulation at all. The faults that real systems found in the engine had one shape: a fault that was admitted but not finished, then an act of the code before it finished. A wipe is decided, and a `shard!` call asks for that very copy. A disk error is admitted at the price of a crash, and the rule becomes stricter before the crash comes.

`crates/moonpool-sim/tests/fault_engine_orders.rs` runs every order of three such events, then 2,000 random orders of sixty. After each event it compares the engine with a small model of blame that shares no code with it: for each lost copy and each lost record, who lost it. One order of events that the two judge differently is a red test, with the events to read.

This test is fast and complete within its world, but its world has no disk. The engine reads copies off simulated files, and many of its mistakes are there.

## A Program With Nothing to Suspect

The second test is the campaign `sim-shards`. Six nodes hold the copies of up to three shards. Each copy is two files of sixteen records, declared with `record!`. A node reads every record on each turn and writes again what does not read. Some shards repair nothing: their nodes read a copy only when they open it, and refuse it when a record is gone, or when a sector where no record is does not read. In half of the seeds such a node also goes on with one slot of a record when the other one does not read, and never writes the bad one again. That slot can read right again at a later boot, with an old version, because some damage lasts only for a few boots (`FaultContext::corrupt_reads`). The node must then take the newer slot, and the run checks that no record of a good copy goes back. There is no network and no storage library, so the program is small enough to be sure that it is right.

The rest of the campaign is as bad as we can make it. The shards move, grow and shrink, and their rules change meanwhile. A move is called off while its new node still writes. Nodes crash themselves after a disk error, at once or later. Rot, crashes, wipes, torn writes, full disks and power loss run for thirty seconds, inside the rule. In some seeds they stop until every shard is whole again, and then a second window of faults starts ([Chaos in Moonpool](./07-chaos.md)). A cost that the engine forgot to end in the first window shows in the second.

```bash
nix develop --command cargo xtask sim run shards
```

Two judges read the run. The engine's own checks are the first. The second is the program: each node reports the records that it could not read, and no record may be unreadable on more members than the rule lets the set lose. This count comes from the bytes that the nodes read, and shares no code with the engine. **A red seed here is a fault of the engine or of the simulated disk.** Do not look for it in the program first.

Every pull request runs 100 seeds, and each night runs 3,000.

## How Do We Know It Would Turn Red?

A green campaign proves little on its own. A must-reach mark shows that a branch ran, but not that anyone judged it. So we ask the campaign a harder question: take out one fix of the engine, and count the red seeds. We counted these with one window of faults in each seed.

| Rule taken out | What the engine then does wrong | Red seeds of 1,000 |
|---|---|---|
| Damage costs the copy of a machine that no `shard!` call has named yet ([#747](https://github.com/PierreZ/moonpool/pull/747)) | It damages records there for free, and the machine then joins a set without them | 7 |
| A lost name keeps the shards that it belonged to ([#747](https://github.com/PierreZ/moonpool/pull/747)) | A lost file or directory costs none of its shards | 5 |
| A stricter rule changes the price of a crash that is already paid ([#752](https://github.com/PierreZ/moonpool/pull/752)) | The crash lands, although the new rule needs the copy | 7 |
| Nothing that a process writes after its kill is decided reaches the disk ([#757](https://github.com/PierreZ/moonpool/pull/757)) | Those writes cost a copy that no fault paid for | 83 |
| A record with no good location costs the whole copy, when the store repairs nothing | It takes one copy after the other, and thinks that all are there | 169 |
| A store that the code gave up ends the cost of its lost names ([#856](https://github.com/PierreZ/moonpool/pull/856)) | A name that is gone for good still costs a copy | 0 |
| A copy that a store refused stays lost when the disk serves its bytes right again ([#919](https://github.com/PierreZ/moonpool/issues/919)) | It counts on a copy that nobody holds | 0 |

Read the small numbers with care. The rule on a store that the code gave up was found by this very campaign, and its fault shows in about one seed of some thousands. The unit test of that fix is what guards it, not the 100 seeds of a pull request. The last rule needs a store that keeps a refused copy on its disk for a while. The nodes here write a new copy at once, so a unit test guards this rule too.

The other direction matters as well: does the campaign catch a wrong *store*? Let a node take the first sound slot, not the newer one, and 99 of 400 seeds are red. When the bytes never read right again, the same wrong node passes all 400.

A rule that leaves every seed green when it is gone is a finding about the campaign. This table had two more zeros at first. For #757, the program never asked for a second kill in the tick of the first one, and the engine reads the disks only then. We added that act, and the count went from 0 to 83. The other zero was our own mistake: two rules cover each other for a store that repairs nothing, so taking out one of them proves nothing.

Do the same when you change the engine. Take your change out, run the campaign, and expect red. A new unit test needs the same check, because a test can pass for a reason that has nothing to do with the fix.

## When a Seed Is Red

1. Replay the seed alone: `cargo run --release -p moonpool-sim-examples --bin sim-shards -- --seed <seed>`.
2. Find the first copy that the two judges see differently.
3. Read the price of the last fault that the engine admitted on that machine, at the moment it admitted it.
4. Compare that price with the bytes on the disk when the fault landed.

Most faults of the engine are a price that was right at one moment and wrong at the other. The rules it must follow are in [Shards and the Fault Engine](./33-aimed-faults.md), and [Debugging a Failing Seed](./20-debugging.md) has the tools.

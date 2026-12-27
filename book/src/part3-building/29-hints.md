# hint!: Naming Fault Sites

<!-- toc -->

## The Code Names a Moment, the Simulator Decides

Attrition reboots a process wherever a task happens to yield. Volume alone rarely lands a reboot on the one await that matters: the batch is synced, the acknowledgements are not sent yet. That edge is one await wide. The code knows where it is. The simulator does not.

FoundationDB's server code solves this with `if (buggify()) throw please_reboot()`, and its simulated worker turns the throw into a reboot. The site is precise, and the site chooses the fault. Moonpool keeps the precision and moves the choice: **the code names a moment. It never names a fault.**

```rust
use moonpool_buggify::hint;

storage.sync().await?;
hint!("batch durable, not sent").await;
send(messages).await;
```

The label is a human string and a coverage bucket. It carries no semantics the simulator acts on. The simulator strikes the **calling process** if the seed's chaos allows it. Today every strike is a reboot, the one fault that tests a storage moment and a network moment alike: it loses the unsynced bytes and the unsent messages at once.

## A No-Op in Production

`hint!` expands to a disruptive buggify site (`buggify_fault_internal`) with a label. Outside a simulation, buggify is disabled, so the site draws nothing, asks no one, and the returned future is ready at once. The cost is one thread-local read. `moonpool-buggify` has zero dependencies, so the same code ships to production and to `wasm32`. This is the rule from [Same Code in Production and Simulation](../part2-foundations/12-same-code.md): no `SimMachine`, no test-only hook, one binary.

## What a Strike Looks Like

`hint!` returns a `Hinted` future. The decision is taken when `hint!` is called, not when the future is polled. `Hinted::strike()` reports it as a `Strike`:

| `Strike` | Meaning | The future |
|----------|---------|------------|
| `None` | No fault fits, the seed's chaos forbids one, or the caller is no process. | Ready at once. |
| `Struck` | A fault the caller survives. Reserved for storage and network strikes. | Ready at once. |
| `Killed` | The calling process is killed. | Pending forever. |

On `Killed` the kill is scheduled one scheduler tick away through the same `ProcessForceKill` event a fault injector uses. The process's tasks abort, its connections reset, and every write not yet synced resolves by the disk's crash physics. Nothing after the `.await` runs. That is why the macro is `#[must_use]`: a hint you do not await lets the code after the moment run on a process that is already dead.

The simulator finds the process through the task being polled: every task carries the process that spawned it, across `spawn_task`. A hint from a workload, an injector or the driver has no owner, so the sink answers `None` and the hint resolves.

## Three Checks

Three checks stand between a hint and a reboot. None of them commands.

**1. The site.** A hint is a buggify location. It is activated once per run at the runner's 50%, and it fires per call at a low rate: `hint::POINT_PROB` (5%) for `hint!("label")`, or a literal at the site for `hint!("label", 0.2)`. A site at rate `1.0` is a per-seed scenario: activation is the draw. The location is keyed by the label, not by `file:line`, so a harness that needs the moment on one seed forces it with `moonpool_sim::set_activation("journal commit: records written, not synced", true)`, as for a [`buggify_named!`](08-buggify.md) point. Keep each label unique: two sites with one label share one activation. Once the chaos window closes the site is silent, like every `buggify_fault_with_prob!` point, and the runner removes the sink. The rate is a literal next to the moment it describes, never a knob.

**2. The seed's chaos.** The `HintSink` hands the decision to the seed's first `Chaos::Attrition` regime. No regime? No strike. The regime's reboot-kind weights pick graceful, crash or crash-and-wipe, and a graceful draw becomes a crash: the hinting task never resumes, so a graceful drain would let the moment pass with no crash. Its recovery delay applies. A seed whose swarm drew the never-reboot regime (every weight at zero) never reboots on a hint either. Register attrition with `ChaosMode::Swarm` and the hints follow the same per-seed subset as the timed reboots. The hinting process alone is rebooted, whatever the regime's failure scope.

**3. The fault engine.** The reboot goes to the [fault engine](33-aimed-faults.md), as a timed reboot does. The engine knows the shards the code declared with `shard!`, and it allows no fault that would leave a shard with fewer copies than its `Keep` needs. The hinting process takes the strongest kind, from the drawn one down, that the rule allows: a wipe, else a crash, else a kill that keeps the page cache. A process whose group leaves out `Kind::Reboot` is not rebooted, and the hint resolves.

Why is this the right place for a budget? A hint fires at the worst moment by design: inside a commit, with bytes not synced. The engine counts a crash there as a lost copy, because the crash may tear those bytes. On three replicas with `Keep::Majority`, a hint may cut one replica mid-commit, and a second hint on another replica at the same time gets a kill that keeps the page cache. No harness ledger is needed.

The chain costs nothing until a site fires. Every draw (activation, firing, kind, delay) goes through the one simulation stream from inside the call, so a hinted reboot replays exactly, and the engine draws nothing. `crates/moonpool-sim/tests/hint.rs` runs the chain under `check_determinism`.

## Where to Put a Hint

A hint is worth placing where an environmental fault changes what the next boot finds. Two shapes cover most of them:

- **After a sync, before a send.** The data is durable, and no peer knows. A reboot here leaves the peers unaware of what this process holds.
- **After a write, before its sync.** The data is staged, not durable. A reboot here tears the write, and recovery must cope with a partial record.

Other good moments: a promise committed before its acknowledgement leaves, a prepare sent before its reply is handled, a metainfo update staged behind a synced batch. A bad moment is a hot path with no state at stake: the site fires often and finds nothing.

A hint is **not** for a decision of the code. Skipping a resend, shrinking a batch, taking a rare branch: those need no environment, so they are plain `buggify!` sites. Nothing is both.

## A Worked Example: moonpool-journal

`moonpool-journal` ships three hints inside its batched commit protocol (`crates/moonpool-journal/src/journal.rs`). The journal depends on `moonpool-core`, `moonpool-assertions` and `moonpool-buggify` only, so every user of the journal gets these power cuts with no code of its own.

```rust
segment.write(batch.entry_at, &batch.entries).await?;
// A power loss here tears entries no record points at yet.
moonpool_buggify::hint!("journal commit: entries written, not synced", COMMIT_HINT_PROB).await;
segment.write(batch.persist_at, &batch.records).await?;
// A power loss here may tear the records, rebuild them from their
// entries, or leave the last batch ambiguous.
moonpool_buggify::hint!("journal commit: records written, not synced", COMMIT_HINT_PROB).await;
segment.sync().await?;
if let Some(meta) = meta {
    // The batch is durable and the metainfo still names the old one.
    moonpool_buggify::hint!("journal commit: batch synced, metainfo stale", COMMIT_HINT_PROB).await;
    meta_file.update(meta).await?;
}
```

`COMMIT_HINT_PROB` is 0.25, the buggify default, not the 5% of a hot-path point: a commit is short, and a cut inside it is the case its recovery exists for. Each of the three moments maps to a recovery path the journal must take: a torn record, a record rebuilt from its entry, an ambiguous last batch. The ordered protocol writes each log with one durable write (`write_at_durable`), so its two write-then-sync windows sit inside one call each. The simulated storage names them itself, with `hint!("storage: durable write landed, not synced", 0.25)` between the write and the sync it models. A system that runs the journal on several replicas declares them with `shard!`, the fault engine keeps each cut survivable, and the journal never knows. [A Crash-Aware Journal](../part5-building-on-top/08-journal.md) follows those recoveries.

## What a Hint Is Not

A hint cannot aim at another process. The fleet killer, the rack outage and the scripted crash stay on the harness side, as [outages](30-outages.md) and [custom injectors](31-custom-faults.md). A process that must crash at an exact point of its own protocol, with no chaos regime in the way, uses `SimContext::crash_self` instead. That is a command, not a hint, and it is covered with the outages.

The design note behind this API weighed a named fault ("reboot me"), a weakness taxonomy and a resource-scoped statement, and rejected all three: each tells the simulator something it already owns, or lets production code choose a fault. A labelled moment is the smallest thing the code must say.

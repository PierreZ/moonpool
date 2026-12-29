# moonpool-sim-examples

Runnable simulations that double as the book's worked examples and as CI's
end-to-end gate. Each is a library module (`src/<name>.rs`) with a thin binary
under `src/bin/sim/<name>.rs`: it gives the builder of each run, and what the
run must reach, to `moonpool_sim::campaign::main`, which owns the flags, the
report and the exit code.
Plumbing every example would otherwise repeat (error wrapping, shutdown
racing, the attrition preset, the exploration report) lives in
`support.rs`; it is not part of what any example demonstrates.

| Module | Shows |
|---|---|
| `maze.rs` | frontier exploration through nested low-probability gates |
| `dungeon` (re-exported from `moonpool-wasm-demo/src/dungeon.rs`, where the site explores it in a browser) | forked-worker exploration and the reference operation-alphabet swarm (`swarm_enabled_actions`, `pick_action_index`) |
| `axum_web/` | an unmodified axum/hyper HTTP/1 service over simulated TCP; the two small adapters it needs (`hyper_io.rs`, `tower_adapter.rs`) live in the example. hyper is not deterministic: example only, not a supported integration |
| `metrics_service.rs` | application metrics through `.metrics_factory()` / `.metric()` |
| `topology.rs` | failure domains with `.cluster(LocalityConfig, ..)` and machine-scoped attrition |
| `journal.rs` | a storage engine (`moonpool-journal`) on the simulated disk under crash attrition and `Chaos::Storage(Random)` with a `storage_fault_mask`, with a ledger in the `StateHandle` that outlives reboots; two runs, a faulty disk (damage must be reported) and an honest disk (no damage may be reported); `journal_chain.rs` runs the same node with a hash-chain writer on both disks; `journal_edges.rs` holds the edge inputs (refused batches, odd floors, metainfo, positions, reads and budgets) that each run of the random writer must send |
| `versioned.rs` | `moonpool-versioned` (a multiversion store) with `moonpool-journal` as its log: batches go to the journal keyed by version, then to the store; commits, horizon moves and journal truncation to `replay_from()`; reads at random versions of the window against a ledger of every version; a faulty disk (damage reported, then a rebuild with `create_at` from the ledger) and an honest disk (no damage, no fall back) |
| `helix.rs` | the helical damage of TigerBeetle on `moonpool-journal`: three nodes declare their records with `record!` under `GroupFaults::Dynamic`, `HelixStrike` rots records chosen from `record_copies`, the engine keeps each record within its majority, so every node holds a damaged record at once and no record is damaged on two; must-reach marks and a floor on the share of seeds that reach the helix |
| `shards.rs` | a self-test of the fault engine: six nodes with a small store of their own (no journal, no network), each record at two locations declared with `record!`, up to three shards with their own `Keep` under `GroupFaults::Dynamic`, which move, grow, shrink, change their rule, repair their damage or refuse a damaged copy, and answer a disk error in several ways, in one window of faults or two; must-reach marks for each special branch of the engine. The program is right by construction, so a red seed is a fault of the engine or of the simulated disk; a count by the nodes alone judges the rule a second time |

## Adding an example

Three registrations, in one change, or CI never runs it:

1. the module and its `[[bin]]` in this crate (`src/bin/sim/<name>.rs`, named
   `sim-<name>`);
2. `SIM_BINARIES` in `crates/xtask/src/main.rs` (the sancov whitelist names the
   crate with underscores);
3. the `sim` matrix in `.github/workflows/rust.yml`.

Seeds, runs, threads and the canary are flags of `campaign::main`:
`cargo xtask sim run <name> -- --help` lists them. A builder gives only the
defaults that CI runs. An example
should be reference-quality: factory-created workloads, every assertion
message stable, a `sometimes` for each outcome it claims to reach, and a
comment above every buggify site saying why that boundary.

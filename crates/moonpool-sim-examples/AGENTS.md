# moonpool-sim-examples

Runnable simulations that double as the book's worked examples and as CI's
end-to-end gate. Each is a library module (`src/<name>.rs`) with a thin binary
under `src/bin/sim/<name>.rs` that wires the builder, prints the report and
exits non-zero when `seeds_failing` is non-empty.
Plumbing every example would otherwise repeat (error wrapping, shutdown
racing, the attrition preset, the binaries' report-and-exit) lives in
`support.rs`; it is not part of what any example demonstrates.

| Module | Shows |
|---|---|
| `maze.rs` | frontier exploration through nested low-probability gates |
| `dungeon` (re-exported from `moonpool-wasm-demo/src/dungeon.rs`, where the site explores it in a browser) | forked-worker exploration and the reference operation-alphabet swarm (`swarm_enabled_actions`, `pick_action_index`) |
| `axum_web/` | an unmodified axum/hyper HTTP/1 service over simulated TCP; the two small adapters it needs (`hyper_io.rs`, `tower_adapter.rs`) live in the example. hyper is not deterministic: example only, not a supported integration |
| `metrics_service.rs` | application metrics through `.metrics_factory()` / `.metric()` |
| `topology.rs` | failure domains with `.cluster(LocalityConfig, ..)` and machine-scoped attrition |
| `journal.rs` | a storage engine (`moonpool-journal`) on the simulated disk under crash attrition and `Chaos::Storage(Random)` with a `storage_fault_mask`, with a ledger in the `StateHandle` that outlives reboots; two runs, a faulty disk (damage must be reported) and an honest disk (no damage may be reported); `journal_chain.rs` runs the same node with a hash-chain writer on both disks; `journal_edges.rs` holds the edge inputs (refused batches, odd floors, metainfo, positions, reads and budgets) that each run of the random writer must send |

## Adding an example

Three registrations, in one change, or CI never runs it:

1. the module and its `[[bin]]` in this crate (`src/bin/sim/<name>.rs`, named
   `sim-<name>`);
2. `SIM_BINARIES` in `crates/xtask/src/main.rs` (the sancov whitelist names the
   crate with underscores);
3. the `sim` matrix in `.github/workflows/rust.yml`.

Verbosity is `init_sim_tracing(Level)` in `main`; seeds and iteration counts
are builder calls, not CLI flags (`cargo xtask sim run <name>` passes anything
after `--` to the binary, but no example parses arguments today). The one
exception is `sim-journal`: `JOURNAL_SIM_SEEDS` raises its seed count for the
nightly workflow and `JOURNAL_SIM_SEED` replays one seed. An example
should be reference-quality: factory-created workloads, every assertion
message stable, a `sometimes` for each outcome it claims to reach, and a
comment above every buggify site saying why that boundary.

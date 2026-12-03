# moonpool-wasm-demo

The run engine of the website: `run(config)` runs one seed of the small
system of the site (a transfer of money, `src/transfer.rs`) and returns the
run as JSON (`Run` in `src/engine.rs`, versioned by `MODEL`). Every live run of
the site is this engine, compiled to wasm and loaded in a Web Worker. Built and
staged in `website/site/public/wasm-demo/pkg/` by
`website/site/scripts/build-wasm-demo.sh`: `cargo build --target
wasm32-unknown-unknown` then `wasm-bindgen` to generate the JS glue.

- The system: one bank process (`Bank`) with a ledger file, one 512-byte
  sector per applied transfer, synced before the reply; one customer workload
  (`Customer`) that pays from Alice and sends a transfer again, with the same
  id, when no reply comes. The bank emits `ledger_written` and
  `ledger_synced` per sector. Its two `hint!` sites are between the write and
  the sync, and between the sync and the reply; a `buggify!` drops a reply.
  The pages of the site read these lines (`website/site/src/pages/search/`):
  a marker that is gone fails the site build.
- The invariant (`LedgerInvariant`, rule `OncePerTransfer`): no transfer is
  paid two times. It counts the payments by transfer id from
  `transfer_applied`, and starts again at each `bank_boot` from the ids that
  the bank read from its file (the `ledger` field), because a crash can keep
  a record that the bank never reported and can lose one that was not
  durable.
- The planted bug (`bug: true`): the bank ignores the id of a transfer. It
  breaks the invariant on about half of the seeds with the default chaos, and
  no seed fails with it off. Measure again with
  `SEEDS=2000 cargo test -p moonpool-wasm-demo --test engine -- --ignored`
  after a change to the scenario: "no seed fails with the bug off" is the
  figure that must hold.
- `tests/site_runs.rs` records the runs of each page in
  `website/site/src/runs/`. A change to what a run does makes that test fail
  once and write the files again: commit them. The seed of a recorded run is
  never typed: the test takes the first seed whose run tells the story of the
  page (for the home page: a reply is lost first, the transfer goes again,
  and Alice pays two times), and records the same seed without the bug.
- `scripts/check-site-wasm.sh <seed>...` (repository root) proves that one
  config gives the same JSON natively (`--bin site-run`) and on wasm32 under
  node.
- `src/dungeon.rs` is the dungeon of the `sim-dungeon-explore` example
  (`moonpool-sim-examples` re-exports it). Its `record` module keeps what each
  run did (floors, keys, the end, and for one replayed timeline the floor
  maps) on the `rng_draws` axis. `src/explore.rs` runs the explorer on it in
  process, the mode it has on wasm32 where there is no fork (wasm exports
  `explore` and `timeline`; `explore` calls `globalThis.dungeonProgress`).
  `tests/dungeon.rs` checks the tree for any seed and writes
  `website/site/src/runs/dungeon.json` and, for its farthest timeline,
  `website/site/src/runs/dungeon-timeline.json`. With `forks: false` in the
  config, `explore` runs no explorer: the same count of runs as plain seeds
  (`dungeon-seeds.json`), which the page compares with the exploration.
- `coverage` (`src/coverage.rs`, wasm export `coverage`) runs seeds until the
  checks of `transfer::CHECKS` are stable. Keep `CHECKS` in step with the
  `assert_sometimes!` / `assert_reachable!` sites of `src/transfer.rs`: a test
  compares them.
- `find` (`src/strike.rs`, wasm export `find`) runs seeds with one fault
  family on until the simulator records that the fault struck, and returns
  that run. `STRIKES` lists the faults that the transfer can show (the
  family, and the `SimFaultEvent` that proves the strike: its kind, and a
  field when other causes record the same kind, as a crash that damages no
  sector); the fault
  catalogue of the site puts a button on their cards. `tests/strike.rs`
  has the control: with the family off, no seed shows the proof. It
  fails when a fault of the list does not strike in the first 1000 seeds:
  then the scenario changed, and the fault leaves the list or the scenario
  gets it back. A family is in the list only when the simulator records
  its strike as an event.
- `forks` (`src/forks.rs`, wasm export `forks`) runs the explorer on the
  transfer with the planted bug, in process, and returns the tree of its
  timelines for one seed: each line with its recipe, its parent, the draw of
  its fork, the discovery of its parent there (`cause`, only when one discovery is at that draw), and `bug`, the first line that fails when its parent did not
  (never when the root fails). With `search` in the config it explores the
  next seeds and stops at the first one that tells the story of the page:
  the first run passes and the bug is two forks deep or more.
  `tests/forks.rs` checks, for any seed, that the engine runs each line
  again from its recipe with the same end (fails or passes), and writes
  `website/site/src/runs/forks.json`.
- `--bin sim-transfer` is the same system as an example simulation
  (`cargo xtask sim run transfer`, with `check_determinism`).
- A config can narrow the chaos: `network_faults` and `storage_faults` keep
  only the named families (`NETWORK_FAULTS`, `STORAGE_FAULTS` in
  `src/engine.rs`; an unknown name is refused).
- The customer emits `call_timed_out` when a call waited to the end of its
  timeout (`TimeError::Elapsed`), not when the simulator ended the timer.
- A change to a field of `Run` that the player reads
  (`website/site/public/run-model.js`) bumps `MODEL` and updates the player.

## The wasm-bindgen version coupling

`wasm-bindgen` (the crate) and `wasm-bindgen-cli` (the binary that post-processes
the `.wasm`) **must share the exact same bindgen schema version**. A mismatch
fails the build with an opaque error:

```
rust Wasm file schema version: 0.2.X
   this binary schema version: 0.2.Y
```

The two versions come from two different places:
- **crate**: pinned in `Cargo.toml` → `wasm-bindgen = "=0.2.130"` (wasm32 target only)
- **CLI**: provided by the flake from nixpkgs (`flake.nix` → `wasm-bindgen-cli`)

To stop them drifting:
- dependabot is told to `ignore: wasm-bindgen*` (`.github/dependabot.yml`) so it
  can't bump the crate past the flake's CLI.
- The `website` job in `.github/workflows/rust.yml` builds the demo on every PR, so
  a mismatch is caught before merge (not only on the `pages.yml` deploy).

## How to bump wasm-bindgen

The CLI is the constrained side (we use whatever nixpkgs ships). Bump it first,
then match the crate to it:

```bash
# 1. Move nixpkgs (and the CLI it provides) forward
nix flake update nixpkgs

# 2. Read the CLI version nixpkgs now provides
nix develop --command wasm-bindgen --version    # e.g. "wasm-bindgen 0.2.130"

# 3. Pin the crate to that exact version in Cargo.toml
#    [target.'cfg(target_arch = "wasm32")'.dependencies]
#    wasm-bindgen = "=<that version>"

# 4. Verify the demo builds end to end
nix develop --command website/site/scripts/build-wasm-demo.sh
```

Commit `flake.lock` + `Cargo.toml` together. Update the version mentioned in the
comments in `Cargo.toml`, `flake.nix`, and this file.

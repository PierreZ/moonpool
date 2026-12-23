# Running Simulation Binaries with xtask

<!-- toc -->

Simulation binaries are long campaigns that do not belong in `cargo nextest`. The `xtask` crate runs them with LLVM sanitizer coverage so that `UntilCoverageStable` judges saturation on real code edges. `.cargo/config.toml` defines the alias: `xtask = "run --package xtask --"`.

## Commands

| Command | Effect |
|---------|--------|
| `cargo xtask sim list [filter...]` | Print the display names of the registered binaries, filtered by substring. |
| `cargo xtask sim run <filter...> [-- <args...>]` | Build and run every binary whose name contains a filter. Arguments after `--` go to the binary. |
| `cargo xtask sim run-all` | Run every registered binary in order. |

A filter matches the binary name as a substring. `cargo xtask sim run rpc` runs all seven RPC campaigns. Display names drop the `sim-` prefix, so `maze` and `sim-maze-explore` both match. Each binary prints its own report; xtask prints `--- name ---` around it, the elapsed time, and a summary of how many passed and failed. The command exits non-zero when any binary fails.

Inside the Nix shell the command is `nix develop --command cargo xtask sim run maze`.

## Registered Binaries

| Display name | Package | `SANCOV_CRATES` | `opt-level` |
|--------------|---------|-----------------|-------------|
| `maze-explore`, `axum-web`, `metrics-service`, `topology`, `operator` | `moonpool-sim-examples` | `moonpool_sim_examples` | 0 |
| `dungeon-explore`, `shards` | `moonpool-sim-examples` | `moonpool_sim_examples` | 1 |
| `frontier-explore` | `moonpool-explorer` | `moonpool_explorer` | 0 |
| `journal`, `helix` | `moonpool-sim-examples` | `moonpool_sim_examples,moonpool_journal` | 1 |
| `transfer` | `moonpool-wasm-demo` | none | 0 |
| `rpc-foundations`, `rpc-delivery`, `rpc-interfaces`, `rpc-streams`, `rpc-security`, `rpc-tls`, `rpc-qualification` | `moonpool-rpc-sim` | `moonpool_rpc,moonpool_rpc_sim` | 1 |

The list is the `SIM_BINARIES` constant in `crates/xtask/src/main.rs`.

## What xtask Runs

For each binary, xtask executes from the workspace root:

```text
SANCOV_CRATES=<crates> cargo run --package <pkg> --bin <name> --target-dir target/sancov/<crates> [-- <args>]
```

Two details matter:

1. **A target directory per crate set.** `SANCOV_CRATES` is not part of cargo's fingerprint. In a shared directory, cargo would serve a crate built with the instrumentation of the previous binary, or with none. So each set of instrumented crates builds in its own `target/sancov/<crates>`.
2. **The RUSTC_WRAPPER.** The Nix shell exports `RUSTC_WRAPPER=scripts/sancov-rustc.sh`. The wrapper reads `SANCOV_CRATES` and adds, for the listed crates only, `-Cpasses=sancov-module -Cllvm-args=-sanitizer-coverage-level=3 -Cllvm-args=-sanitizer-coverage-inline-8bit-counters -Ccodegen-units=1`. It never instruments build scripts or proc macros. With `SANCOV_CRATES` unset it passes through to rustc unchanged.

A campaign that simulates for minutes is marked `.optimized()`: xtask builds it with `CARGO_PROFILE_DEV_OPT_LEVEL=1`. The build takes about a minute longer and the seeds run several times faster. Debug assertions and overflow checks stay on, and a seed gives the same run. LLVM merges branches, so the instrumented edge count is lower than at level 0.

Only the crates in `SANCOV_CRATES` get counters. Instrument the crate under test and the library whose branches the campaign exercises (`moonpool_journal` for the journal campaign), not the whole framework. More instrumented edges make the plateau slower to reach.

## What Coverage Changes

With counters present, `moonpool_explorer::sancov_is_available()` is true and the runner uses `SaturationSignal::CodeCoverage`: edges covered per seed, cumulative, judged against `plateau_seeds`. Without counters it falls back to `SaturationSignal::AssertionCoverage`. The report shows which one it used, with `edges_covered` and `edges_total` in `report.saturation`. Under exploration, `ExplorationReport` carries `sancov_edges_total` and `sancov_edges_covered`, and `code_coverage_edges` merges every worker's counters into one history map. Coverage is the plateau signal, and a weak guide: a run whose only novelty is new edges gets one low-priority child, branched in the middle of its last replay segment (`edge_expansions`). An assertion discovery always anchors the full expansion.

Without the wrapper (plain `cargo run`), the binary still runs. It only loses the code-coverage signal.

## Adding a Binary

1. Add a `[[bin]]` named `sim-<name>` to the package, with its `main` calling [`campaign::main`](../part3-building/05-running.md#two-ways-to-run), which reads the flags, prints the reports and gives the exit code.
2. Add a `SimBinary` entry to `SIM_BINARIES` in `crates/xtask/src/main.rs`: `SimBinary::example("sim-<name>")` for `moonpool-sim-examples`, `SimBinary::rpc(..)` for `moonpool-rpc-sim`, or `SimBinary::new(name, package, sancov_crates)` otherwise. Add `.optimized()` when its seeds take minutes.
3. Make one entry of the `sim` matrix in `.github/workflows/rust.yml` run it: add the name to the `binaries` of a job that shares its build, or add an entry. A test of xtask fails when a binary runs in no job or in two.
4. Run `cargo xtask sim list <name>` and `cargo xtask sim run <name>` once locally.

A binary that needs a flag (a seed, a mode) reads it from `std::env::args()` and gets it through `cargo xtask sim run <name> -- <flag>`.

## In CI

The `sim` job runs `nix develop --command cargo xtask sim run <binaries>` for each entry of its matrix, with `fail-fast: false`, and uploads the log on failure. The short example campaigns share one entry and the RPC campaigns share another, because each entry pays for its own build. xtask runs every binary of an entry even when one fails, and its summary names the failures. The `macos` job runs `cargo xtask sim run frontier-explore` as well, because the explorer's `fork`, `waitpid` and `MAP_SHARED` usage and the Mach-O sancov sections must keep working on Darwin. Each night, `.github/workflows/nightly-sim.yml` runs the journal, helix and shards campaigns on many more seeds.

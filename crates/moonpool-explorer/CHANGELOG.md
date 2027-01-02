# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.10.0] - 2027-01-02

### 🐛 Bug Fixes

- **moonpool-explorer**: Continue from the best way to a state ([#1030](https://github.com/PierreZ/moonpool/pull/1030))
- **moonpool-explorer,moonpool-sim**: Small faults of the explorer, the assertions and the docs ([#832](https://github.com/PierreZ/moonpool/pull/832))

### 📦 Other

- Declare the minimum Rust version, 1.98 ([#794](https://github.com/PierreZ/moonpool/pull/794))


## [0.9.0] - 2026-12-08

### 🚀 Features

- **website**: Restart the site from zero: a tour of five pages, the faults, Docs ([#587](https://github.com/PierreZ/moonpool/pull/587))
- **website**: Sections for the technology, the fault catalogue, seeds against forks ([#580](https://github.com/PierreZ/moonpool/pull/580))
- **moonpool-wasm-demo**: Explore the dungeon in the browser ([#578](https://github.com/PierreZ/moonpool/pull/578))
- **site**: Technique pages, playground, extras and the finished site ([#425](https://github.com/PierreZ/moonpool/pull/425))
- **moonpool-explorer**: A run with new sancov edges earns one expansion ([#402](https://github.com/PierreZ/moonpool/pull/402))
- **moonpool-sim**: SimulationBuilder::run returns Result
- **explorer**: Strengthen semantic guidance ([#168](https://github.com/PierreZ/moonpool/pull/168))

### 🐛 Bug Fixes

- **moonpool-explorer**: Keep a panicking worker inside its own process ([#493](https://github.com/PierreZ/moonpool/pull/493))
- **moonpool-explorer**: Bound, own and clean up forked workers
- **moonpool-assertions**: Unsigned quality ordering and loud bucket overflow
- **moonpool-explorer**: Merge sancov counter ranges independent of registration order
- **moonpool-assertions**: Report slot table overflow ([#180](https://github.com/PierreZ/moonpool/pull/180))
- **moonpool-sim**: Make replay lifecycle ordering deterministic ([#172](https://github.com/PierreZ/moonpool/pull/172))
- **explorer**: Enforce reproducible exploration lifecycles

### 📚 Documentation

- Rewrite the README, the book and the crate docs for every feature
- **moonpool-explorer**: Correct the sancov lifecycle and cleanup docs

### 🚜 Refactor

- **moonpool-explorer**: Pick the anchor with the journal's retention key
- Simplify and factorize every crate ([#274](https://github.com/PierreZ/moonpool/pull/274))
- Delete dead surface, stop the RNG rewind on restart, make numeric casts safe ([#200](https://github.com/PierreZ/moonpool/pull/200))
- Simplify retained crate internals
- Move rust crates under crates

### 📦 Other

- Bump flake and Rust 1.100.0; pass clippy pedantic with no allows ([#557](https://github.com/PierreZ/moonpool/pull/557))
- **moonpool-explorer**: Name the README in the manifest
- Close packaging metadata gaps across the publishable crates
- One shared random stream, plus a madsim-style determinism canary ([#201](https://github.com/PierreZ/moonpool/pull/201))


## [0.8.0] - 2026-07-09

### 🚀 Features

- **moonpool-sim**: Consolidate stop conditions into UntilCoverageStable ([#135](https://github.com/PierreZ/moonpool/pull/135))

### 🚜 Refactor

- **explorer**: Use slices for coverage bitmap ops
- **moonpool-explorer**: Extract assertion accounting into moonpool-assertions


## [0.7.0] - 2026-06-05

### 🚜 Refactor

- **explorer**: Tighten fork/wait paths in split_on_discovery
- **explorer**: Merge duplicate COVERAGE_BITMAP_PTR lookups in assertion_split
- **explorer**: De-duplicate msg_hash via assertion_slots re-use

### 🎨 Styling

- Fix clippy warnings for Rust 1.92

### ⚙️ Miscellaneous Tasks

- **workspace**: Enable clippy pedantic and fix all warnings
- **explorer**: Strip enumerated step comments in prepare_next_seed and init


## [0.6.0] - 2026-03-28

### 🐛 Bug Fixes

- **moonpool-explorer**: Add Safety documentation to unsafe code blocks ([#60](https://github.com/PierreZ/moonpool/pull/60))
- Replace Result<T, String> with domain error enums (C-GOOD-ERR) ([#58](https://github.com/PierreZ/moonpool/pull/58))
- Rename get_ prefixed getters to follow C-GETTER convention

### ⚙️ Miscellaneous Tasks

- Prepare release metadata and align book with codebase


## [0.5.0] - 2026-03-09

### 🚀 Features

- Move simulation tests to per-crate binary targets for sancov compatibility
- **moonpool-explorer**: Add sancov edge coverage to stats and reporting
- **moonpool-explorer**: Wire sancov into fork loop for code-edge coverage signals
- **moonpool-explorer**: Add SANCOV_CRATES build infrastructure for selective sancov instrumentation
- **moonpool-explorer**: Add sancov.rs core module for LLVM inline-8bit-counters

### 🐛 Bug Fixes

- **sim,explorer**: Fix TOCTOU race causing duplicate assertion slots
- **sim,explorer**: Fix duplicate assertion slots and false "was never reached" violations

### 📚 Documentation

- **moonpool-explorer**: Add comprehensive rustdoc to sancov.rs


## [0.4.0] - 2026-02-19

### 🚀 Features

- **moonpool-sim**: Enrich simulation report with detailed assertions, buckets, and per-seed metrics
- **moonpool-explorer**: Add coverage-preserving multi-seed exploration
- **moonpool-explorer**: Add multi-core parallel exploration via sliding window fork loop
- **moonpool**: Backport Antithesis assertion suite — 14 macros, rich shared-memory slots
- **moonpool-explorer**: Add EachBucket infrastructure for assert_sometimes_each!
- **moonpool-explorer**: Add adaptive forking, 3-level energy budgets, and exploration report
- **moonpool-explorer**: Add fork-based multiverse exploration crate

### 🐛 Bug Fixes

- **moonpool-explorer**: Set coverage bitmap in assert_sometimes_each, tune exploration configs

### 📚 Documentation

- Align documentation with current codebase state
- **moonpool-explorer**: Comprehensive rustdoc with glossary, ASCII diagrams, and walkthrough
- Update all READMEs, CLAUDE.md, and rustdoc for 6-crate architecture

### 🚜 Refactor

- Unify test naming with slow_simulation_ prefix and nextest profiles

### 🧪 Testing

- **moonpool-explorer**: Add adaptive forking integration tests


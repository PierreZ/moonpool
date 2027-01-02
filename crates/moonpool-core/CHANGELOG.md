# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.10.0] - 2027-01-02

### 🚀 Features

- **moonpool-core**: Ask whether a stream is ready without reading it ([#1021](https://github.com/PierreZ/moonpool/pull/1021))
- **moonpool-core**: UDP sockets on compio ([#927](https://github.com/PierreZ/moonpool/pull/927))
- **moonpool-core**: Memory, and the disk behind btrfs and overlayfs ([#924](https://github.com/PierreZ/moonpool/pull/924))
- **moonpool-sim**: Datagrams that arrive twice or out of order
- **moonpool-core,moonpool-sim**: UDP sockets next to NetworkProvider
- **moonpool-core**: Unix sockets on compio ([#898](https://github.com/PierreZ/moonpool/pull/898))
- **moonpool-core,moonpool-sim**: Unix sockets next to `NetworkProvider` ([#884](https://github.com/PierreZ/moonpool/pull/884))
- **moonpool-sim**: Wall-clock skew and steps under Chaos::Clocks ([#721](https://github.com/PierreZ/moonpool/pull/721))

### 🐛 Bug Fixes

- **moonpool-core**: A direct write on compio keeps its process until it ends ([#922](https://github.com/PierreZ/moonpool/pull/922))
- **moonpool-core**: A block transfer goes on after two short ones ([#874](https://github.com/PierreZ/moonpool/pull/874))
- **moonpool-explorer,moonpool-sim**: Small faults of the explorer, the assertions and the docs ([#832](https://github.com/PierreZ/moonpool/pull/832))
- **moonpool-sim**: Eight small faults of the simulator ([#824](https://github.com/PierreZ/moonpool/pull/824))
- **moonpool-core**: The compio provider drops no connection and no ready result ([#819](https://github.com/PierreZ/moonpool/pull/819))

### 🚜 Refactor

- Delete the published layout ([#637](https://github.com/PierreZ/moonpool/pull/637)) ([#646](https://github.com/PierreZ/moonpool/pull/646))

### ⚙️ Miscellaneous Tasks

- **moonpool-core**: Run the compio tests on macOS ([#1023](https://github.com/PierreZ/moonpool/pull/1023))

### 📦 Other

- Merge main into claude/udp-sockets-land
- Merge #883: UDP sockets next to `NetworkProvider`
- Declare the minimum Rust version, 1.98 ([#794](https://github.com/PierreZ/moonpool/pull/794))


## [0.9.0] - 2026-12-08

### 🚀 Features

- **website**: Restart the site from zero: a tour of five pages, the faults, Docs ([#587](https://github.com/PierreZ/moonpool/pull/587))
- **website**: Sections for the technology, the fault catalogue, seeds against forks ([#580](https://github.com/PierreZ/moonpool/pull/580))
- **site**: Technique pages, playground, extras and the finished site ([#425](https://github.com/PierreZ/moonpool/pull/425))
- **moonpool-sim**: Shard replicas named by host, and store layouts from the provider ([#372](https://github.com/PierreZ/moonpool/pull/372))
- **moonpool-sim**: Shards, the code declares its replication ([#369](https://github.com/PierreZ/moonpool/pull/369))
- **moonpool-core,moonpool-sim**: StorageFile::drop_cache for fsyncgate ([#361](https://github.com/PierreZ/moonpool/pull/361))
- **moonpool-core,moonpool-sim**: ThreadProviders, CompioResolver, SimContext::run_local ([#356](https://github.com/PierreZ/moonpool/pull/356))
- **moonpool-core**: Local (non-Send) provider traits and a compio backend ([#347](https://github.com/PierreZ/moonpool/pull/347))
- **moonpool-sim**: Disk capacity, ENOSPC and free bytes ([#343](https://github.com/PierreZ/moonpool/pull/343))
- **moonpool-core**: SystemProvider for CPU and disk counters
- **moonpool-sim**: Replicated fault patterns, minority and helical
- **moonpool-core**: LayoutRegion, a format-neutral map for aimed faults
- **moonpool-core**: StorageProvider::list_dir
- **moonpool-sim**: SimulationBuilder::run returns Result
- **moonpool-rpc**: Streams, balancing, security and qualification (P4–P7) ([#276](https://github.com/PierreZ/moonpool/pull/276))
- **moonpool-rpc**: Typed dynamic-endpoint RPC, delivery contracts and interfaces across restarts (P1–P3) ([#275](https://github.com/PierreZ/moonpool/pull/275))
- **storage**: Rebuild block I/O as a thin layer over the file provider ([#211](https://github.com/PierreZ/moonpool/pull/211))
- **core**: Typed metric query and reporting layer ([#191](https://github.com/PierreZ/moonpool/pull/191))
- **sim**: Report application metrics from a custom registry ([#190](https://github.com/PierreZ/moonpool/pull/190))
- **storage**: BlockDevice — region-based block contract with a barrier-bounded crash model ([#185](https://github.com/PierreZ/moonpool/pull/185))

### 🐛 Bug Fixes

- Close the Rust and CI findings of the pre-release review ([#576](https://github.com/PierreZ/moonpool/pull/576))
- **moonpool-sim**: Runner end-of-run and process lifecycle fixes (#453, #455, #456, #457) ([#520](https://github.com/PierreZ/moonpool/pull/520))
- **moonpool-core**: Per-file RWF_DSYNC fallback, compio fallocate off the runtime ([#436](https://github.com/PierreZ/moonpool/pull/436)) ([#530](https://github.com/PierreZ/moonpool/pull/530))
- **moonpool-core**: Make a Tokio stream write visible when it returns ([#521](https://github.com/PierreZ/moonpool/pull/521))
- **moonpool-core**: Small fixes from the moonpool-core audit ([#511](https://github.com/PierreZ/moonpool/pull/511))
- **moonpool-core**: Stop wrong metric query results for scraped histograms and map then fill ([#486](https://github.com/PierreZ/moonpool/pull/486))
- **moonpool-core**: Validate OpenOptions in the shared open for every backend ([#489](https://github.com/PierreZ/moonpool/pull/489))
- **moonpool-core**: Do not give a dropped compio stream write to the next write ([#497](https://github.com/PierreZ/moonpool/pull/497))
- **moonpool-sim**: A seed must not pass on a stall, a cut sleep or a noisy check ([#392](https://github.com/PierreZ/moonpool/pull/392))
- Instrument the mutating and fault-injecting entry points
- **moonpool-core**: Keep an append handle's positioned descriptor on the same file off Linux
- Address post-release simulation audit findings ([#241](https://github.com/PierreZ/moonpool/pull/241))
- **moonpool-sim**: Refuse the open flags std refuses instead of truncating ([#232](https://github.com/PierreZ/moonpool/pull/232))

### 📚 Documentation

- Rewrite the README, the book and the crate docs for every feature
- **moonpool,moonpool-core**: Fix a doubled word and stale spawn_local wording
- Rebuild the Claude Code skills and agents for moonpool development ([#207](https://github.com/PierreZ/moonpool/pull/207))

### ⚡ Performance

- **moonpool-sim**: Scan sector bitsets by word, keep the trace level hint ([#401](https://github.com/PierreZ/moonpool/pull/401))
- **moonpool-journal**: Recycle dead segments, never zero-fill one ([#352](https://github.com/PierreZ/moonpool/pull/352))
- **moonpool-core**: Owned aligned transfers, no bounce buffer on O_DIRECT ([#341](https://github.com/PierreZ/moonpool/pull/341))
- **moonpool-journal**: One durable write per ordered-commit step (RWF_DSYNC) ([#339](https://github.com/PierreZ/moonpool/pull/339))

### 🚜 Refactor

- Remove moonpool-hyper and moonpool-calibrate ([#600](https://github.com/PierreZ/moonpool/pull/600))
- Remove RPC load balancing, JWT, the IP allow list and the metric query layer ([#540](https://github.com/PierreZ/moonpool/pull/540))
- **moonpool-core**: Files are positioned only, with one FileCursor
- **moonpool-core**: One feature per backend
- **moonpool-journal**: Run the journal on the local traits, generic over its spawner ([#349](https://github.com/PierreZ/moonpool/pull/349))
- Simplify and factorize every crate ([#274](https://github.com/PierreZ/moonpool/pull/274))
- Delete dead surface, stop the RNG rewind on restart, make numeric casts safe ([#200](https://github.com/PierreZ/moonpool/pull/200))
- Simplify retained crate internals
- Move rust crates under crates

### ⚙️ Miscellaneous Tasks

- Bump toolchain, nix inputs and dependencies ([#371](https://github.com/PierreZ/moonpool/pull/371))

### 📦 Other

- Bump flake and Rust 1.100.0; pass clippy pedantic with no allows ([#557](https://github.com/PierreZ/moonpool/pull/557))
- **moonpool-core**: Drop the unused tokio/tracing feature from tokio-task
- Close packaging metadata gaps across the publishable crates
- One shared random stream, plus a madsim-style determinism canary ([#201](https://github.com/PierreZ/moonpool/pull/201))


## [0.8.0] - 2026-07-09

### 🚀 Features

- **moonpool-core**: Deterministic select! rotation combinator
- **moonpool-core**: Granular tokio provider features and prelude

### 🐛 Bug Fixes

- Address review findings on the executor branch
- **moonpool-core**: Gate named-task Builder behind cfg(tokio_unstable)

### 🚜 Refactor

- **moonpool-core**: Remove task naming from TokioTaskProvider
- **moonpool-core**: Select! enters tokio's expansion with a seeded offset
- Migrate select!/pin!/watch off tokio entropy
- **core**: Generate OpenOptions flag getters with a macro

### 📦 Other

- Drop the tokio_unstable requirement


## [0.7.0] - 2026-06-05

### 🚀 Features

- **core**: Make moonpool-core wasm-buildable and abstract TaskProvider JoinHandle

### 🐛 Bug Fixes

- **rebase**: Reconcile with main's futures::io and CoveragePlateau

### 🚜 Refactor

- **core**: Derive Default for unit-struct Tokio providers
- **core**: Macro-fy OpenOptions flag setters
- **core,sim**: Collapse provider getter forwards via macro
- **core,sim,transport,derive**: Post-migration cleanup of Send-bounded traits
- **core,sim**: Switch trait impls back to async fn syntax
- **core,transport,derive**: Migrate transport to Send-bounded traits
- **core**: Migrate provider traits to native AFIT
- **core**: Drop unused NetworkAddress flag helpers
- **core**: Drop redundant task_name_clone in spawn_task
- **core**: Collapse timeout match to map_err
- **core**: Drop unused OpenOptions::read_write helper
- **core**: Drop unused Endpoint::is_valid
- **core**: Drop unused NodeAddress type
- **core**: Switch StorageFile IO bounds to futures::io
- **core**: Switch NetworkProvider IO bounds to futures::io

### 🎨 Styling

- **core**: Remove stray blank line after flag_setters! macro
- **core**: Group Storage associated type with the others in TokioProviders

### ⚙️ Miscellaneous Tasks

- **workspace**: Enable clippy pedantic and fix all warnings


## [0.6.0] - 2026-03-28

### 🚜 Refactor

- **moonpool-sim**: Rework workload lifecycle with event-loop integration ([#52](https://github.com/PierreZ/moonpool/pull/52))


## [0.5.0] - 2026-03-09

### 🚀 Features

- **transport**: Add FailureMonitor for address/endpoint failure tracking
- **moonpool**: Add MoonpoolNode unified actor runtime

### 🐛 Bug Fixes

- **moonpool**: Replace HashMap/HashSet with BTreeMap/BTreeSet for deterministic simulation


## [0.4.0] - 2026-02-19

### 🚀 Features

- **core**: Add StorageProvider and StorageFile traits

### 🐛 Bug Fixes

- **moonpool**: Fix metastable replay determinism with seeded tokio runtime

### 📚 Documentation

- Update all READMEs, CLAUDE.md, and rustdoc for 6-crate architecture

### 🚜 Refactor

- **core**: Replace SimulationResult with TimeError in TimeProvider


## [0.3.0] - 2026-01-25

### 🚜 Refactor

- **transport**: Consolidate provider type params into Providers bundle
- **transport**: Improve code quality with 3 fixes

### ⚙️ Miscellaneous Tasks

- Remove false FDB-compatible protocol claims


## [0.2.2] - 2025-12-18

### 🐛 Bug Fixes

- **docs**: Use correct docs.rs metadata keys for tokio_unstable


## [0.2.1] - 2025-12-04

### 🐛 Bug Fixes

- **docs**: Add docs.rs config and README for each crate


## [0.2.0] - 2025-12-03

### 🐛 Bug Fixes

- Resolve all clippy warnings and rustdoc issues

### 📚 Documentation

- Consolidate markdown docs into Rust doc comments

### 🚜 Refactor

- Reorganize into 4-crate architecture


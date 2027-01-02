# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [0.10.0] - 2027-01-02

### 🚀 Features

- **moonpool-health**: Each part of a system says if it is settled ([#1032](https://github.com/PierreZ/moonpool/pull/1032))

### 📦 Other

- Declare the minimum Rust version, 1.98 ([#794](https://github.com/PierreZ/moonpool/pull/794))


## [0.9.0] - 2026-12-08

### 🚀 Features

- **moonpool-rpc**: TLS on the aws-lc-rs provider, post-quantum key exchange first ([#593](https://github.com/PierreZ/moonpool/pull/593))
- **website**: Restart the site from zero: a tour of five pages, the faults, Docs ([#587](https://github.com/PierreZ/moonpool/pull/587))
- **website**: Each chapter of the book in its section, Start and Reference, a search of the whole site ([#582](https://github.com/PierreZ/moonpool/pull/582))
- **website**: Sections for the technology, the fault catalogue, seeds against forks ([#580](https://github.com/PierreZ/moonpool/pull/580))
- **site**: Technique pages, playground, extras and the finished site ([#425](https://github.com/PierreZ/moonpool/pull/425))
- **moonpool-rpc**: Mutual TLS, a certificate authority, and TLS under simulation
- **moonpool-sim**: Workloads change the deployment mid-run through ctx.deployment()
- **moonpool-sim**: SimulationBuilder::run returns Result
- **moonpool-rpc**: Streams, balancing, security and qualification (P4–P7) ([#276](https://github.com/PierreZ/moonpool/pull/276))
- **moonpool**: Metastable gRPC retry-storm example with an ASCII graph ([#193](https://github.com/PierreZ/moonpool/pull/193))
- **sim**: Report application metrics from a custom registry ([#190](https://github.com/PierreZ/moonpool/pull/190))

### 🐛 Bug Fixes

- **moonpool-prometheus**: Refuse shape-mismatched re-registration; docs drifts (#476, #478) ([#523](https://github.com/PierreZ/moonpool/pull/523))
- **moonpool-sim**: A seed must not pass on a stall, a cut sleep or a noisy check ([#392](https://github.com/PierreZ/moonpool/pull/392))

### 📚 Documentation

- Moonpool is no longer described as hobby-grade
- Install snippets and the book name version 0.9
- Rewrite the README, the book and the crate docs for every feature
- **moonpool,moonpool-core**: Fix a doubled word and stale spawn_local wording

### 🚜 Refactor

- Remove moonpool-hyper and moonpool-calibrate ([#600](https://github.com/PierreZ/moonpool/pull/600))
- Remove RPC load balancing, JWT, the IP allow list and the metric query layer ([#540](https://github.com/PierreZ/moonpool/pull/540))
- Remove the Orleans analysis, unused public items and six numeric assertion macros
- Simplify and factorize every crate ([#274](https://github.com/PierreZ/moonpool/pull/274))
- Simplify retained crate internals
- Move rust crates under crates

### ⚙️ Miscellaneous Tasks

- Run the feature-gated metastable_grpc_retry_storm example test

### 📦 Other

- Bump flake and Rust 1.100.0; pass clippy pedantic with no allows ([#557](https://github.com/PierreZ/moonpool/pull/557))
- Close packaging metadata gaps across the publishable crates


## [0.8.0] - 2026-07-09

### 🚀 Features

- Production DX (TokioTransport, facade features, prelude, example)

### 🐛 Bug Fixes

- Address review findings on the executor branch


## [0.7.0] - 2026-06-05

### ⚙️ Miscellaneous Tasks

- **workspace**: Enable clippy pedantic and fix all warnings


## [0.6.0] - 2026-03-28

### 🐛 Bug Fixes

- Replace Result<T, String> with domain error enums (C-GOOD-ERR) ([#58](https://github.com/PierreZ/moonpool/pull/58))
- **moonpool**: Add missing Debug derives on public types (C-COMMON-TRAITS)
- Rename get_ prefixed getters to follow C-GETTER convention

### 🚜 Refactor

- **moonpool**: Remove virtual actor system entirely


## [0.5.0] - 2026-03-09

### 🚀 Features

- **sim**: Add --seeds CLI flag for runtime seed debugging
- **sim**: Add details parameter to assertion macros for debug context
- **sim**: Redesign spacesim RPC model for network chaos resilience
- **sim**: Add ShipActor with actor-to-actor trade calls
- **sim**: Multi-process spacesim with 3 station nodes
- **sim**: Make spacesim RPC fault-aware with try_get_reply
- **sim**: Add before_iteration hook and clear methods for multi-seed reset
- **actors**: Add MoonpoolClient for client-only actor runtime
- **sim**: Add DirectoryConsistency invariant via StateHandle
- **sim**: Add cargo tracking and VerifyAll operation to spacesim
- **sim**: Scaffold spacesim with single StationActor on one process
- **moonpool**: Add structured tracing across actor runtime
- **moonpool**: Wire placement to membership active members
- **moonpool**: Add node self-registration and shutdown cleanup
- **moonpool**: Evolve ActorDirectory with Orleans-style semantics
- **moonpool**: Add ActivationId and ActorAddress types
- **moonpool**: Evolve MembershipProvider with snapshot and registration
- **moonpool**: Add core membership types for Orleans parity
- **moonpool**: Pass ActorContext to virtual actor trait methods, add NodeConfig and ClusterConfig builder
- **moonpool**: Add MoonpoolNode unified actor runtime
- **moonpool-sim**: Add colored terminal display for simulation reports
- Add cargo xtask sim for running simulation binaries with sancov
- Move simulation tests to per-crate binary targets for sancov compatibility

### 🐛 Bug Fixes

- **sim**: Prevent trade model drift from at-least-once duplication
- **sim**: Create fresh tokio runtime per iteration for determinism
- **transport**: Self-notify connection task after write failure to enable reconnection
- **actors**: Add RPC timeout to prevent deadlock on connection death
- **moonpool**: Replace HashMap/HashSet with BTreeMap/BTreeSet for deterministic simulation
- **sim,explorer**: Fix duplicate assertion slots and false "was never reached" violations

### 🚜 Refactor

- **sim**: Rewrite spacesim as idempotent cargo hauling network
- **moonpool**: Move directory registration from caller to target host
- **moonpool**: Separate PlacementStrategy enum from PlacementDirector trait
- **moonpool**: Reorganize actors/ into folder-based sub-modules
- Remove nextest fast profile, add xtask sim subcommands

### ⚙️ Miscellaneous Tasks

- Add fdbrpc reference files and document situation status
- Setting place for the bug
- Checkpoint to non-deterministic bug


## [0.4.0] - 2026-02-19

### 🚀 Features

- **moonpool**: Replace control-plane test with AWS DynamoDB metastable failure simulation
- **moonpool-transport-derive**: Unified #[service] macro, #[actor_impl], and serve()
- **moonpool**: Complete Phases 7-10 — exploration tests, fork points, transport + actor workloads
- **moonpool-sim**: Add RNG call counting and breakpoints
- **moonpool**: Add graceful stop for ActorHost
- **moonpool**: Add DeactivateAfterIdle idle timeout for actors
- **moonpool**: Add per-identity concurrent actor processing
- **moonpool**: Add Orleans-style actor lifecycle and state persistence
- **moonpool**: Add multi-node virtual actors with forwarding and simulation tests
- **moonpool-transport-derive**: Add #[virtual_actor] macro: generates ActorRef, dispatcher, and method constants
- **moonpool**: Add ActorHost: server-side runtime with automatic actor activation and dispatch
- **moonpool**: Add banking example with virtual actors and static endpoints
- **moonpool**: Add ActorRouter for caller-side actor request resolution
- **moonpool**: Add PlacementStrategy trait and LocalPlacement
- **moonpool**: Add ActorDirectory trait and InMemoryDirectory implementation
- **moonpool**: Add core virtual actor types (ActorId, ActorMessage, ActorResponse)

### 🐛 Bug Fixes

- **moonpool**: Fix metastable replay determinism with seeded tokio runtime
- **moonpool**: Fix metastable replay test assertion key and add fast replay test

### 📚 Documentation

- Align documentation with current codebase state
- Update all READMEs, CLAUDE.md, and rustdoc for 6-crate architecture

### 🎨 Styling

- **moonpool**: Apply cargo fmt formatting


## [0.2.2] - 2025-12-18

### 🐛 Bug Fixes

- **docs**: Use correct docs.rs metadata keys for tokio_unstable

### 🚜 Refactor

- **transport**: Rename FlowTransport to NetTransport


## [0.2.1] - 2025-12-04

### 🐛 Bug Fixes

- **docs**: Add docs.rs config and README for each crate


## [0.2.0] - 2025-12-03

### 🚀 Features

- **moonpool**: Implement Phase 12D testing improvements
- **moonpool**: Implement Phase 12C developer experience improvements
- **moonpool**: Add real TCP ping-pong example demonstrating RPC
- **moonpool**: Complete multi-node RPC transport layer (Phase 12B Step 7d)
- **moonpool**: Add multi-node RPC simulation infrastructure (Phase 12B Step 7d)
- **moonpool**: Add multi-node transport with take_receiver() pattern
- **moonpool**: Add RPC simulation tests with FDB-style invariants (Phase 12B Step 10)
- **moonpool**: Add RPC integration tests (Phase 12B Step 9)
- **moonpool**: Implement FDB-style request-response RPC (Phase 12B)
- **moonpool-traits**: Add pluggable MessageCodec for serialization
- **moonpool**: Add simulation tests and sometimes_assert! coverage (Phase 12 Step 7a)
- **moonpool**: Implement FDB-style static messaging core (Phase 12)
- Implement Phase 2a network traits and Tokio integration

### 🐛 Bug Fixes

- **moonpool**: Add shutdown mechanism to listen_task preventing timeout

### 📚 Documentation

- Consolidate markdown docs into Rust doc comments

### 🚜 Refactor

- Reorganize into 4-crate architecture


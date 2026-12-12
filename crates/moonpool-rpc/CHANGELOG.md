# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [0.9.0] - 2026-12-08

### 🚀 Features

- **moonpool-rpc**: TLS on the aws-lc-rs provider, post-quantum key exchange first ([#593](https://github.com/PierreZ/moonpool/pull/593))
- **website**: A real tree of timelines of the transfer on the search page ([#592](https://github.com/PierreZ/moonpool/pull/592))
- **website**: Restart the site from zero: a tour of five pages, the faults, Docs ([#587](https://github.com/PierreZ/moonpool/pull/587))
- **site**: Technique pages, playground, extras and the finished site ([#425](https://github.com/PierreZ/moonpool/pull/425))
- **website**: The new Astro site in terminal green, with the book in it ([#422](https://github.com/PierreZ/moonpool/pull/422))
- **moonpool-rpc**: Run the RPC runtime on compio (local provider traits) ([#354](https://github.com/PierreZ/moonpool/pull/354))
- **moonpool-rpc**: Mutual TLS, a certificate authority, and TLS under simulation
- **moonpool-core**: SystemProvider for CPU and disk counters
- **moonpool-rpc**: Per-endpoint admission queues
- **moonpool-rpc**: Buggify points inside the runtime
- **moonpool-rpc**: Streams, balancing, security and qualification (P4–P7) ([#276](https://github.com/PierreZ/moonpool/pull/276))
- **moonpool-rpc**: Typed dynamic-endpoint RPC, delivery contracts and interfaces across restarts (P1–P3) ([#275](https://github.com/PierreZ/moonpool/pull/275))

### 🐛 Bug Fixes

- Close the Rust and CI findings of the pre-release review ([#576](https://github.com/PierreZ/moonpool/pull/576))
- **moonpool-rpc**: Failure runs, watcher probes, orderly close, receive buffer bounds, TLS docs ([#528](https://github.com/PierreZ/moonpool/pull/528))
- **moonpool-rpc**: Keep replies of a replaced connection, and stop false damage verdicts in the journal ([#400](https://github.com/PierreZ/moonpool/pull/400))
- **moonpool-rpc**: TLS randomness from the simulation, so a bit flip replays ([#397](https://github.com/PierreZ/moonpool/pull/397))
- **moonpool-rpc**: Send our Hello before the reader can end the session

### 📚 Documentation

- Rewrite the README, the book and the crate docs for every feature

### ⚡ Performance

- **moonpool-rpc**: Wake only the session branch that has work ([#560](https://github.com/PierreZ/moonpool/pull/560))

### 🚜 Refactor

- Remove RPC load balancing, JWT, the IP allow list and the metric query layer ([#540](https://github.com/PierreZ/moonpool/pull/540))
- Remove the Orleans analysis, unused public items and six numeric assertion macros

### 🧪 Testing

- **moonpool-rpc-sim**: Observe every rpc buggify site, flag repeated stream runs, fix doc drift ([#524](https://github.com/PierreZ/moonpool/pull/524))
- **moonpool-rpc**: Wait for the server to count a version rejection
- **moonpool-rpc**: Wait for the late loser before the anonymous call
- **moonpool-rpc**: Wait for the dead session before the stale restart call

### ⚙️ Miscellaneous Tasks

- Bump Rust to 1.99 and update the Nix flake

### 📦 Other

- Bump flake and Rust 1.100.0; pass clippy pedantic with no allows ([#557](https://github.com/PierreZ/moonpool/pull/557))
- **moonpool-rpc**: Jsonwebtoken 12
- **moonpool-rpc,moonpool-rpc-sim**: Drop duplicate tracing dev-dependencies


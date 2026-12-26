# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.10.0] - 2026-12-26

### 🐛 Bug Fixes

- **moonpool-rpc**: Eight small faults of the runtime ([#820](https://github.com/PierreZ/moonpool/pull/820))

### 📦 Other

- Declare the minimum Rust version, 1.98 ([#794](https://github.com/PierreZ/moonpool/pull/794))


## [0.9.0] - 2026-12-08

### 🚀 Features

- **website**: Restart the site from zero: a tour of five pages, the faults, Docs ([#587](https://github.com/PierreZ/moonpool/pull/587))
- **site**: Technique pages, playground, extras and the finished site ([#425](https://github.com/PierreZ/moonpool/pull/425))
- **moonpool-rpc**: Run the RPC runtime on compio (local provider traits) ([#354](https://github.com/PierreZ/moonpool/pull/354))
- **moonpool-rpc**: Typed dynamic-endpoint RPC, delivery contracts and interfaces across restarts (P1–P3) ([#275](https://github.com/PierreZ/moonpool/pull/275))

### 📚 Documentation

- Install snippets and the book name version 0.9
- Rewrite the README, the book and the crate docs for every feature

### 🚜 Refactor

- **moonpool-rpc-derive**: Drop Method::request_name

### ⚙️ Miscellaneous Tasks

- Bump toolchain, nix inputs and dependencies ([#371](https://github.com/PierreZ/moonpool/pull/371))

### 📦 Other

- Bump flake and Rust 1.100.0; pass clippy pedantic with no allows ([#557](https://github.com/PierreZ/moonpool/pull/557))


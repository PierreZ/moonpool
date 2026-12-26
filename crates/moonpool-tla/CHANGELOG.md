# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.10.0] - 2026-12-26

### 🚀 Features

- **moonpool-tla**: Write a trace as a Specular trace harness file ([#678](https://github.com/PierreZ/moonpool/pull/678))

### 🚜 Refactor

- **moonpool-tla**: The NDJSON writer of a trace has a neutral name ([#931](https://github.com/PierreZ/moonpool/pull/931))

### 📦 Other

- Declare the minimum Rust version, 1.98 ([#794](https://github.com/PierreZ/moonpool/pull/794))


## [0.9.0] - 2026-12-08

### 🚀 Features

- **moonpool-tla**: Check a long run live, in chunks with a hand-off of every state ([#563](https://github.com/PierreZ/moonpool/pull/563))
- **moonpool-tla**: Check a run's trace against a TLA+ spec with TLC ([#550](https://github.com/PierreZ/moonpool/pull/550))

### 🐛 Bug Fixes

- **moonpool-tla**: A TLC progress line never becomes part of a live hand-off state ([#577](https://github.com/PierreZ/moonpool/pull/577))
- Close the Rust and CI findings of the pre-release review ([#576](https://github.com/PierreZ/moonpool/pull/576))
- **moonpool-tla**: Handle the edge cases from the #550 review ([#556](https://github.com/PierreZ/moonpool/pull/556))

### 📦 Other

- Bump flake and Rust 1.100.0; pass clippy pedantic with no allows ([#557](https://github.com/PierreZ/moonpool/pull/557))

# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

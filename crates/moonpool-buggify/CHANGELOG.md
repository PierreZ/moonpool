# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.10.0] - 2027-01-02

### 🚀 Features

- **moonpool-buggify,moonpool-sim,moonpool-journal**: A record can hold others ([#868](https://github.com/PierreZ/moonpool/pull/868))
- **moonpool-sim,moonpool-buggify,moonpool-journal**: A torn batch has a price also with no record in it ([#836](https://github.com/PierreZ/moonpool/pull/836))
- **moonpool-sim**: Several chaos windows per run with quiet gaps ([#759](https://github.com/PierreZ/moonpool/pull/759))
- **moonpool-buggify**: Shard! sets and epoch, run-scoped state ([#722](https://github.com/PierreZ/moonpool/pull/722))
- **moonpool-sim**: A shard can say it repairs no damage ([#665](https://github.com/PierreZ/moonpool/pull/665))
- **moonpool-sim**: Claim a file for a family of shards ([#662](https://github.com/PierreZ/moonpool/pull/662))
- **moonpool-sim**: One file may be claimed for several shards ([#661](https://github.com/PierreZ/moonpool/pull/661))
- **moonpool-sim**: Record! keys on the bytes, priced per record ([#638](https://github.com/PierreZ/moonpool/pull/638)) ([#647](https://github.com/PierreZ/moonpool/pull/647))
- **moonpool-sim**: The fault engine checks the run and reports each shard (step 6 of #627) ([#644](https://github.com/PierreZ/moonpool/pull/644))
- **moonpool-sim**: One fault engine judges every reboot, wipe and storage fault (steps 2-4 of #627) ([#641](https://github.com/PierreZ/moonpool/pull/641))
- **moonpool-sim**: The fault engine as a pure part, tested against an oracle (step 1 of #627) ([#635](https://github.com/PierreZ/moonpool/pull/635))
- **moonpool-buggify**: A declarer can withdraw its shard view ([#617](https://github.com/PierreZ/moonpool/pull/617))

### 🐛 Bug Fixes

- **moonpool-sim**: Correct the prices of the fault engine that were too low ([#994](https://github.com/PierreZ/moonpool/pull/994))
- **moonpool-sim**: Bytes given away for good wait for no sync ([#972](https://github.com/PierreZ/moonpool/pull/972))
- **moonpool-sim**: A kept record that a crash took whole is damaged ([#948](https://github.com/PierreZ/moonpool/pull/948))
- **moonpool-sim**: A write takes its bytes only when it lands ([#939](https://github.com/PierreZ/moonpool/pull/939))
- **moonpool-sim**: Marks end only by a write, and a second tear has its price ([#909](https://github.com/PierreZ/moonpool/pull/909))
- **moonpool-sim,moonpool-buggify,moonpool-journal**: Garbage where a file grew has a price ([#865](https://github.com/PierreZ/moonpool/pull/865))
- **moonpool-sim,moonpool-journal**: A store given up ends the cost of its lost names ([#856](https://github.com/PierreZ/moonpool/pull/856))
- **moonpool-sim,moonpool-journal,moonpool-buggify**: A cut entry that the code keeps is damaged ([#845](https://github.com/PierreZ/moonpool/pull/845))
- **moonpool-sim**: Damage in a file of no store costs every copy on the machine ([#844](https://github.com/PierreZ/moonpool/pull/844))
- **moonpool-sim**: Damage in a store given up costs no other store ([#834](https://github.com/PierreZ/moonpool/pull/834))
- **moonpool-sim**: Rot in a build that a crash cut costs only its own shard ([#806](https://github.com/PierreZ/moonpool/pull/806))
- **moonpool-journal**: A deletion cut by a crash never leaves a journal that opens ([#787](https://github.com/PierreZ/moonpool/pull/787))
- Moonpool fixes for paros's fault engine and record! adoption ([#652](https://github.com/PierreZ/moonpool/pull/652))
- **moonpool-sim**: Only an added machine holds a whole copy again ([#650](https://github.com/PierreZ/moonpool/pull/650))
- **moonpool-sim**: Only the declarer of a move aborts it; shard! by = key ([#613](https://github.com/PierreZ/moonpool/pull/613))

### 🧪 Testing

- **moonpool-journal**: Reach every case of the extents, and measure the stretch sizes ([#977](https://github.com/PierreZ/moonpool/pull/977))

### 📦 Other

- Declare the minimum Rust version, 1.98 ([#794](https://github.com/PierreZ/moonpool/pull/794))
- Sim, journal: a store of claimed copies names what it must read ([#667](https://github.com/PierreZ/moonpool/pull/667))
- A store that repairs nothing loses its copy only when ruined ([#666](https://github.com/PierreZ/moonpool/pull/666))


## [0.9.0] - 2026-12-08

### 🚀 Features

- **website**: Restart the site from zero: a tour of five pages, the faults, Docs ([#587](https://github.com/PierreZ/moonpool/pull/587))
- **website**: Sections for the technology, the fault catalogue, seeds against forks ([#580](https://github.com/PierreZ/moonpool/pull/580))
- **site**: Technique pages, playground, extras and the finished site ([#425](https://github.com/PierreZ/moonpool/pull/425))
- **moonpool-sim**: A crash that tears a whole copy counts it lost ([#377](https://github.com/PierreZ/moonpool/pull/377))
- **moonpool-sim**: Shards, the code declares its replication ([#369](https://github.com/PierreZ/moonpool/pull/369))
- **moonpool-buggify**: Cpu_charge, an inert CPU-cost hint
- **moonpool-buggify**: Buggify_named! and set_activation for per-seed scenarios
- **moonpool-buggify**: Hint!, the code names a moment and the simulator strikes
- **moonpool-rpc**: Buggify points inside the runtime
- Standalone moonpool-buggify crate + exploration-compatible scripted lifecycle faults (#165, #182) ([#188](https://github.com/PierreZ/moonpool/pull/188))

### 🐛 Bug Fixes

- **moonpool-sim**: Pre-release fixes for hints, shard copies and graceful reboots ([#542](https://github.com/PierreZ/moonpool/pull/542))
- **moonpool-prometheus**: Refuse shape-mismatched re-registration; docs drifts (#476, #478) ([#523](https://github.com/PierreZ/moonpool/pull/523))
- **moonpool-buggify**: Let buggify_range! draw the whole range ([#514](https://github.com/PierreZ/moonpool/pull/514))

### 📚 Documentation

- Rewrite the README, the book and the crate docs for every feature
- Rebuild the Claude Code skills and agents for moonpool development ([#207](https://github.com/PierreZ/moonpool/pull/207))

### 🚜 Refactor

- Simplify and factorize every crate ([#274](https://github.com/PierreZ/moonpool/pull/274))
- Delete dead surface, stop the RNG rewind on restart, make numeric casts safe ([#200](https://github.com/PierreZ/moonpool/pull/200))

### 📦 Other

- Bump flake and Rust 1.100.0; pass clippy pedantic with no allows ([#557](https://github.com/PierreZ/moonpool/pull/557))
- Close packaging metadata gaps across the publishable crates


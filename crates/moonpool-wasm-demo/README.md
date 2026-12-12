# moonpool-wasm-demo

The run engine of the moonpool website. It runs **one deterministic seed** of
a small moonpool simulation, natively or as wasm in a browser tab, and returns
what the run recorded as JSON. The live runs of the site are this crate. The
crate is not published.

## The small system

A transfer of money (`src/transfer.rs`):

- one bank `Process` keeps a ledger in a file, one 512-byte sector per
  transfer that it applied, and `sync_all` each record before it answers. At
  boot the bank reads the ledger and keeps each record that passes its check
  word. Alice starts with 100, less the amounts of the ledger;
- one customer `Workload` pays 10 from Alice six times. Each transfer has an
  id. With no answer, the customer sends the same transfer again, up to four
  times;
- the bank knows the ids of its ledger: it applies a transfer one time and
  answers "ok" to each copy;
- `LedgerInvariant` checks, from the trace events alone, that no transfer
  is paid two times.

The code has `assert_sometimes!` on its rare paths, a `hint!` between the
write and its sync, a `hint!` between the durable write and the answer, and a
`buggify!` that drops an answer. A planted bug, off by default, makes the bank
ignore the id of a transfer: a transfer that is sent again is paid again. With
the default chaos (network faults and reboots), about half of the seeds break
the invariant. With the bug off, no seed of a 1,000-seed run fails.

## The engine

`run(&RunConfig)` (and `run_json`, JSON in and JSON out) adds one seed and a
recorder to the simulation. The recorder is an ordinary `Invariant` that reads
the trace events through `TraceQuery`, with the injected faults under
`SIM_FAULT_EVENT_NAME`. The scenario holds no drawing code.

The config:

```json
{ "scenario": "transfer", "seed": 256, "bug": false,
  "chaos": { "network": true, "storage": false, "reboots": true },
  "network_faults": null, "storage_faults": null,
  "swarm": false, "recipe": null }
```

Each field is optional. `network_faults` and `storage_faults` keep only the
named fault families (`NETWORK_FAULTS` and `STORAGE_FAULTS` in
`src/engine.rs`); `null` keeps them all. `swarm`
runs the network and storage chaos in `ChaosMode::Swarm`, and the run then
names the families the seed drew in `families`. `recipe` replays one timeline
of an exploration (`replay_timeline`) in place of the plain seed. The run (`Run` in `src/engine.rs`, versioned by
`MODEL`) holds the processes, the trace events, the faults, the messages, the
assertion counts, the summary of the report with the first event that broke
the invariant, and a fingerprint: a hash of the events and the count of random
draws.

## The journal

`src/journal.rs` (wasm export `journal`) is the page `/extras/journal/`: one
seed of `moonpool-journal` on the simulated disk. Batches with overwrites go
to the files of bitcask, a merge deletes the oldest pairs, a commit is cut by
a crash, then one bit of an old entry, of a hint record and of a metainfo
copy flips. The run records what the journal said at each step.
`tests/journal.rs` checks each act on 64 seeds and writes the recorded run of
the page.

## Coverage

`coverage(&CoverageConfig)` (and `coverage_json`, exported to wasm as
`coverage`) runs seeds one after another from a run config and records which
of the scenario's checks (`transfer::CHECKS`, its `assert_sometimes!` and
`assert_reachable!` sites) each seed hit first. It stops when every check
fired and `plateau` seeds in a row hit nothing new, as `UntilCoverageStable`
does, or at `max_seeds`, with the checks still missing. With the `bit_flip`
family off, "the bank drops a damaged frame" can never fire.

## Run it

```sh
# One config natively, as JSON
cargo run -p moonpool-wasm-demo --bin site-run -- '{"seed": 42}'

# The same configs natively and in wasm under node, compared byte for byte
scripts/check-site-wasm.sh 1 7 42 256

# The system as an example simulation, each seed run twice
cargo xtask sim run transfer
```

In a browser: `website/site/scripts/build-wasm-demo.sh` builds the wasm and
the JS glue into `website/site/public/wasm-demo/pkg/`. The site's
`public/engine-worker.js` loads it in a Web Worker and calls
`run(configJson)`. The `wasm-bindgen` crate version must match the CLI of the
Nix flake exactly (see `AGENTS.md`).

The crate depends on `moonpool-sim` with `default-features = false`: no tokio
providers and no fork-based exploration, which is the configuration that
builds for `wasm32-unknown-unknown`.

## Documentation

- [Simulation in the Browser](https://pierrez.github.io/moonpool/part4-integration/07-wasm.html) in the Sim Book

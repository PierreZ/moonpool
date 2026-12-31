---
name: validate
description: Run moonpool's full local validation gate (cargo fmt, clippy pedantic with -D warnings, nextest, the no-default-features and wasm32 portability checks, the site build when the book or the site changed) inside the Nix shell and fix what fails. Use before declaring any change done, before committing, when asked "does it pass CI", and after touching crate features or Cargo.toml.
---

# Validate

CI (`.github/workflows/rust.yml`) runs everything under `nix develop --command`.
Running the same commands locally is the only way to know a change is green
before pushing; the sandbox's own `cargo` is a different toolchain and its
result means nothing here.

## The gate, in order

`scripts/check.sh` runs fmt, clippy and the unit tests, prints what failed, and is
what the Stop hook and the `checks` job run. Then run every test:

```bash
scripts/check.sh
nix develop --command cargo nextest run
```

The API documentation, whenever a change touches a doc comment or a public
item (the `checks` job runs it after the script, and a broken or ambiguous
link fails it):

```bash
nix develop --command env RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
```

Portability, whenever a change touches crate structure, features, a
`Cargo.toml`, or anything under `moonpool-core`, `moonpool-sim`,
`moonpool-assertions`, `moonpool-health` or `moonpool-buggify`:

```bash
nix develop --command cargo clippy -p moonpool-sim --no-default-features --all-targets -- --deny warnings
nix develop --command cargo nextest run -p moonpool-sim --no-default-features
nix develop --command cargo nextest run -p moonpool-core --features select
nix develop --command cargo check --target wasm32-unknown-unknown -p moonpool-assertions
nix develop --command cargo check --target wasm32-unknown-unknown -p moonpool-health
nix develop --command cargo check --target wasm32-unknown-unknown -p moonpool-sim --no-default-features
nix develop --command cargo check --target wasm32-unknown-unknown -p moonpool-wasm-demo
```

The published crates and the quick start of the README must also build with the
oldest Rust that `Cargo.toml` declares (`rust-version`). When a change needs a
newer standard library, raise that version and the one in the README and
`book/src/llms.md`. This script uses rustup, not Nix:

```bash
scripts/ci/minimum-rust.sh
```

CI also asserts that the lean production tree (`moonpool` with
`--no-default-features --features tokio`) pulls in none of sim, explorer, hyper
or prometheus. If you added a dependency edge, check it with
`cargo tree -p moonpool --no-default-features --features tokio -e no-dev`.

Simulation binaries, when a change touches the runner, the executor, the
network or storage engines, or one of the examples:

```bash
nix develop --command cargo xtask sim run <name>     # one of the registered binaries
nix develop --command cargo xtask sim run-all
```

The site, which holds the book, when a public API, a chapter or the site changed:

```bash
nix develop --command bash -c 'cd website/site && npm ci && npm run build'
nix develop --command bash -c 'cd website/site && npm test'
```

## When something fails

The root `AGENTS.md` says how to fix a lint (*Environment*) and a failed
assertion (*Testing*), and what to write in place of an `unwrap()` (*Core
constraints*). To find the cause of a red seed, use `/debug-a-seed`.

## Remote sessions

`scripts/check.sh` installs Nix when it is missing. The root `AGENTS.md`
(Environment) has the two exports for the commands you run yourself. Do not fall
back to the sandbox toolchain.

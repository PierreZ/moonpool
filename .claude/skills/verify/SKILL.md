---
name: verify
description: Check a moonpool change by really running it - the simulation binaries through xtask, the self-checking examples of the journal and the RPC, a failing seed replayed, and the site build - from a fresh clone in a cloud session. Use before you say a change is done, before a commit, and when asked to show that a change works. For the list of CI gates, use validate.
---

# Verify a change

`scripts/check.sh` proves that a change builds, lints and passes the unit tests. This skill
proves that it does what it claims. Run the part that changed, try one thing that must fail,
and put the output in the report. The runs make their own data: no step needs a secret or a
screen.

Every command runs as `nix develop --command <command>` (root `AGENTS.md`, Environment).

## Run the part that changed

| The change touches | Run |
|---|---|
| the runner, the executor, the network or storage world, faults | `cargo xtask sim list`, then `cargo xtask sim run <name>` for the binaries that use it (`topology`, `transfer`, `axum-web`, `journal`) |
| the explorer or assertion accounting | `cargo xtask sim run maze-explore`, `frontier-explore` |
| `moonpool-journal` | `cargo run -p moonpool-journal --example accept_log` (the real filesystem), then `cargo xtask sim run journal` and `helix` |
| `moonpool-rpc` | `cargo run -p moonpool-rpc-sim --example rpc_soak -- --smoke` (real TCP), then `cargo xtask sim run rpc-foundations` and the `rpc-*` binary of the area |
| a public API | write the few lines that a user would write, as an example or a doctest, and run them |
| the site or the book | the `update-the-site` and `update-the-book` skills |

Read the report of a simulation: the seeds, the failing seeds, the violated assertions and the
coverage. A green exit alone does not show that the changed path ran.

## Try something that must fail

- A fix: take the fix out of the working tree with an edit, see the test go red, and put the
  fix back.
- A new oracle, assertion or fault: break the rule it judges in one line, see it fire, and
  restore the line.
- A refusal: call the API with the input that it must refuse.

## Report

For each run, give the command, the last lines it printed and the exit code. Name what you did
not run, and why. A red seed is a finding: replay it alone (`debug-a-seed` skill).

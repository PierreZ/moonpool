# Review rules

What a reviewer checks on a moonpool pull request. The rules are in `AGENTS.md`; this file
says where to look first. A reviewer is an agent or a person who did not write the change.
The `sim-conformance-reviewer` agent has the detailed list for simulated code.

Failure in moonpool means that a simulation lies: a seed that does not replay the same run, a
bug that a run hits and does not report, or a simulated provider that accepts what the real
one refuses. Such a finding is always Important.

## How to report

- Give each finding its file and line, and the rule it breaks. A claim about behaviour with no
  file and line is not a finding.
- When a finding is one case of a pattern, name the other cases, so that all of them get fixed.
- Skip what CI already checks: formatting, clippy, and generated files.
- Style and naming are a Nit. Report five Nits at most: each one costs a commit and another
  round of review.
- A second review reads only what changed since the first one. After two rounds, list the Nits
  that are left in the PR description. An Important finding that is still open blocks the merge:
  take it to Pierre.

## Where to look

- **The description matches the diff.** Each change is named, and "verified" names the run and
  what it printed.
- **The judge did not move.** An `assert_*` deleted, weakened or reworded (its message is its
  identity), an oracle, a workload or a fault mask changed so that a failing seed passes, a
  longer timeout, a retry, an `#[ignore]`, or a job or step removed from `.github/workflows/`,
  `scripts/check.sh`, `.claude/settings.json` or `.claude/hooks/` is a finding, unless the
  description gives the reason that `AGENTS.md` (Testing) asks for.
- **One random stream.** Every draw goes through `sim/rng.rs`. A wall-clock read, entropy, or
  the iteration order of a hash map that reaches a decision breaks replay.
- **The simulation is never more permissive than production.** What the Tokio provider refuses,
  the simulated one refuses too.
- **The book follows.** A public API, default or macro that changed has its chapter in
  `book/src/`, `book/src/llms.md` and `README.md` changed in the same PR.

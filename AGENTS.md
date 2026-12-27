# Moonpool: Deterministic Simulation Framework

## Who owns the code
This codebase is yours: how it's built is your call, and you'll keep building
on it. When you work in a file, leave it better: merge repeated code, fix the
problems you find next to your change, and delete what your change makes
obsolete, in the same PR. Name every change in the PR description, the small
ones too, because the reviewer reads the diff against it.

What moonpool is for is Pierre's call: a deterministic simulation framework in
the FoundationDB tradition, with the book (`book/src/`) as its documentation of
record and paros as its main consumer. A change to that scope, or a new public
direction, is a proposal: write it in the PR or in an issue.

## Finishing work
Do not stop while you still owe work that was asked for. Carry on with work
that does not depend on an open question. When you meet an ordinary obstacle
(an error, a timeout, a failing tool, an empty result), diagnose it, then work
through it: wait and retry, fix the request, or use another tool. Stop only
when the task needs Pierre's input, or when the blocker is deliberate (access
that was withheld, a rule in this file), and say plainly what you found.

These steps need no approval: retry a command or a network call that is safe
to repeat; open, update and rebase your own PR; merge your own PR once every CI
job is green. These steps need Pierre's go-ahead: merging a release PR, a merge
on red CI, and a force-push or a delete on a branch you did not create.

## Writing for the reader
A PR description, an issue, a commit body and a final report are read by
someone who has not seen your tool calls or the files you opened. Put the key
points first. Use plain words and full sentences, and do not use a term you
made up during the work. Say what changed, why, how you proved it, and what is
next. Subagents (`.claude/agents/`) each cost a fresh context: use one for a
large or parallel job, and do a check of a few tool calls yourself.

## Done means checked
A change is done when `scripts/check.sh` and the whole `cargo nextest run` pass
and the `verify` skill has run the part that changed, with one case that must
fail. Put the output in the report or the PR description.

- `scripts/check.sh` runs cargo fmt, clippy and the unit tests of every crate:
  about 20 seconds once built, about two and a half minutes from a fresh clone. The `checks` job of CI runs the same script.
  The `validate` skill lists what CI adds, such as the portability builds that
  a change of a feature or a `Cargo.toml` needs.
- In a cloud session the Stop hook (`.claude/hooks/on-stop.sh`) runs
  `scripts/check.sh` and sends you back while it fails, three times at most.
- `.claude/settings.json` denies commands that cannot be undone (a hard reset,
  a clean, a remote branch delete, `cargo publish`) and edits of the hook and
  the settings, because they decide what passes. A project thread does not load
  that file: there, CI is the gate.

## Environment
Run every tool in the Nix shell (`nix develop --command <cargo-command>`),
because CI uses the flake's toolchain and another one gives other results. In a
remote session Nix is not installed and the DeterminateSystems CDN is blocked:
`scripts/check.sh` installs `nix-bin` from apt. In each shell where you then
call `nix` yourself:

```
export NIX_CONFIG="experimental-features = nix-command flakes"
export NIX_SSL_CERT_FILE=/root/.ccr/ca-bundle.crt   # the sandbox's egress proxy CA
```

- `cargo nextest run`: every test
- `cargo xtask sim list`, `cargo xtask sim run <filter>`, `cargo xtask sim run-all`:
  the simulation binaries

Clippy pedantic is on and the workspace passes it with nothing allowed. Fix the
cause of a warning. When a lint is wrong for one item, write
`#[expect(clippy::<lint>, reason = "...")]` on that item, never wider, and name
it in the PR description.

## Commit messages
Use Conventional Commits with the crate as scope, `<type>(<crate>): <description>`,
because release-plz writes the changelogs from them (`commit-and-release` skill).

## Core constraints
- **Code under simulation reaches the world through provider traits**, because
  a direct call escapes the seed. Use `time.sleep()`, `time.timeout()` and
  `task_provider.spawn_task()`, not `tokio::time` or `tokio::spawn` (there is
  no tokio runtime in a simulation, so a bare spawn panics). Use
  `moonpool_sim::select!`, because `tokio::select!` draws its branch order from
  entropy.
- **No iteration over a map with a random hasher** (`HashMap`, `DashMap::new()`):
  its order differs between two runs of one seed.
- **Futures are `Send + 'static`, with no `LocalSet`, `spawn_local` or
  `build_local`.** The executor has one thread, but customer code must be able to
  hold `Arc<RwLock<..>>`. The one exception is code written against
  `LocalProviders` / `LocalTaskProvider` for thread-per-core runtimes.
- **Provider traits use native AFIT**, declared as `-> impl Future<..> + Send` so
  that `Send` reaches generic callers. Traits stored as `dyn` (`Process`,
  `Workload`, `FaultInjector`) use `#[async_trait]`, without `?Send`.
- **Providers stay static-generic**: they are not object-safe. Where generics
  hurt, erase at an application boundary with a narrow trait.
- No `unwrap()`: return a `Result`. For a poisoned `RwLock`, use
  `.expect("RwLock poisoned: prior task panicked")`.
- Document every public item. Keep APIs close to what tokio users expect.
- Production builds (`default-features = false, features = ["tokio"]`) hold no
  sim or explorer crate, and `moonpool-sim` without `exploration` builds for
  wasm32. CI checks both.
- The library has no outside user: replace an API and delete the old one, with
  no deprecation.
- In `moonpool-sim`, component state and wakers stay out of `SimInner`, and no
  waker is invoked while the world lock is held. Read the `changing-the-world`
  skill before you edit `crates/moonpool-sim/src/{sim,network,storage,executor}`.
- **A small API.** Do not ask the user for what the simulator can find by itself. Each
  macro argument and each trait method has a use that you can name.
- **No published crate that is not deterministic.** Such code is an example with a
  warning.

## Testing
The tests exist to find bugs. Every seed must pass, with no deadlock or hang, and
every `assert_sometimes!` must fire.

- **A failed assertion is a bug to fix.** Do not delete or weaken the assertion:
  that hides the bug. Reproduce the seed alone, read the reference code, and trace
  the data flow back from the first violation to the decision that caused it
  (`debug-a-seed` skill).
- **A failing seed is fixed in the code under test, not in the harness.** A change
  to a workload, a process of an example, a fault mask or an oracle that makes a
  failing seed pass needs two things before it merges: an issue against the code
  under test that names the seed and the bug, and Pierre's go-ahead. This holds
  also when the new harness behaviour is what a careful user would do: the library
  must stay correct for the user who does not.
- **An oracle that accepts a report must be able to refuse it.** When a check
  accepts "the system reported damage", some run must exist where no fault
  explains damage and the same report fails (the journal example's honest disk).
- **Invariants judge across processes, assertions inside one.** An invariant runs
  after every simulation step, so read with a cursor (`since`), not a `snapshot`.
  Correctness facts are plain `tracing` events, the same that production sees
  (`book/src/part3-building/17-events-and-invariants.md`).
- **No tuned seed, no longer wait.** A test never depends on one seed, and a red seed is
  not cured by a longer timeout: the test waits for the state.
- **Faults go near the limit of what the code under test can heal, never past it.** A
  state that nothing can repair must not be reachable, and a judge does not accept it.

## Storage
There is one provider, one file abstraction and one simulated file image.
`StorageProvider` owns the namespace and `StorageFile` owns open bytes. A
database-shaped need is an option on opening an ordinary file
(`OpenOptions::direct_io`), never a parallel provider stack, a block device or a
region: a second byte store would let two APIs disagree about one file.
`BlockFile<F>` wraps one open file and never takes a path. A file has no stream
I/O, cursor or append flag; `FileCursor<F>` is the one cursor.

Keep these distinctions: direct I/O is not durability; the caller's block size is
neither the file's I/O alignment nor a crash-atomicity unit; growing a file is not
preallocation; and file durability is not directory-entry durability. An I/O error
is not corrupt bytes. Fault coordinates are a file plus a flat sector offset.

## Documentation
A PR that adds a feature or changes a public API or a behaviour also updates its
chapter in `book/src/`, `book/src/llms.md` and the root `README.md`: the book is
the documentation of record, and paros reads `llms.md` before the source. Build
the site to verify (`update-the-book` skill).

## Where to look
Read a crate's `AGENTS.md`, where it has one, before you change the crate. What
the code does not show:

- `book/src/llms.md` is the short form of the whole API: the builder, processes
  and workloads, faults, invariants. `book/src/appendix/02-crate-map.md` maps the
  crates.
- **Read FoundationDB first** before you change how the simulated world behaves
  (`crates/moonpool-sim/src/{sim,network,storage}`, a new fault): moonpool copies
  its model, and its knobs and probabilities are the defaults we cite. The
  `changing-the-world` skill gives the reading order and maps our types to its
  files. A change that leaves the world's behaviour alone (docs, a report, a lint)
  does not need this pass.
- moonpool simulates what an application sees at its socket, TCP connections
  and UDP datagrams, not packets.
- `REVIEW.md` is what a reviewer checks.

# website/site

The moonpool website (#414 (website makeover), plan approved by Pierre on
2026-11-11). One Astro app, one style for every page, after the paros site
(`PierreZ/paros`, `website/site/` and `website/shared/`). The Sim Book is in it:
each chapter sits in one place of the top bar, beside the live pages of its
subject (Pierre, 2026-12-03: no site inside the site).

Build: `scripts/build-wasm-demo.sh` (from any folder, it stages the wasm demo in
`public/wasm-demo/`), then `npm ci && npm run build` here (output in `dist/`).
Preview: `npm run dev`. Unit tests: `npm test`. Run all of it inside
`nix develop` (the flake has `nodejs`).

## What the site is for

The site presents moonpool as an engineering tool. The book is its manual.

| Path | Source | Job |
|---|---|---|
| `/` | `src/pages/index.astro`, `public/home.js` | sells the tool: a hero with a live run of one seed, then one panel per section, each with what the technology does, figures that a Rust test recorded and the pages of the section (`src/components/PageList.astro`): Simulation (your code and the providers, seeds run two times, `src/runs/numbers/determinism.json` and `time.json`), Faults (the fault families of `src/lib/faults.mjs` as chips that link to the catalogue, and `Numbers.astro`), Bug finding (`DungeonChart.astro`, the exploration against the same count of plain seeds, `src/runs/dungeon-seeds.json`). Then a test and used by paros |
| `/simulation/`, `/faults/`, `/bugs/` | `src/lib/sections.mjs`, `src/components/SectionIndex.astro`, `src/layouts/Technique.astro`, `src/pages/<section>/` | the three sections (Simulation, Faults, Bug finding): an index per section, and one page per technique with five parts (the problem, what moonpool does, the live run with its switch, the numbers, the code), then the chapters. The layout finds the section of a page from its address (`placeOf`) and gives it the pager of its section |
| `/playground/` | `src/pages/playground/index.astro`, `public/playground.js` | the full config in the address (`playConfig` / `playQuery` of `public/run-model.js`), Run, Hunt (seeds one after the other in the worker, stoppable), Replay, the report |
| `/faults/` | `src/pages/faults/index.astro`, `src/components/FaultCatalogue.astro`, `src/lib/faults.mjs` | the fault catalogue: one entry per variant of `NetworkFault`, `StorageFault` and `RebootKind`, read from the code. What a family does comes from the table of `book/src/appendix/04-fault-reference.md` (or the doc comment of a `RebootKind` variant); `NOTES` of `faults.mjs` holds, by hand, the real failure it models and the bug it finds. A variant with no row or no note fails the build. A network family links to `/faults/network/?only=<name>`, which runs it alone (`public/network.js`) |
| `/bugs/exploration/` | `src/pages/bugs/exploration/index.astro`, `public/dungeon.js`, `src/components/DungeonChart.astro` | timeline exploration, the technique first (the problem, the fork at a discovery, the recipe), then the explorer on the dungeon of the exploration example as its live example, in the browser (the engine's `explore` and `timeline` exports, `src/explore.rs`): every timeline on one chart (draws to the right, floors up), the path of the selected timeline (the farthest by default: each fork numbered on the chart, with the discovery that caused it, `dungeonPath` of `public/run-model.js`), a replay of the search, and the floor maps of the selected timeline with the player's path. The recorded exploration is `src/runs/dungeon.json` and the replay of its farthest timeline `src/runs/dungeon-timeline.json` (`tests/dungeon.rs`), so the page is complete before the wasm loads. The mode "seeds only" (`forks: false` of the engine's `ExploreConfig`, `?forks=0`) runs the same count of runs as plain seeds, with no explorer; "The numbers" counts the runs that reach each floor in the two recorded modes (`dungeonReach`, `src/runs/dungeon-seeds.json`). It is named for the technique and not for the example (Pierre, 2026-12-03: "show the technology, not the demo"); its first address `/playground/dungeon/` redirects (`REDIRECTS` of `scripts/redirects.mjs`). `DungeonChart.astro` draws the recorded exploration at build time, with no script: the home page shows it |
| `/extras/` | `src/pages/extras/`, `src/lib/extras.mjs`, `src/layouts/Extra.astro` | the index lists every extra of `EXTRAS` in its group (built on moonpool, integrations) and links to its page or, with no page, to its chapter of the book; `Extra.astro` puts the label "extra" and the name of the crate on a page; one page per crate, in depth: its module docs, its byte layouts and its code, read with `src/lib/rustdoc.mjs` (`moduleDoc`, `docSection`, `unlink`, `readerCode`, `encodeLayout`, `writerLayout`, `fillBytes`, `constValue`, `itemDoc`, `fieldDocs`, `variantDocs`) and drawn by `src/components/ByteLayout.astro`; the rpc page lays each frame its encoder writes over a golden vector of `crates/moonpool-rpc/tests/fixtures/` (`src/components/FrameLayout.astro`) and reads its status table and admission order with `src/lib/rpc.mjs` |
| `/extras/crates/` | `src/pages/extras/crates/index.astro`, `src/lib/crates.mjs` | one entry per crate of the two README tables, in the groups of the README (the simulator, then the extras): what it is for, when to depend on it, docs.rs, its chapter; `/crates/` redirects |
| `/start/` | `src/pages/start/index.astro` | the routes for a new reader, `book/src/welcome.md`, and the count of chapters in each place; `/guide/` redirects |
| `/start/quick-start/` | `src/pages/start/quick-start/index.astro` | install, the first test, run it, read the report, replay a seed; `/guide/quick-start/` redirects |
| `/reference/` | `src/pages/reference/index.astro` | the chapters of the appendix, then the map of `book/src/index.md` |
| `/<part>/<chapter>.html`, `/llms.html` | `src/pages/[...slug].astro` | each chapter of `book/src/SUMMARY.md`, at its mdbook address |

The site is organised by what moonpool does, not by its examples and its
crates (Pierre, 2026-12-03; plan: https://claude.ai/artifact/TEd21NFYguUw7pM69aTGyg).
A page is named for a technique or a fault family. An example (the register,
the dungeon) never names a page or an entry of the top bar. A new page of a
section goes in `SECTIONS` (`src/lib/sections.mjs`); a page that moves keeps
its old address in `REDIRECTS` (`scripts/redirects.mjs`). `moonpool-journal`,
`moonpool-rpc`, `moonpool-walk` and `moonpool-tla` are extras, and `moonpool-hyper` and
`moonpool-prometheus` are extras as integrations: they are listed only under
`/extras/` (`EXTRAS`) and in the "Extras" table of the README, never in the
three main sections.

## The chapters of the book

- There is no "Guide" on the site. The top bar is Start, Simulation, Faults,
  Bug finding, Playground, Reference, Extras, and each chapter is in one of
  these places (`src/lib/places.mjs`: `HEADS` gives the place of a chapter of
  depth 0 and of its children, `MOVED` the chapters that leave their parent).
  A chapter with no place fails the build. In visible text, write "the
  chapters" or "the book", not "the Guide".
- A page of a place (`place="faults"` on `src/layouts/Doc.astro`) has the
  sidebar of the place (`src/components/Sidebar.astro`): its pages first, then
  its chapters. A live page and a chapter of one place show the same sidebar.
  The pager of a chapter goes through the chapters of its place.
- The chapters stay in `book/src/`. `src/lib/book.mjs` reads `SUMMARY.md` (the
  one source of the order of the chapters), makes each relative link
  absolute (`.md` becomes `.html`), takes the `# Title` off for the title
  block, and puts the table of contents where the chapter has `<!-- toc -->`.
- A link to a `.md` file that is not in `SUMMARY.md` fails the build.
  `scripts/redirects.mjs` then checks each link inside `dist/`.
- The URLs of the book never change: the crate READMEs, `Cargo.toml` and
  docs.rs link to them. `llms.html` keeps its address and its content (the
  paros agents read it). `welcome.html`, `print.html` and `toc.html` redirect.
- The search covers the whole site and opens from the top bar
  (`src/layouts/Base.astro`, `public/site.js`). It is Pagefind: `npm run
  build` indexes the `<main>` of each page (`data-pagefind-body`) into
  `dist/pagefind/`.
- Only plain Markdown in a chapter. The voice of the chapters is in
  `book/AGENTS.md`.

## Facts from the code

A page never holds a copy of code or of a figure that can go stale.
`src/lib/source.mjs` reads them at build time:

- the crate-level doc test of `moonpool` (`crates/moonpool/src/lib.rs`): the
  test of the home page and the quick start;
- the two crate tables of the root `README.md` ("The simulator" and "Extras"): the crate list and the group of each crate;
- the figures of the home page: the `Providers` types, the `Chaos` variants,
  the `assert_*` macros;
- the workspace version: the dependency lines.

`src/lib/lib.test.mjs` checks each reader against the real files.

## Live runs

The rules are in #414 (website makeover), "Animation rules". Each run is a real
moonpool run compiled to wasm; the page draws what the run recorded, and no
simulation logic is in JavaScript. A page shows a recorded run as JSON first
(written by a Rust test, never by hand), so it is complete before the wasm
loads and when it does not load. The address holds the seed (`?seed=256`).
With "reduce motion" on, nothing plays alone.

The engine is `crates/moonpool-wasm-demo`: `run(config)` runs one seed of the
small system of the site (a replicated register) and returns the run as JSON
(`Run` in its `src/engine.rs`). The page side:

- `public/engine.js` and `public/engine-worker.js`: the wasm in a Web Worker,
  made when a run is near the screen or at the first click.
- `public/player.js`: the one player (lanes, messages, faults, down spans,
  checks, controls, the list of events); `public/run-model.js` reads a run
  for it and `src/lib/player.test.mjs` tests that part.
- `tests/site_runs.rs` writes the recorded runs of each page in `src/runs/`
  (one file per page) and fails when a file was stale: commit it.
- `tests/site_numbers.rs` writes the numbers of the pages in
  `src/runs/numbers/`: seeds 1 to 100 of the register under each set of chaos
  surfaces, with and without the planted bug (fault events, replies dropped,
  seeds that found the bug, coverage checks reached), the hints, seeds
  run two times, the simulated time (`time`), the seeds where the
  `buggify!` of the register fires or not (`buggify`), and what the
  invariant read (`invariant`). A fault event is each event of the simulator's chaos, a
  heal and a restart too, so it is not a count of damage. The `buggify!` of
  the register stays on in each row, the row "none" too. The switch of a
  page gives another run (the seed makes other choices), not the same run
  less one fault: a page never says that the rest of the run stays the same. `src/lib/numbers.mjs` reads a file, `src/components/Numbers.astro`
  draws the rows of a fault page. No figure of a page is typed by hand, and a
  sentence that compares two figures must stay true when they change: give
  the two figures, not "more" or "less".
- Each page of a section has the same five parts, in this order: "The
  problem", "What moonpool does", "See it", "The numbers", "The code"
  (`src/layouts/Technique.astro` adds "The chapters"). "See it" has a switch
  that plays the same seed with and without the subject of the page: the
  `without` option of the player (`{ name, off }`, `withPatch` in
  `public/run-model.js`), or the page's own switch (the families of the
  network page, `bit_flip` of the assertions page, the seeds-only mode of
  exploration, the second seed of determinism).
- `scripts/check-site-wasm.sh` (repository root) proves that one config gives
  the same JSON natively and on wasm32. CI runs it.

Pages: the home hero (`public/home.js`), `/embed/register.html` (the run
alone in the frame of the chapter "Simulation in the Browser"), and one script
per page of a section:

| Page | Script | What it adds under the player |
|---|---|---|
| `/simulation/determinism/` | `public/compare.js` | a second run of a seed, side by side |
| `/simulation/same-code/` | `public/same-code.js` | the server's lines and the events of each; a search for a seed that strikes at a hint |
| `/faults/network/` | `public/network.js` | a switch per network fault family (`NETWORK_FAULTS` of the engine) and the faults of each kind |
| `/faults/storage/` | `public/storage.js` | the log of each server as a row of sectors (`log_written`, `log_synced`, `storage_crash_sectors`) |
| `/faults/reboots/` | `public/reboots.js` | each reboot: kind, down, back, the version on its disk |
| `/faults/swarm/` | `public/swarm.js` | eight swarm seeds as rows, a dot per family each drew (`Run.families`, from the `chaos_families` event); a row opens its run |
| `/bugs/assertions/` | `public/assertions.js` | the register's checks (`CHECKS`) turning green seed after seed, a coverage bar; the stop rule is the engine's `coverage` export |
| `/bugs/exploration/` (second live run) | `public/exploration.js` | the recorded tree of an exploration (`tests/exploration_tree.rs`); the bug timeline replays from its `recipe` |
| `/simulation/time/` | `public/time.js` | the longest gaps of simulated time between two events of the run and the calls that waited to the end of their timeout (`clockJumps`, the `call_timed_out` event of the register) |
| `/faults/in-your-code/` | `public/in-your-code.js` | two recorded seeds with no chaos surface, one where the `buggify!` of the register drops replies and one where it drops none; each dropped reply |
| `/bugs/invariants/` | `public/invariants.js` | what the invariant of the register reads, fact by fact, on the recorded run of `/bugs/replay/` (`invariantFacts`; the verdict comes from the report of the run) |
| `/bugs/replay/` | `public/debugging.js` | the report of a failing seed, its replay, and the walk back from the broken invariant (`walkBack` in `public/run-model.js`) |

A page of a section reads its code samples and names from the files
(`excerpt` (with `after` to keep lines past the end marker), `lineWith`, `constList`, `constNames`, `constStr`, `hintLabels` in
`src/lib/source.mjs`), so a sample never goes stale: a marker that is gone
fails the build. Each page lists its chapters, and each chapter links
back to the page.

## One style

- Every page uses `src/layouts/Base.astro` (top bar, footer). A reading page
  uses `src/layouts/Doc.astro`; with a `place` it has the sidebar of the place.
  A chapter is `src/pages/[...slug].astro` on the same layout.
- Colours, fonts and components come from `website/shared/`.
  `website/shared/tokens.css` is the only file with a colour. `base.css`,
  `theme.js` and the fonts are a copy of the paros files: keep them a copy.
  `scripts/sync-shared.mjs` copies `website/shared/` to `public/shared/` and
  `book/src/images/` to `public/images/` at build. `src/styles/site.css` holds
  the layout and prose only.
- Flat: 1px rules, no shadow, no gradient, no radius. Mono labels in capitals,
  numbered panels (`src/components/Panel.astro`), a strip of key figures,
  status chips, box-drawing diagrams.
- The page takes the colours of the logo: navy, cream, and the blue of its
  Earth as the accent (Pierre, 2026-12-03). One colour, one meaning: blue is
  the accent, green "passed" (`--pass`), amber an injected fault, red a failed
  assertion or a dead process, violet simulated time. A mark
  never uses colour alone: it also has a glyph or a label. Each text colour
  has 4.5:1 or more on the page and on a panel (`npm test` checks it).
- A few terminal details: a `$` prompt before the kicker, a block cursor after
  the home title, a terminal frame with the seed around each live run. No
  glow, no scanlines.
- Every page works on a phone. Check each page you change at 390 px and
  1280 px, light and dark, with no horizontal scroll of the page, and put the
  screenshots in the pull request.

## The mark and the links

- The mark is "M1 · the module" (Pierre chose it in #420 (finish)): a module
  on two legs on the sea floor, the sea above it, the pool in its floor.
  `src/components/Mark.astro` draws it in the top bar. `scripts/icons.mjs`
  makes `public/favicon.svg`, `favicon.ico`, `apple-touch-icon.png`,
  `icon-192.png`, `icon-512.png` and `social-card.png` (1200 by 630, with the
  astronaut of `book/src/images/logo.png`) from the mark and the tokens: run
  it by hand and commit the files. `Base.astro` holds the icon links and the
  `og:` tags.
- `scripts/redirects.mjs` checks, after each build: each link inside the
  site, each old book address (each chapter of `SUMMARY.md` at its `.html`,
  each redirect), and each link to the site in the READMEs and the
  `Cargo.toml` files of the repository.

## Writing

ASD-STE100 Simplified Technical English for the new pages. Name a symbol only
if it exists in the code. A code sample comes from a file that CI compiles. No
bench figures and no performance numbers: the numbers of a page count seeds, faults and checks, never time.

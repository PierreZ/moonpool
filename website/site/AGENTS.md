# website/site

The moonpool website. One Astro app, one style for every page, after the paros
site (`PierreZ/paros`, `website/site/` and `website/shared/`). Pierre restarted
it from zero on 2026-12-03 (proposal: https://claude.ai/artifact/SWCjfvxJoSEqxQF9dVXyaX).

Build: `npm ci && npm run build` here (output in `dist/`). Preview: `npm run
dev`. Unit tests: `npm test`. Run all of it inside `nix develop` (the flake
has `nodejs`). `scripts/build-wasm-demo.sh` stages the wasm demo in
`public/wasm-demo/` for the live runs (the home page, `/embed/transfer.html`).

## What the site is for

The reader wants to do simulation and does not know it yet. The site explains
simulation with few words, then shows what moonpool gives. The position, in
Pierre's words: moonpool assumes that you write your code with the simulator,
where other libraries hide it.

| Path | Source | Job |
|---|---|---|
| `/` | `src/pages/index.astro`, `src/components/TransferRun.astro`, `public/transfer.js` | one sentence, one run (a transfer of money that is paid two times, with the bug and fixed, any seed live), one card per feature (each goes to the page that explains it), who moonpool is for with the comparison with madsim and turmoil, the first test |
| `/simulation/`, `/how-it-works/`, `/providers/`, `/fakes/`, `/search/` | `src/lib/tour.mjs`, `src/layouts/Lesson.astro`, `src/pages/<name>/index.astro` | the tour: five pages in order, each answers one question, which is its title. What simulation is; everything is a wait and the clock jumps; the providers; your own fake; how the code guides the search. The last beat of `/search/` is a real tree of timelines of the transfer (`src/components/figures/Forks.astro`, `public/forks.js`, `public/forks-model.js`): recorded first (`src/runs/forks.json`, written by `tests/forks.rs`), then the engine's `forks` export explores another seed and `run` replays the timeline of the bug from its recipe |
| `/search/dungeon/` | `src/pages/search/dungeon/index.astro`, `public/dungeon.js` | the explorer on the dungeon of the exploration example, in the browser (the engine's `explore` and `timeline` exports): every timeline on one chart, the path of the selected one, its floor maps, and the same count of runs with and without the explorer. Recorded first (`src/runs/dungeon*.json`, written by `tests/dungeon.rs`). Pierre asked to keep it (2026-12-03): it is the one page that an example names |
| `/faults/` | `src/pages/faults/index.astro`, `src/components/FaultCatalogue.astro`, `src/lib/faults.mjs` | every fault, one card each, in four groups (network, disk, machines, time and CPU): the real failure it models and the bug it finds |
| `/extras/`, `/extras/rpc/`, `/extras/journal/`, `/extras/walk/`, `/extras/tla/` | `src/lib/extras.mjs`, `src/layouts/Extra.astro`, `src/pages/extras/` | the extras (Pierre, 2026-12-03): four crates beside the simulator (the RPC and the journal on the providers, the walk and the TLA+ check with no simulator; the page of the TLA+ check reads the counter spec and the test of `crates/moonpool-tla/tests/`). One card each on the index, then one page each. A page has the address of its crate and the title of its question; it has one drawing (or, for the journal, live parts that each run the crate), the code of the doc test of the crate, its limits, and the link to its chapter. A crate that leaves the "Extras" table of the README fails the build |
| `/extras/journal/` | `src/pages/extras/journal/index.astro`, `src/components/JournalPart.astro`, `public/journal.js`, `public/journal-model.js` | the journal page: five live parts (the files of bitcask and the keydir, merge, a crash cut in a commit, rot named, twins repaired), each one seed of the real `moonpool-journal` on the simulated disk (the engine's `journal` export, `crates/moonpool-wasm-demo/src/journal.rs`). Recorded first (`src/runs/journal.json`, written by `tests/journal.rs`); "Run the next seed" redraws every part |
| `/docs/` | `src/pages/docs/index.astro`, `src/lib/docs.mjs` | the door to the long text: the quick start, the chapters of the book part by part, the API, the crates of the README |
| `/docs/quick-start/` | `src/pages/docs/quick-start/index.astro` | install, the first test, run it, read the report, replay a seed |
| `/<part>/<chapter>.html`, `/llms.html` | `src/pages/[...slug].astro` | each chapter of `book/src/SUMMARY.md`, at its mdbook address |
| `/embed/transfer.html` | `src/pages/embed/transfer.astro` | a live run alone, in the frame of the chapter "Simulation in the Browser" |

## Rules of the pages (Pierre, 2026-12-03)

- Few words. A page of the tour has at most 300 words and no paragraph of more
  than three sentences. What does not fit is in the book: link to the chapter
  (`p.more`), do not copy it.
- Do not move text of the book or of an old page into a page. Write the page
  for its one question.
- One idea per drawing or animation. A drawing is a component of
  `src/components/figures/`: an SVG with the classes of `.fig` in `site.css`,
  and a caption of one line. With "reduce motion" on it shows its last frame.
- An example is a thing that the reader knows: a transfer of money, a file in
  an object store, a name that resolves. Not a replicated register, not a
  dungeon.
- A page is named for its question or its technique, never for an example or
  a crate.
- State the limits of moonpool on the page where they matter (`aside.limits`).
- Do not put on the site a quote or a figure from another project that you did
  not read in its source. The comparison table of the home page was read in
  the code of the two libraries; its date is on the page. Update the date when
  you check it again.
- A page that is removed keeps its address in `REDIRECTS`
  (`scripts/redirects.mjs`).

## The tour

`TOUR` of `src/lib/tour.mjs` is the one list: the top bar (`src/nav.ts`), the
kicker "N of 5" and the pager of `Lesson.astro` read it. A page of the tour is
a few `h2` steps or an `ol.beats`, each with one drawing or one code sample.

## The fault catalogue

The faults of three enums come from the code (`NetworkFault`, `StorageFault`,
`RebootKind`, read with `variantDocs` of `src/lib/rustdoc.mjs`). `NOTES` of
`src/lib/faults.mjs` holds, by hand, the real failure a fault models and the
bug it finds: a variant with no note fails the build. `MORE` holds the faults that are not a variant of these enums; each names a symbol and its file, and
the build fails when the symbol is gone. The count on the home page is the
count of the catalogue.

## The chapters of the book

- The book is behind Docs. A chapter (`book` on `src/layouts/Doc.astro`) has
  the sidebar of the book (`src/components/Sidebar.astro`): the pages of Docs,
  then the parts and their chapters as in `SUMMARY.md`. The pager follows the
  order of `SUMMARY.md` (`neighbours` of `src/lib/docs.mjs`).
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
- the two crate tables of the root `README.md` ("The simulator" and "Extras"): the crates of Docs;
- the provider traits (`homeFigures().providers`): the table of the providers page;
- the code samples of the tour: a function (`repoFn`), the lines between two
  markers (`excerpt`) or one line (`lineWith`) of a file that CI compiles. A
  marker that is gone fails the build.

The dependency lines are `cargo add --dev moonpool`: Cargo writes the newest
version, so the site shows no version number.

`src/lib/lib.test.mjs` checks each reader against the real files.

## Drawings and live runs

Each picture of the tour is a drawing: it shows the idea and does not
claim to be a run. The stage of the home page is a run: the transfer of
`crates/moonpool-wasm-demo/src/transfer.rs`, recorded (`src/runs/home.json`,
one seed with the planted bug and the same seed without it) and told beat by
beat (`transferBeats` of `public/run-model.js`: each beat is an event of the
run, and each balance comes from the bank). The reader can run any seed. A
live run is a real moonpool run compiled to wasm
(`crates/moonpool-wasm-demo`, `run(config)` returns the run as JSON); the page
draws what the run recorded, and no simulation logic is in JavaScript. The
page side is `public/engine.js` and `public/engine-worker.js` (the wasm in a
Web Worker), `public/player.js` (the one player) and `public/run-model.js`
(reads a run; `src/lib/player.test.mjs` tests it). A page shows a recorded
run first (`src/runs/`, written by a Rust test, never by hand), so it is
complete before the wasm loads. With "reduce motion" on, nothing plays alone.
`/embed/transfer.html` uses the player, the home page `public/transfer.js`,
`/search/` the tree of timelines (`public/forks.js`), `/search/dungeon/` its own script (`public/dungeon.js`), and `/extras/journal/` `public/journal.js`. The seed of a
recorded run is never typed: the Rust test searches the first seed whose run
tells the story of the page.

## One style

- Every page uses `src/layouts/Base.astro` (top bar, footer). A reading page
  uses `src/layouts/Doc.astro`; with `book` it has the sidebar of the book.
  A chapter is `src/pages/[...slug].astro` on the same layout. A page of the
  tour uses `src/layouts/Lesson.astro`.
- Colours, fonts and components come from `website/shared/`.
  `website/shared/tokens.css` is the only file with a colour. `base.css`,
  `theme.js` and the fonts are a copy of the paros files: keep them a copy.
  `scripts/sync-shared.mjs` copies `website/shared/` to `public/shared/` and
  `book/src/images/` to `public/images/` at build. `src/styles/site.css` holds
  the layout and prose only.
- Flat: 1px rules, no soft shadow (a main button has the hard 2px offset of the shared `base.css`), no gradient, no radius. Mono labels in capitals,
  cards, drawings in a 1px frame.
- The page takes the colours of the logo: navy, cream, and the blue of its
  Earth as the accent (Pierre, 2026-12-03). One colour, one meaning: blue is
  the accent, green "passed" (`--pass`), amber an injected fault, red a failed
  assertion or a dead process, violet simulated time. A mark
  never uses colour alone: it also has a glyph or a label. Each text colour
  has 4.5:1 or more on the page and on a panel (`npm test` checks it).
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
bench figures and no performance numbers. No figure of a page is typed by hand: count it in the code.

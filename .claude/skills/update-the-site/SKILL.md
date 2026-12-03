---
name: update-the-site
description: Change the moonpool website (website/site/, an Astro app - the home page, the five pages of the tour, the fault catalogue, Docs with the chapters of The Sim Book) - a page, a drawing, a fault card, a live run, the mark and the icons, the sidebar of the book or the search, the design tokens, CI and deploy - and check it at 390 and 1280 px in light and dark. Use when touching website/, when a chapter link or SUMMARY.md change breaks the site build, or when a change moves a fact that a page reads from the code (the moonpool doc test, the two README crate tables, the fault enums, the provider traits, the code samples of the tour).
---

# Update the site

Read `website/site/AGENTS.md` first: it has the map of the pages, the rules of
the pages (few words, one idea per drawing), the chapters of the book, the
facts that pages read from the code, and the style rules.

## Build and test

```bash
nix develop --command website/site/scripts/build-wasm-demo.sh   # the wasm demo, once
nix develop --command cargo test -p moonpool-wasm-demo --test site_runs --test forks --test dungeon
nix develop --command scripts/check-site-wasm.sh 1 7 42 256   # native = wasm32
nix develop --command bash -c 'cd website/site && npm ci && npm test && npm run build'
```

`npm run build` fails on a link to a missing chapter, on a broken link inside
the site, on an old book address that no longer answers, on a link to the
site in a README or a `Cargo.toml` that has no page, on a fault of the code
with no note in `src/lib/faults.mjs`, and on a marker that a page reads from
the code and that is gone. `site_runs` fails once when the recorded runs of a page
were stale, and writes them again: commit `src/runs/*.json`. `forks` does the same
for the tree of timelines of `/search/` (`src/runs/forks.json`), and `dungeon`
for `/search/dungeon/` (`src/runs/dungeon*.json`).

## A page of the tour

The tour is five pages in order (`TOUR` of `src/lib/tour.mjs`): the top bar,
the kicker and the pager read that list. A page is
`src/pages/<name>/index.astro` on `src/layouts/Lesson.astro`. It answers one
question, in at most 300 words, with one drawing or one code sample per step.
Read each code sample from a file that CI compiles (`repoFn`, `excerpt`,
`lineWith` of `src/lib/source.mjs`), never copy it. Do not move text of the
book into a page: link to the chapter.

## A page of the extras

Add the crate to `EXTRAS` of `src/lib/extras.mjs` (it must be in the "Extras"
table of the root `README.md`) and write
`src/pages/extras/<name>/index.astro` on `src/layouts/Extra.astro`: the
question of the page as its title, one drawing, the code of the doc test of
the crate (`crateDocTest` and `excerpt` of `src/lib/source.mjs`), its limits.
The layout adds the link to the chapter and the pager.

## A drawing

A drawing is a component of `src/components/figures/`: one SVG, one idea, a
caption of one line. Use the classes of `.fig` in `src/styles/site.css` for
each colour; a drawing has no colour of its own. An animation is CSS only and
shows its last frame with "reduce motion" on.

## A fault

A new variant of `NetworkFault`, `StorageFault` or `RebootKind` needs its note
in `NOTES` of `src/lib/faults.mjs` (the real failure it models, the bug it
finds): the build fails without it. A fault that is not a variant of these
enums goes in `MORE`, with a symbol and its file.

## A live run

1. Add the page's configs to `pages()` in
   `crates/moonpool-wasm-demo/tests/site_runs.rs` and run the test twice.
2. Inline the JSON in the page (`<script type="application/json">`, with `<`
   escaped) and mount the player: `mount(root, run, opts)` from
   `public/player.js`, as `src/pages/embed/transfer.astro` does. The home page has its own stage
   (`src/components/TransferRun.astro`, `public/transfer.js`): it tells a run
   beat by beat (`transferBeats` of `public/run-model.js`).
3. If the player needs a fact that the run does not hold, add a `tracing`
   event to the scenario or a field to `Run` (`src/engine.rs`, bump `MODEL`),
   then read it in `public/run-model.js` with a test in
   `src/lib/player.test.mjs`. Never compute it in JavaScript.

## The trees of timelines

`/search/` ends with a real tree of timelines of the transfer
(`src/components/figures/Forks.astro`, `public/forks.js`,
`public/forks-model.js`, the engine's `forks` export). `/search/dungeon/`
(`public/dungeon.js`, the engine's `explore` and `timeline` exports) is the
one page that an example names. Both show a recorded tree first, written by
`tests/forks.rs` and `tests/dungeon.rs`. `/embed/transfer.html` is a live run
alone, for the frame of a chapter of the book.

## The mark, the icons and the social card

The mark is `src/components/Mark.astro` (one colour, `currentColor`). After a
change to the mark or to the accent, run `node website/site/scripts/icons.mjs`
(it needs Playwright) and commit what it writes in `public/`: the favicons
and `social-card.png`. `npm test` fails while `public/favicon.svg` does not
match the mark.

## Look at it

Serve `dist/` under `/moonpool/` and take screenshots with Playwright at 390
and 1280 px, `colorScheme` light and dark. Check that
`document.documentElement.scrollWidth` is not more than `clientWidth`. Put the
screenshots in the pull request.

```bash
mkdir -p /tmp/serve && ln -sfn "$PWD/website/site/dist" /tmp/serve/moonpool
(cd /tmp/serve && python3 -m http.server 8765) &
```

## Rules that are easy to break

- `website/shared/tokens.css` is the only file with a colour. Do not edit
  `base.css` or `theme.js`: they are copies of the paros files.
- The URL of a chapter never changes. A page that is removed keeps its
  address in `REDIRECTS` of `scripts/redirects.mjs`.
- No simulation logic in JavaScript: a page draws a recorded run, then the
  same run from wasm. A recorded run is written by a Rust test.
- A pull request that touches only `website/`, `book/` or Markdown runs only
  the `website` job of CI (the `scope` job in `.github/workflows/rust.yml`).

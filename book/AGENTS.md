# Moonpool Book

## Writing Style

- **Language**: ASD-STE100 Simplified Technical English most of the time. Short sentences (20 words for procedures, 25 for descriptions), one idea per sentence, active voice, present tense, one word for one meaning. Procedures are numbered steps with one action each.
- **Voice**: Senior colleague explaining at a whiteboard over coffee. Use "we"/"our" naturally. Direct, warm, technically authoritative. Like a great conference talk, not a textbook.
- **Narrative flow**: Every chapter is a journey, not a list of facts. Use questions as transitions ("But what happens when...?"). Build mental models progressively. Each paragraph sets up the next.
- **Bold for emphasis**, never italics or em dashes. No semicolons for style.
- **Concrete over abstract**: Use specific numbers ("5-10 million simulation runs per night", "2,000-machine service with 10+ crashes per day"). Name real systems (FoundationDB, TigerBeetle, Antithesis).
- **Named concepts stick**: "The Sequential Luck Problem", "The Provider Pattern", "Fork at Discovery"
- **Code examples**: Context → Code → Explanation. Comments explain WHY, not WHAT.
- **Keep `<!-- toc -->`** marker after the `# Title` in every chapter: the site build puts the table of contents of the page there.
- **Chapter length**: 400-1200 words depending on topic density. Sub-sections can be shorter (300-600 words). Appendix chapters use structured reference format (tables, lists).
- **No standard footer or sign-off** (this is a book, not blog posts).
- **References**: Link to external resources inline as part of the argument, not in a list at the end. Link to moonpool source code where helpful.

## Anti-patterns

Never use: "delve into", "dive deep", "in the world of", "it's worth noting", "Let's explore", "In this chapter we will". No meta-commentary about the chapter itself. No filler sentences that sound insightful but say nothing ("The pattern is clear", "Understanding this changes everything").

## Structure

The book lives in `book/src/` with chapters organized into:
- **Foreword**: Project status
- **Part I (Why)**: Motivation and philosophy
- **Part II (Foundations)**: Determinism, providers, process/workload
- **Part II** also holds "Same Code in Production and Simulation", the design rule behind providers and `hint!`
- **Part III (Building)**: First simulation, process groups, chaos (buggify, `hint!`, swarm testing, attrition, outages, network/storage/CPU faults, custom injectors), assertions, invariants, metrics, debugging
- **Part IV (Integration)**: Standalone moonpool-sim, mock boundaries, axum example
- **Part V (Networking)**: Raw TCP simulation through `NetworkProvider`, moonpool-rpc
- **Part VI (Building on Top)**: Multiverse exploration, moonpool-journal
- **Appendix**: Reference tables, glossary, configuration

## Adding or Renaming Chapters

When adding, removing, or renaming chapters, update **all** of these:
1. `book/src/SUMMARY.md` — the table of contents (controls navigation and build order)
2. `book/src/index.md` — the sitemap with one-line summaries per chapter
3. Any cross-references in other chapters that link to renamed/renumbered files

## Commands

The book is part of the site: one Astro app in `website/site/` reads the
chapters from `book/src/` and keeps the old address of each one
(`part3-building/08-buggify.html`). Each chapter sits in one place of the
top bar (`website/site/src/lib/places.mjs`); a new chapter of depth 0 needs
its place there, or the build fails. Read `website/site/AGENTS.md`.

```bash
# Build the site with the book (links between chapters are checked)
nix develop --command bash -c 'cd website/site && npm ci && npm run build'

# Serve locally with hot reload
nix develop --command bash -c 'cd website/site && npm run dev'
```

Only plain Markdown works in a chapter: no mdbook preprocessor syntax. Link to
another chapter by its relative `.md` path. A link to a missing chapter fails
the build.

## Context Sources

The book draws from 22 context sources in `~/workspace/claude/simulation-context-extract/`:
- 6 talk recaps (Will Wilson, Lawrie Green, Pierre Zemb)
- 4 Antithesis blog post recaps (Zelda, Castlevania, Gradius, Metroid)
- 7 own blog post recaps (Pierre Zemb)
- 5 research gist recaps (BUGGIFY, Oxide mocks, assertions, OSS instrumentation)
- 1 master synthesis (SUMMARY.md)

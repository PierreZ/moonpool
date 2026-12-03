// After `astro build` (#415 (new site with the book)):
//
// 1. Write the redirects of the old mdbook addresses that have no page now:
//    `welcome.html` goes to the home page, `print.html` and `toc.html` to
//    Docs. An mdbook chapter keeps its own address, so it needs none. A site
//    page that is gone (`REDIRECTS`) keeps its address too.
// 2. Check each link inside the site: a link to a page or a file of the site
//    that is not in dist/ fails the build.
// 3. Check that each old book address still answers (#420 (finish)): the
//    `.html` of each chapter of SUMMARY.md, and each redirect.
// 4. Check each link to the site in the READMEs and the Cargo.toml files of
//    the repository: the crates and docs.rs link to these pages.
import { existsSync, mkdirSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { chapters, pathOf, ROOT } from "../src/lib/book.mjs";

const SITE = "https://pierrez.github.io/moonpool/";

const BASE = "/moonpool/";
const dist = fileURLToPath(new URL("../dist/", import.meta.url));

// Each address that the site had before the restart of 2026-12-03 (the
// five pages of the tour, the faults, Docs) goes to the page that has its
// subject now. The crates and docs.rs link to some of them.
export const REDIRECTS = {
  "welcome.html": "", "print.html": "docs/", "toc.html": "docs/",
  "embed/register.html": "embed/transfer.html",
  "guide/index.html": "docs/", "guide/quick-start/index.html": "docs/quick-start/",
  "start/index.html": "docs/", "start/quick-start/index.html": "docs/quick-start/",
  "reference/index.html": "docs/", "crates/index.html": "docs/",
  "extras/index.html": "docs/", "extras/crates/index.html": "docs/",
  "extras/journal/index.html": "part5-building-on-top/08-journal.html", "extras/rpc/index.html": "part4-networking/02-rpc.html",
  "playground/index.html": "search/dungeon/", "playground/dungeon/index.html": "search/dungeon/",
  "techniques/index.html": "",
  "simulation/determinism/index.html": "simulation/", "techniques/determinism/index.html": "simulation/",
  "simulation/time/index.html": "how-it-works/",
  "simulation/same-code/index.html": "providers/", "techniques/same-code/index.html": "providers/",
  "faults/network/index.html": "faults/", "techniques/network/index.html": "faults/",
  "faults/storage/index.html": "faults/", "techniques/storage/index.html": "faults/",
  "faults/reboots/index.html": "faults/", "techniques/reboots/index.html": "faults/",
  "faults/swarm/index.html": "search/", "techniques/swarm/index.html": "search/",
  "faults/in-your-code/index.html": "search/",
  "bugs/index.html": "search/",
  "bugs/assertions/index.html": "search/", "techniques/assertions/index.html": "search/",
  "bugs/invariants/index.html": "part3-building/17-events-and-invariants.html",
  "bugs/exploration/index.html": "search/dungeon/", "techniques/exploration/index.html": "search/dungeon/",
  "bugs/replay/index.html": "part3-building/20-debugging.html", "techniques/debugging/index.html": "part3-building/20-debugging.html",
};

// The script keeps the query and the fragment of the old address (a link to
// one exploration is `?seed=..&runs=..`); the meta tag is for a browser
// without scripts.
export function redirectPage(to) {
  return `<!doctype html><html lang="en"><head><meta charset="utf-8"><title>Moved</title>` +
    `<script>location.replace(${JSON.stringify(to)} + location.search + location.hash)</script>` +
    `<meta http-equiv="refresh" content="0; url=${to}"><link rel="canonical" href="${to}"></head>` +
    `<body><a href="${to}">${to}</a></body></html>\n`;
}

/**
 * The old book addresses (relative to the site) that are not in dist/: each
 * chapter of SUMMARY.md at its mdbook `.html` address, and each redirect.
 */
export function deadBookUrls(files, exists) {
  return [...new Set([...files.map(pathOf), ...Object.keys(REDIRECTS)])].filter((p) => !exists(p));
}

/** The pages of the site (relative, `index.html` added) that a text links to. */
export function siteLinks(text) {
  return [...text.matchAll(/https:\/\/pierrez\.github\.io\/moonpool\/([^)\s"'>]*)/g)].map((m) => {
    const path = m[1].split(/[?#]/)[0];
    return path === "" || path.endsWith("/") ? path + "index.html" : path;
  });
}

/** The internal links of one page that point at no file of dist/. */
export function brokenLinks(html, exists) {
  const out = [];
  for (const m of html.matchAll(/\s(?:href|src)="([^"]+)"/g)) {
    const link = m[1].replace(/&amp;/g, "&");
    if (!link.startsWith(BASE)) continue;
    let path = decodeURI(link.slice(BASE.length).split(/[?#]/)[0]);
    if (path === "" || path.endsWith("/")) path += "index.html";
    if (!exists(path)) out.push(link);
  }
  return out;
}

/**
 * The code blocks of one page that carry a colour theme of their own: a
 * `<Code>` without `theme="css-variables"` ignores the tokens of the site.
 */
export function foreignThemes(html) {
  return [...html.matchAll(/<pre class="astro-code ([\w-]+)"/g)].map((m) => m[1]).filter((t) => t !== "css-variables");
}

function walk(dir) {
  return readdirSync(dir).flatMap((n) => {
    const p = join(dir, n);
    return statSync(p).isDirectory() ? walk(p) : [p];
  });
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  for (const [from, to] of Object.entries(REDIRECTS)) {
    if (existsSync(join(dist, from))) throw new Error(`${from} is a page: it needs no redirect`);
    mkdirSync(dirname(join(dist, from)), { recursive: true });
    writeFileSync(join(dist, from), redirectPage(BASE + to));
  }
  const bad = [];
  for (const file of walk(dist).filter((f) => f.endsWith(".html"))) {
    // pagefind/ is written after this check; the search script loads it.
    const links = brokenLinks(readFileSync(file, "utf8"), (p) => p.startsWith("pagefind/") || existsSync(join(dist, p)));
    for (const l of links) bad.push(`${file.slice(dist.length)} -> ${l}`);
    for (const t of foreignThemes(readFileSync(file, "utf8"))) bad.push(`${file.slice(dist.length)}: a code block in theme ${t}, not css-variables`);
  }
  for (const p of deadBookUrls(chapters().map((c) => c.file), (p) => existsSync(join(dist, p)))) {
    bad.push(`the old book address ${BASE}${p} no longer answers`);
  }
  const docs = ["README.md", "Cargo.toml", ...readdirSync(join(ROOT, "crates")).flatMap((c) => [`crates/${c}/README.md`, `crates/${c}/Cargo.toml`])];
  for (const doc of docs.filter((d) => existsSync(join(ROOT, d)))) {
    for (const p of siteLinks(readFileSync(join(ROOT, doc), "utf8"))) {
      if (!existsSync(join(dist, p))) bad.push(`${doc} -> ${SITE}${p}`);
    }
  }
  if (bad.length) {
    console.error(`broken links or code themes inside the site:\n  ${bad.join("\n  ")}`);
    process.exit(1);
  }
  console.log(`redirects written; every link inside the site has its target; every old book address answers; every link to the site in the READMEs answers`);
}

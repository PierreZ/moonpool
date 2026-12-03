// Unit tests of the build-time helpers: `npm test` (node --test).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { chapters, parseSummary, pathOf, placeToc, rewriteLinks, splitCode, takeTitle, tocHtml } from "./book.mjs";
import { bookChapters, DOCS_PAGES, neighbours, shelf } from "./docs.mjs";
import { TOUR, tourStop } from "./tour.mjs";
import { EXTRAS, extraStop, unknownExtras } from "./extras.mjs";
import { builderCall, crateDocTest, moonpoolDocTest, moonpoolReadmeCrates, readmeCrates } from "./source.mjs";

const BASE = "/moonpool/";
const KNOWN = new Set(["index.md", "welcome.md", "part1/a.md", "part2/b.md"]);

test("parseSummary reads prefix chapters, parts and nesting", () => {
  const list = parseSummary(
    "# Summary\n\n[Welcome](./welcome.md)\n\n# Part I: Why\n\n- [A](./part1/a.md)\n  - [B](./part2/b.md)\n\n---\n",
  );
  assert.deepEqual(list, [
    { title: "Welcome", file: "welcome.md", depth: 0, part: "" },
    { title: "A", file: "part1/a.md", depth: 0, part: "Part I: Why" },
    { title: "B", file: "part2/b.md", depth: 1, part: "Part I: Why" },
  ]);
});

test("the real SUMMARY.md names each chapter once, and each file exists", () => {
  const list = chapters();
  assert.ok(list.length >= 80, `only ${list.length} chapters`);
  assert.equal(new Set(list.map((c) => c.file)).size, list.length);
  assert.ok(list.some((c) => c.file === "llms.md"));
});

test("a chapter keeps its mdbook address", () => {
  assert.equal(pathOf("part3-building/08-buggify.md"), "part3-building/08-buggify.html");
  assert.equal(pathOf("llms.md"), "llms.html");
});

test("rewriteLinks makes links absolute and keeps anchors", () => {
  const md = "See [b](../part2/b.md#x), [w](../welcome.md), [img](images/l.png) and [web](https://x.y/a.md).";
  assert.equal(
    rewriteLinks(md, "part1/a.md", BASE, KNOWN),
    "See [b](/moonpool/part2/b.html#x), [w](/moonpool/docs/), [img](/moonpool/part1/images/l.png) and [web](https://x.y/a.md).",
  );
});

test("rewriteLinks handles reference links and html attributes, not code", () => {
  const md = '[r]: ./b.md\n<a href="../part1/a.md">a</a>\n`[c](./x.md)`\n```\n[d](./y.md)\n```\n';
  assert.equal(
    rewriteLinks(md, "part2/c.md", BASE, KNOWN),
    '[r]: /moonpool/part2/b.html\n<a href="/moonpool/part1/a.html">a</a>\n`[c](./x.md)`\n```\n[d](./y.md)\n```\n',
  );
});

test("rewriteLinks refuses a link to a missing chapter", () => {
  assert.throws(() => rewriteLinks("[x](./nope.md)", "part1/a.md", BASE, KNOWN), /not a chapter/);
});

test("splitCode keeps the text whole", () => {
  const md = "a `b` c\n```rust\nlet x = 1;\n```\nd";
  assert.equal(splitCode(md).map(([t]) => t).join(""), md);
  assert.deepEqual(splitCode(md).map(([, c]) => c), [false, true, false, true, false]);
});

test("takeTitle takes the first heading only when it opens the file", () => {
  assert.deepEqual(takeTitle("# Hello\n\nbody"), { title: "Hello", body: "body" });
  assert.equal(takeTitle("text\n# Late\n").title, undefined);
});

test("the table of contents nests levels 2 to 4 and replaces the marker", () => {
  const hs = [
    { depth: 2, slug: "a", text: "A" },
    { depth: 3, slug: "b", text: "B <x>" },
    { depth: 2, slug: "c", text: "C" },
    { depth: 5, slug: "d", text: "D" },
  ];
  const toc = tocHtml(hs);
  assert.match(toc, /<ul><li><a href="#a">A<\/a><ul><li><a href="#b">B &lt;x&gt;<\/a><\/li><\/ul><\/li><li><a href="#c">C<\/a><\/li><\/ul>/);
  assert.ok(!toc.includes("#d"));
  assert.equal(placeToc("<p>x</p><!-- toc --><p>y</p>", []), "<p>x</p><p>y</p>");
});

test("each chapter of the book is in Docs once, and the pager follows SUMMARY.md", () => {
  const list = bookChapters();
  assert.equal(list.length, chapters().length - 2, "every chapter but the two index files");
  const tree = shelf();
  const flat = (nodes) => nodes.flatMap((n) => [n.path, ...flat(n.children)]);
  assert.deepEqual(tree.flatMap((p) => flat(p.chapters)), list.map((c) => pathOf(c.file)));
  const chaos = flat(tree.flatMap((p) => p.chapters.filter((n) => n.path === "part3-building/07-chaos.html")));
  assert.ok(chaos.includes("part3-building/10-network-faults.html"), "a chapter keeps its children");
  assert.equal(neighbours(list[0].file).prev, undefined);
  assert.deepEqual(neighbours(list[1].file).prev, list[0]);
  assert.deepEqual(neighbours(list[1].file).next, list[2]);
  assert.throws(() => neighbours("nope.md"), /not a chapter/);
  assert.deepEqual(DOCS_PAGES.map((p) => p.path), ["docs/", "docs/quick-start/"]);
});

test("the tour has five pages in order, each with its number and its neighbours", () => {
  assert.deepEqual(TOUR.map((t) => t.path), ["simulation/", "how-it-works/", "providers/", "fakes/", "search/"]);
  TOUR.forEach((t, i) => {
    const { stop, number, prev, next } = tourStop(t.path);
    assert.equal(stop, t);
    assert.equal(number, i + 1);
    assert.equal(prev, TOUR[i - 1]);
    assert.equal(next, TOUR[i + 1]);
  });
  assert.throws(() => tourStop("nothing/"), /not a page of TOUR/);
});

test("crateDocTest takes the first rust block and drops hidden lines", () => {
  const src = "//! Intro\n//!\n//! ```rust\n//! let a = 1;\n//! # let hidden = 2;\n//! ```\n//! ```toml\n//! x\n//! ```\nfn main() {}\n";
  assert.equal(crateDocTest(src), "let a = 1;");
});

test("the moonpool doc test has the builder call the home page shows", () => {
  const call = builderCall(moonpoolDocTest());
  assert.match(call, /^let report = SimulationBuilder::new\(\)/);
  assert.match(call, /\.run\(\)\?;/);
  assert.match(call, /assert_eq!\(report\.failed_runs, 0\);$/);
});

test("the two crate tables of the README give each crate its group", () => {
  const rows = moonpoolReadmeCrates();
  assert.ok(rows.length >= 10);
  const group = (name) => rows.find((r) => r.name === name)?.group;
  for (const name of ["moonpool", "moonpool-core", "moonpool-sim", "moonpool-explorer"]) assert.equal(group(name), "simulator", name);
  for (const name of ["moonpool-journal", "moonpool-rpc", "moonpool-walk", "moonpool-tla", "moonpool-hyper", "moonpool-prometheus"]) assert.equal(group(name), "extras", name);
});

test("readmeCrates takes the group of a row from the heading of its table", () => {
  const table = (name) => `| Crate | Purpose | Published |\n|--|--|--|\n| \`${name}\` | x | yes |\n`;
  const rows = readmeCrates(`## Crates\n\n### The simulator\n\n${table("a")}\n### Extras\n\ntext\n\n${table("b")}\n## After\n\n| \`c\` | not a crate table | no |\n`);
  assert.deepEqual(rows.map((r) => [r.name, r.group]), [["a", "simulator"], ["b", "extras"]]);
  assert.throws(() => readmeCrates("no table"), /no crate table/);
  assert.throws(() => readmeCrates(`### Add-ons\n\n${table("a")}`), /a crate table under "Add-ons"/);
  // A separator row with a space after it, and a heading inside a code block.
  const odd = readmeCrates("### Extras\n\n```sh\n# The simulator\n```\n\n| Crate | Purpose | Published |\n|--|--|--| \r\n| `b` | x | no |\n");
  assert.deepEqual(odd.map((r) => [r.name, r.group]), [["b", "extras"]]);
});

test("tokens.css: each text colour has 4.5:1 or more on the page and on a panel", () => {
  const css = readFileSync(new URL("../../../shared/tokens.css", import.meta.url), "utf8");
  const themes = [
    css.slice(css.indexOf(":root {"), css.indexOf("@media (prefers-color-scheme: dark)")),
    css.slice(css.lastIndexOf(':root[data-theme="goyo-dark"]')),
  ];
  const lum = (hex) => {
    const [r, g, b] = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16) / 255).map((c) => (c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4));
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  };
  const ratio = (a, b) => { const [x, y] = [lum(a), lum(b)].sort((m, n) => n - m); return (x + 0.05) / (y + 0.05); };
  for (const block of themes) {
    const tok = Object.fromEntries([...block.matchAll(/--([a-z-]+):\s*(#[0-9a-f]{6});/g)].map((m) => [m[1], m[2]]));
    for (const fg of ["fg", "muted", "accent", "pass", "fault", "fail", "info", "syn-keyword", "syn-string", "syn-comment", "syn-constant"]) {
      for (const bg of ["bg", "panel"]) {
        const r = ratio(tok[fg], tok[bg]);
        assert.ok(r >= 4.5, `--${fg} on --${bg}: ${r.toFixed(2)}:1`);
      }
    }
    assert.ok(ratio(tok["accent-fg"], tok.accent) >= 4.5, "--accent-fg on --accent");
  }
});

test("the home figures are counted in the code", async () => {
  const { homeFigures, enumVariants } = await import("./source.mjs");
  const f = homeFigures();
  assert.ok(f.providers.includes("TimeProvider") && f.providers.includes("StorageProvider"));
  assert.ok(f.chaos.includes("Network") && f.chaos.includes("Attrition"));
  assert.ok(f.assertions.includes("assert_sometimes"));
  assert.deepEqual(enumVariants("pub enum E {\n    /// doc\n    A(u8),\n    B {\n        x: u8,\n    },\n}\n", "E"), ["A", "B"]);
});

test("rustFn takes one top-level function, and the pages' functions exist", async () => {
  const { rustFn, repoFn } = await import("./source.mjs");
  const src = "use x;\n\nfn main() {\n    if a {\n    }\n}\n\nfn other() {}\n";
  assert.equal(rustFn(src, "main"), "fn main() {\n    if a {\n    }\n}");
  assert.throws(() => rustFn(src, "nope"));
  assert.equal(rustFn("pub async fn a() {\n}\n", "a"), "pub async fn a() {\n}");
  assert.match(repoFn("crates/moonpool/examples/retrying_worker.rs", "fetch_with_retry"), /sleep/);
});

test("the engine's fault tables and the hints of the transfer read from the code", async () => {
  const { constList, constNames, constStr, hintLabels, lineWith, repoFile } = await import("./source.mjs");
  const engine = repoFile("crates/moonpool-wasm-demo/src/engine.rs");
  assert.ok(constNames(engine, "NETWORK_FAULTS").includes("partition"));
  assert.ok(constNames(engine, "STORAGE_FAULTS").includes("crash_damage"));
  // rustfmt puts a long tuple on its own lines: the name is still read.
  assert.ok(constNames(engine, "STORAGE_FAULTS").includes("dropped_mutation_discard"));
  assert.deepEqual(constNames("pub const X: &[(&str, u8)] = &[\n    (\n        \"a_long\",\n        1,\n    ),\n    (\"b\", 2),\n];", "X"), ["a_long", "b"]);
  assert.match(constStr(engine, "HINT_STRUCK"), /^hint: /);
  assert.throws(() => constStr(engine, "NO_SUCH_CONST"));
  const transfer = repoFile("crates/moonpool-wasm-demo/src/transfer.rs");
  assert.deepEqual(hintLabels(transfer), ["bank: transfer written, not synced", "bank: transfer durable, reply not sent"]);
  assert.match(lineWith(transfer, "file.sync_all()"), /sync_all/);
  assert.throws(() => lineWith(transfer, "no such line"));
  assert.ok(constList(transfer, "CHECKS").includes("the bank drops a damaged frame"));
  assert.throws(() => constList(transfer, "NO_SUCH_LIST"));
});

test("excerpt takes the lines between two markers, without their indent", async () => {
  const { excerpt } = await import("./source.mjs");
  const text = "fn a() {\n    let x = 1;\n    if x {\n        y();\n    }\n}\n";
  assert.equal(excerpt(text, "if x", "    }"), "if x {\n    y();\n}");
  assert.throws(() => excerpt(text, "nope", "}"));
  assert.equal(excerpt(text, "y();", "y();", 1), "    y();\n}", "after takes more lines");
});

test("the fault catalogue has each fault of the code, with its notes", async () => {
  const { catalogue, NOTES, MORE, words } = await import("./faults.mjs");
  const groups = catalogue();
  assert.deepEqual(groups.map((g) => g.key), ["network", "disk", "machines", "time"]);
  const faults = groups.flatMap((g) => g.faults);
  // A note for a variant that is gone from the code is deleted with it.
  const more = Object.values(MORE).flat().length;
  assert.equal(faults.length, Object.keys(NOTES).length + more);
  for (const name of Object.keys(NOTES)) assert.ok(faults.some((f) => f.name === words(name)), name);
  for (const f of faults) assert.ok(f.models.length > 10 && f.finds.length > 10, f.name);
  assert.equal(new Set(faults.map((f) => f.id)).size, faults.length, "each fault has its own anchor");
  assert.equal(words("DroppedMutationDiscard"), "dropped mutation discard");
});

test("each extra is a crate of the Extras table of the README, with a chapter of the book", () => {
  assert.deepEqual(unknownExtras(), []);
  assert.deepEqual(unknownExtras([{ name: "moonpool-rpc", group: "extras" }]), ["moonpool-journal", "moonpool-walk", "moonpool-tla"]);
  const files = chapters().map((c) => pathOf(c.file));
  EXTRAS.forEach((e, i) => {
    assert.ok(files.includes(e.chapter), e.chapter);
    const { stop, prev, next } = extraStop(e.path);
    assert.equal(stop, e);
    assert.equal(prev, EXTRAS[i - 1]);
    assert.equal(next, EXTRAS[i + 1]);
  });
  assert.throws(() => extraStop("extras/nothing/"), /not a page of EXTRAS/);
});

test("each script of the pages parses", async () => {
  // A page script has no unit test of its own: a quote that is lost in an
  // edit must fail here, not in the browser of a reader.
  const { readdirSync } = await import("node:fs");
  const { execFileSync } = await import("node:child_process");
  const { fileURLToPath } = await import("node:url");
  const dir = new URL("../../public/", import.meta.url);
  const scripts = readdirSync(dir).filter((f) => f.endsWith(".js"));
  assert.ok(scripts.includes("dungeon.js") && scripts.includes("forks.js"), scripts.join(" "));
  for (const f of scripts) execFileSync(process.execPath, ["--check", fileURLToPath(new URL(f, dir))], { stdio: "pipe" });
});

test("each assertion of the report of the quick start is in the code", async () => {
  // The report is one run of the doc test, saved by hand: a message that
  // leaves the code must fail here, so the sample is run again.
  const { readdirSync } = await import("node:fs");
  const root = new URL("../../../../", import.meta.url);
  const report = readFileSync(new URL("website/site/src/samples/quick-start-report.txt", root), "utf8");
  const names = [...report.matchAll(/^\s+✓\s+\w+\s+"([^"]+)"/gm)].map((m) => m[1].replace(/\.\.\.$/, ""));
  assert.ok(names.length >= 4, names.join(" | "));
  const walk = (dir) => readdirSync(new URL(dir, root), { withFileTypes: true }).flatMap((e) => (e.isDirectory() ? walk(`${dir}${e.name}/`) : e.name.endsWith(".rs") ? [readFileSync(new URL(dir + e.name, root), "utf8")] : []));
  const code = [...walk("crates/moonpool/src/"), ...walk("crates/moonpool-sim/src/")].join("\n");
  for (const name of names) assert.ok(code.includes(name), `"${name}" of the report is not in the code`);
});

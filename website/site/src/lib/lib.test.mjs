// Unit tests of the build-time helpers: `npm test` (node --test).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { chapters, parseSummary, pathOf, placeToc, rewriteLinks, splitCode, takeTitle, tocHtml } from "./book.mjs";
import { CRATE_NOTES, crateEntries } from "./crates.mjs";
import { EXTRAS, EXTRA_KINDS } from "./extras.mjs";
import { PLACES, placed, placedChapters, placeOfChapter, shelf } from "./places.mjs";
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
    "See [b](/moonpool/part2/b.html#x), [w](/moonpool/start/), [img](/moonpool/part1/images/l.png) and [web](https://x.y/a.md).",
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

test("each chapter of the book has one place, and the pager stays in the place", () => {
  const list = placedChapters();
  assert.equal(list.length, chapters().length - 2, "every chapter but the two index files");
  for (const p of PLACES) assert.ok(list.some((c) => c.place === p.key), `${p.name} has no chapter`);
  const of = (file) => list.find((c) => c.file === file).place;
  assert.equal(of("part3-building/10-network-faults.md"), "faults");
  assert.equal(of("part5-building-on-top/03-frontier-controller.md"), "bugs");
  assert.equal(of("part4-networking/01-simulating-network.md"), "simulation");
  for (const e of EXTRAS) assert.equal(of(e.chapter), "extras", e.chapter);
  // The pager of a chapter goes through the chapters of its place only.
  const { place, prev, next } = placeOfChapter("part3-building/10-network-faults.md");
  assert.equal(place.key, "faults");
  assert.equal(of(prev.file), "faults");
  assert.equal(of(next.file), "faults");
  assert.equal(placeOfChapter(list.find((c) => c.place === "reference").file).prev, undefined);
});

test("placed gives a child the place of its parent, and a moved chapter its own", () => {
  const list = parseSummary("[W](./welcome.md)\n- [A](./a.md)\n  - [B](./b.md)\n  - [C](./c.md)\n  - [D](./d.md)\n");
  const out = placed(list, { "a.md": "faults" }, { "c.md": "extras" });
  assert.deepEqual(out.map((c) => [c.file, c.place, c.depth]), [["a.md", "faults", 0], ["b.md", "faults", 1], ["c.md", "extras", 0], ["d.md", "faults", 1]]);
  // The children of a moved chapter go with it, one level under it.
  const deep = parseSummary("- [A](./a.md)\n  - [B](./b.md)\n    - [C](./c.md)\n  - [D](./d.md)\n- [E](./e.md)\n");
  const lifted = placed(deep, { "a.md": "faults", "e.md": "bugs" }, { "b.md": "extras" });
  assert.deepEqual(lifted.map((c) => [c.file, c.place, c.depth]), [["a.md", "faults", 0], ["b.md", "extras", 0], ["c.md", "extras", 1], ["d.md", "faults", 1], ["e.md", "bugs", 0]]);
  assert.throws(() => placed(list, {}, {}), /a\.md has no place/);
  assert.throws(() => placed(list, { "a.md": "faults", "gone.md": "bugs" }, {}), /names \[gone\.md\]/);
});

test("the sidebar of a place has its pages, then its chapters as a tree", () => {
  const { pages, chapters: tree } = shelf("faults");
  assert.deepEqual(pages.map((p) => p.path).slice(0, 2), ["faults/", "faults/network/"]);
  const chaos = tree.find((n) => n.path === "part3-building/07-chaos.html");
  assert.ok(chaos.children.some((n) => n.path === "part3-building/10-network-faults.html"));
  assert.ok(shelf("extras").pages.some((p) => p.path === "extras/crates/"));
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

test("the crate table of the README and the notes name the same crates", () => {
  const rows = moonpoolReadmeCrates();
  assert.ok(rows.length >= 10);
  const entries = crateEntries(rows);
  // The two tables of the README: the simulator, then the extras.
  const group = (name) => rows.find((r) => r.name === name)?.group;
  for (const name of ["moonpool", "moonpool-core", "moonpool-sim", "moonpool-explorer"]) assert.equal(group(name), "simulator", name);
  for (const name of ["moonpool-journal", "moonpool-rpc", "moonpool-walk", "moonpool-tla", "moonpool-hyper", "moonpool-prometheus"]) assert.equal(group(name), "extras", name);
  const names = new Set(chapters().map((c) => c.file));
  for (const e of entries) assert.ok(names.has(e.chapter), `${e.name}: chapter ${e.chapter} is not in SUMMARY.md`);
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

test("every extra names a chapter of the book, and a crate of the extras table", () => {
  const files = new Set(chapters().map((c) => c.file));
  const rows = moonpoolReadmeCrates();
  for (const e of EXTRAS) {
    assert.ok(files.has(e.chapter), `${e.name}: ${e.chapter} is not in SUMMARY.md`);
    assert.equal(rows.find((r) => r.name === e.crate)?.group, "extras", `${e.crate} is not in the Extras table of the README`);
    assert.ok(EXTRA_KINDS.some((k) => k.kind === e.kind), `${e.name}: kind ${e.kind}`);
  }
  // The other direction: a published crate of the Extras table is on the extras page.
  // `moonpool-rpc-derive` is a part of the entry of `moonpool-rpc`.
  for (const r of rows.filter((r) => r.group === "extras" && r.published && r.name !== "moonpool-rpc-derive")) {
    assert.ok(EXTRAS.some((e) => e.crate === r.name), `${r.name} has no entry in EXTRAS`);
  }
});

test("crateEntries fails on a crate with no note", () => {
  const rows = readmeCrates("### Extras\n\n| Crate | Purpose | Published |\n|--|--|--|\n| `new-crate` | x | yes |\n");
  assert.throws(() => crateEntries(rows, CRATE_NOTES), /no note for \[new-crate\]/);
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
  assert.match(repoFn("crates/moonpool-wasm-demo/src/bin/sim_register.rs", "main"), /check_determinism\(\)/);
});

test("the engine's fault tables and the register's hints read from the code", async () => {
  const { constList, constNames, constStr, hintLabels, lineWith, repoFile } = await import("./source.mjs");
  const engine = repoFile("crates/moonpool-wasm-demo/src/engine.rs");
  assert.ok(constNames(engine, "NETWORK_FAULTS").includes("partition"));
  assert.ok(constNames(engine, "STORAGE_FAULTS").includes("crash_damage"));
  // rustfmt puts a long tuple on its own lines: the name is still read.
  assert.ok(constNames(engine, "STORAGE_FAULTS").includes("dropped_mutation_discard"));
  assert.deepEqual(constNames("pub const X: &[(&str, u8)] = &[\n    (\n        \"a_long\",\n        1,\n    ),\n    (\"b\", 2),\n];", "X"), ["a_long", "b"]);
  assert.match(constStr(engine, "HINT_STRUCK"), /^hint: /);
  assert.throws(() => constStr(engine, "NO_SUCH_CONST"));
  const register = repoFile("crates/moonpool-wasm-demo/src/register.rs");
  assert.deepEqual(hintLabels(register), ["register: record written, not synced", "register: write durable, ack not sent"]);
  assert.match(lineWith(register, "file.sync_all()"), /sync_all/);
  assert.throws(() => lineWith(register, "no such line"));
  assert.ok(constList(register, "CHECKS").includes("a server drops a damaged frame"));
  assert.throws(() => constList(register, "NO_SUCH_LIST"));
});

test("excerpt takes the lines between two markers, without their indent", async () => {
  const { excerpt } = await import("./source.mjs");
  const text = "fn a() {\n    let x = 1;\n    if x {\n        y();\n    }\n}\n";
  assert.equal(excerpt(text, "if x", "    }"), "if x {\n    y();\n}");
  assert.throws(() => excerpt(text, "nope", "}"));
  assert.equal(excerpt(text, "y();", "y();", 1), "    y();\n}", "after takes more lines");
});

test("a page of a section knows its section and its neighbours", async () => {
  const { SECTIONS, placeOf } = await import("./sections.mjs");
  assert.deepEqual(SECTIONS.map((s) => s.path), ["simulation/", "faults/", "bugs/"]);
  for (const section of SECTIONS) {
    section.pages.forEach((page, i) => {
      assert.ok(page.path.startsWith(section.path), `${page.path} is under ${section.path}`);
      const place = placeOf(page.path);
      assert.equal(place.section, section);
      assert.equal(place.prev, section.pages[i - 1]);
      assert.equal(place.next, section.pages[i + 1]);
    });
  }
  assert.throws(() => placeOf("faults/nothing/"), /not a page of SECTIONS/);
});

test("the fault catalogue has each fault family of the code, with its notes", async () => {
  const { catalogue, NOTES, referenceRows, snake } = await import("./faults.mjs");
  const surfaces = catalogue();
  assert.deepEqual(surfaces.map((s) => s.type), ["NetworkFault", "StorageFault", "RebootKind"]);
  const families = surfaces.flatMap((s) => s.families);
  // A note for a variant that is gone from the code is deleted with it.
  assert.deepEqual(Object.keys(NOTES).sort(), families.map((f) => f.variant).sort());
  for (const f of families) assert.ok(f.what.length > 10 && f.models && f.finds, f.variant);
  // The names are the ones the engine of the site takes in a config.
  const engine = readFileSync(new URL("../../../../crates/moonpool-wasm-demo/src/engine.rs", import.meta.url), "utf8");
  for (const s of surfaces.slice(0, 2)) for (const f of s.families) assert.match(engine, new RegExp(`"${f.name}",\\s*${s.type}::${f.variant}\\b`), f.name);
  assert.equal(snake("DroppedMutationDiscard"), "dropped_mutation_discard");
  const md = "## A\n\n| `X` | Bit | What happens |\n|---|---|---|\n| `Clog` | 1 | Held. |\n\n## B\n\n| `Y` | What happens |\n|---|---|\n| `Eio` | Fails. |\n";
  assert.deepEqual(referenceRows(md, "A"), { Clog: "Held." });
  assert.deepEqual(referenceRows(md, "B"), { Eio: "Fails." });
  assert.throws(() => referenceRows(md, "C"), /no "## C"/);
});

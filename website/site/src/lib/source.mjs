// Facts that the site reads from the code at build time, so a page never
// holds a copy that can go stale (#415 (new site with the book)).
import { readFileSync } from "node:fs";
import { ROOT } from "./book.mjs";

/**
 * The first ```rust block of the crate-level doc comment (`//!`) of a file:
 * the doc test that `cargo test --doc` compiles. Hidden lines (`# …`) are
 * dropped, as rustdoc drops them.
 */
export function crateDocTest(text) {
  const doc = text
    .split("\n")
    .filter((l) => l.startsWith("//!"))
    .map((l) => l.replace(/^\/\/! ?/, ""));
  const start = doc.findIndex((l) => /^```(rust)?\s*$/.test(l));
  if (start < 0) throw new Error("no ```rust block in the crate doc comment");
  const end = doc.findIndex((l, i) => i > start && /^```\s*$/.test(l));
  if (end < 0) throw new Error("the ```rust block of the crate doc comment does not end");
  return doc
    .slice(start + 1, end)
    .filter((l) => !/^#(\s|$)/.test(l))
    .join("\n");
}

/**
 * The part of the doc test that the home page shows: the builder call, from
 * `let report = SimulationBuilder::new()` to the assertion on the report.
 */
export function builderCall(test) {
  const lines = test.split("\n");
  const start = lines.findIndex((l) => l.includes("SimulationBuilder::new()"));
  const end = lines.findIndex((l, i) => i > start && l.includes("report.failed_runs"));
  if (start < 0 || end < 0) throw new Error("the doc test has no SimulationBuilder call and report check");
  return lines.slice(start, end + 1).join("\n");
}

/** The crate-level doc test of `moonpool` (crates/moonpool/src/lib.rs). */
export function moonpoolDocTest() {
  return crateDocTest(readFileSync(ROOT + "crates/moonpool/src/lib.rs", "utf8"));
}

/**
 * The crate tables of the root README.md (`| Crate | Purpose | Published |`).
 * The README has one table per group; the heading above a table gives the
 * group of its rows: "Extras" for the crates that are not the simulator.
 * @returns {{ name: string, purpose: string, published: boolean, group: "simulator" | "extras" }[]}
 */
export function readmeCrates(text) {
  const rows = [];
  let group = "";
  let inTable = false;
  let heading = "";
  let fenced = false;
  for (const raw of text.split("\n")) {
    const line = raw.trimEnd();
    if (line.startsWith("```")) fenced = !fenced;
    if (fenced) continue;
    if (/^#+ /.test(line)) heading = line.replace(/^#+ /, "");
    if (/^\|\s*Crate\s*\|\s*Purpose\s*\|\s*Published\s*\|/.test(line)) {
      const known = { "The simulator": "simulator", Extras: "extras" }[heading];
      if (!known) throw new Error(`README.md: a crate table under "${heading}"; the headings are "The simulator" and "Extras"`);
      group = known;
      inTable = true;
    } else if (!line.startsWith("|")) inTable = false;
    else if (inTable && !/^\|[\s|:-]+\|$/.test(line)) {
      const cells = line.split("|").slice(1, -1).map((c) => c.trim());
      rows.push({ name: cells[0].replace(/`/g, ""), purpose: cells[1], published: cells[2] === "yes", group });
    }
  }
  if (!rows.length) throw new Error("README.md has no crate table");
  return rows;
}

export function moonpoolReadmeCrates() {
  return readmeCrates(readFileSync(ROOT + "README.md", "utf8"));
}

/** The variants of `pub enum Chaos { … }`: the chaos surfaces. */
export function enumVariants(text, name) {
  const start = text.indexOf(`pub enum ${name} {`);
  if (start < 0) throw new Error(`no pub enum ${name}`);
  const body = text.slice(start, text.indexOf("\n}", start));
  return [...body.matchAll(/^ {4}([A-Z][A-Za-z]*)\b/gm)].map((m) => m[1]);
}

/** The associated provider types of `pub trait Providers`. */
export function providerTypes(text) {
  const start = text.indexOf("pub trait Providers");
  if (start < 0) throw new Error("no pub trait Providers");
  const body = text.slice(start, text.indexOf("\n}", start));
  return [...body.matchAll(/^\s+type (\w+): (\w+Provider);/gm)].map((m) => m[2]);
}

/** The key figures of the home page, counted in the code. */
export function homeFigures() {
  const read = (p) => readFileSync(ROOT + p, "utf8");
  return {
    providers: providerTypes(read("crates/moonpool-core/src/providers.rs")),
    chaos: enumVariants(read("crates/moonpool-sim/src/runner/config.rs"), "Chaos"),
    assertions: [...read("crates/moonpool-sim/src/chaos/assertions.rs").matchAll(/macro_rules! (assert_\w+)/g)].map((m) => m[1]),
  };
}

/** The `major.minor` of the workspace version (Cargo.toml), as a dependency line uses it. */
export function workspaceVersion() {
  const m = /^version = "(\d+\.\d+)\.\d+"/m.exec(readFileSync(ROOT + "Cargo.toml", "utf8"));
  if (!m) throw new Error("Cargo.toml has no workspace version");
  return m[1];
}

/**
 * The text of a top-level `fn name` (or `async fn name`) of a Rust file, from its line to the `}`
 * at the start of a line that closes it. A page shows code that CI compiles.
 */
export function rustFn(text, name) {
  const start = text.search(new RegExp("^(pub )?(async )?fn " + name + "\\b", "m"));
  if (start < 0) throw new Error(`no top-level fn ${name}`);
  const end = text.indexOf("\n}", start);
  if (end < 0) throw new Error(`fn ${name} does not close`);
  return text.slice(start, end + 2);
}

/** `rustFn` over a file of the repository. */
export function repoFn(path, name) {
  return rustFn(readFileSync(ROOT + path, "utf8"), name);
}

/** The strings of a `pub const NAME: &[&str] = &["…", …];` list. */
export function constList(text, name) {
  const m = new RegExp("pub const " + name + ": &\\[&str\\] = &\\[([\\s\\S]*?)\\];").exec(text);
  if (!m) throw new Error(`no const ${name}`);
  return [...m[1].matchAll(/"([^"]+)"/g)].map((x) => x[1]);
}

/** The names of a `pub const NAME: &[(&str, _)] = &[("name", …), …];` table. */
export function constNames(text, name) {
  const m = new RegExp("pub const " + name + ":[^=]*= &\\[([\\s\\S]*?)\\];").exec(text);
  if (!m) throw new Error(`no const ${name}`);
  return [...m[1].matchAll(/\(\s*"([a-z_]+)",/g)].map((x) => x[1]);
}

/** The value of a `pub const NAME: &str = "…";`. */
export function constStr(text, name) {
  const m = new RegExp("pub const " + name + ': &str = "([^"]*)";').exec(text);
  if (!m) throw new Error(`no const ${name}`);
  return m[1];
}

/** The labels of the `hint!("…")` sites of a Rust file, in order. */
export function hintLabels(text) {
  return [...text.matchAll(/hint!\("([^"]+)"\)/g)].map((m) => m[1]);
}

/** The first line of a file that contains `needle`, trimmed; throws when none does. */
export function lineWith(text, needle) {
  const line = text.split("\n").find((l) => l.includes(needle));
  if (!line) throw new Error(`no line with ${needle}`);
  return line.trim();
}

/** A file of the repository, as text. */
export function repoFile(path) {
  return readFileSync(ROOT + path, "utf8");
}

/**
 * The lines of `text` from the first line with `from` to the next line with
 * `to`, both included, and `after` more lines, with their common indent
 * taken off. Throws when one is missing, so a page never shows code that
 * is gone.
 */
export function excerpt(text, from, to, after = 0) {
  const lines = text.split("\n");
  const a = lines.findIndex((l) => l.includes(from));
  if (a < 0) throw new Error(`no line with ${from}`);
  const b = lines.findIndex((l, i) => i >= a && l.includes(to));
  if (b < 0) throw new Error(`no line with ${to} after ${from}`);
  const part = lines.slice(a, b + 1 + after);
  const indent = Math.min(...part.filter((l) => l.trim()).map((l) => l.match(/^ */)[0].length));
  return part.map((l) => l.slice(indent)).join("\n");
}

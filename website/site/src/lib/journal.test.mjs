// The drawings of the journal page (public/journal-model.js), on its
// recorded run (src/runs/journal.json, written by
// crates/moonpool-wasm-demo/tests/journal.rs).
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { entriesOf, filesSvg, journalHtml, pairsOf } from "../../public/journal-model.js";

const run = JSON.parse(readFileSync(new URL("../runs/journal.json", import.meta.url)));

test("the files of the journal: pairs, live and dead entries", () => {
  const before = pairsOf(run.before);
  const after = pairsOf(run.merge.after);
  assert.ok(before.length >= 2);
  assert.ok(after.length < before.length, "the merge deletes pairs");
  const entries = entriesOf(run, run.before);
  assert.equal(entries.filter((e) => e.live).length, run.before.keydir.length);
  assert.ok(entries.some((e) => !e.live), "an overwrite leaves a dead entry");
  // After the merge, every entry the keydir points at is drawn.
  assert.equal(entriesOf(run, run.merge.after).filter((e) => e.live).length, run.merge.after.keydir.length);
  assert.match(filesSvg(run, run.before).body, /class="jd"/);
});

test("each live part of the page has its text", () => {
  const html = journalHtml(run);
  for (const part of ["seed", "before", "beforeSay", "after", "afterSay", "crash", "rot", "twins"]) assert.ok(html[part], part);
  assert.match(html.crash, new RegExp(`the batch is <strong class="j-ok">${run.crash.verdict}</strong>`));
  assert.match(html.rot, /is damaged/);
  assert.match(html.twins, /rewrote the metainfo copy from its twin/);
});

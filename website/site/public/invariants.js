// The live run of the Invariants page (site rebuild, step 7): the player,
// and under it what the invariant of the register reads: the committed
// writes and the reads of the client, up to the cursor
// (public/run-model.js invariantFacts). The verdict of each row comes from
// the report of the run, not from this file.
import { mount } from "./player.js";
import * as model from "./run-model.js";

const [recorded] = JSON.parse(document.getElementById("runs").textContent);
const table = document.getElementById("fact-table");
const out = document.getElementById("fact-out");
const player = mount(document.getElementById("run"), recorded, { label: "replicated register · bug on", autoplay: false, without: { name: "the bug", off: { bug: false }, label: "replicated register · bug off" } });

const STATE = { holds: ["✓ holds", "on"], broken: ["✗ broken: the read went back in time", "bad"], "": ["after the first violation", ""] };

function cell(text, cls) {
  const td = document.createElement("td");
  td.textContent = text;
  if (cls) td.className = cls;
  return td;
}

function draw(cursor) {
  const run = player.run;
  const head = document.createElement("tr");
  head.append(...["at", "fact", "version", "committed before", "the rule"].map((t) => {
    const th = document.createElement("th");
    th.textContent = t;
    return th;
  }));
  const facts = model.invariantFacts(run);
  const seen = facts.filter((f) => f.index <= cursor);
  const rows = seen.map((f) => {
    const tr = document.createElement("tr");
    const [text, cls] = STATE[f.state];
    tr.append(cell(f.time_ms + " ms"), cell(f.name), cell(String(f.version)), cell(String(f.committed)), cell(f.name === "read_returned" || f.state === "broken" ? text : "", cls));
    return tr;
  });
  table.replaceChildren(head, ...rows);
  const v = run.report.first_violation;
  out.className = "run-out " + (v ? "bad" : "same");
  out.textContent = seen.length + " of " + facts.length + " facts read. " +
    (v ? "✗ The invariant broke at " + v.time_ms + " ms. Its rule: " + v.message + "." : "✓ The invariant held on each read of this run.");
}

document.getElementById("run").addEventListener("run", () => draw(player.cursor));
player.onCursor(draw);
draw(player.cursor);

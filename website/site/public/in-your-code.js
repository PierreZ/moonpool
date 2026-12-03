// The live run of the page "Faults inside your code" (site rebuild, step
// 7): two recorded seeds with no chaos surface, one where the `buggify!` of
// the register drops replies and one where it drops none. Under the player,
// each dropped reply (public/run-model.js eventsNamed).
import { mount } from "./player.js";
import * as model from "./run-model.js";

const [fires, quiet] = JSON.parse(document.getElementById("runs").textContent);
const table = document.getElementById("drop-table");
const out = document.getElementById("drop-out");
const firesBtn = document.getElementById("seed-fires");
const quietBtn = document.getElementById("seed-quiet");
const player = mount(document.getElementById("run"), fires, { label: "replicated register · no chaos surface" });

function cell(node, cls) {
  const td = document.createElement("td");
  td.append(node);
  if (cls) td.className = cls;
  return td;
}

// The rows are built one time per run, so a "Go" button keeps the focus while
// the player moves; the cursor changes only the classes.
let built = null;
let marks = [];

function build(run) {
  built = run;
  const drops = model.eventsNamed(run, "reply_dropped");
  const head = document.createElement("tr");
  head.append(...["at", "server", "buggify!() was true", ""].map((t) => {
    const th = document.createElement("th");
    th.textContent = t;
    return th;
  }));
  marks = [];
  const rows = drops.map((d) => {
    const tr = document.createElement("tr");
    const go = document.createElement("button");
    go.type = "button";
    go.className = "btn small";
    go.textContent = "Go";
    go.setAttribute("aria-label", "Go to the event at " + d.time_ms + " ms");
    go.addEventListener("click", () => {
      player.pause();
      player.seek(d.index);
    });
    const what = cell("▼ no reply");
    tr.append(cell(d.time_ms + " ms"), cell(d.source), what, cell(go));
    marks.push({ index: d.index, tr, what });
    return tr;
  });
  table.replaceChildren(head, ...rows);
  const writes = model.eventsNamed(run, "write_committed");
  const all = writes.filter((w) => w.fields.acks === model.lanes(run).filter((l) => l.role !== "workload").length).length;
  const failed = model.eventsNamed(run, "write_failed").length;
  out.className = "run-out " + (drops.length ? "diff" : "same");
  out.textContent = "Seed " + run.config.seed + ": " + (drops.length === 1 ? "1 reply" : drops.length + " replies") + " dropped by the code. " +
    writes.length + " writes committed, " + all + " of them with an answer from each server. " + failed + " writes missed their quorum.";
  firesBtn.setAttribute("aria-pressed", String(run === fires));
  quietBtn.setAttribute("aria-pressed", String(run === quiet));
}

function draw(cursor) {
  if (built !== player.run) build(player.run);
  for (const m of marks) {
    m.tr.className = m.index > cursor ? "later" : "";
    m.what.className = m.index <= cursor ? "hit" : "";
  }
}

function show(run) {
  player.show(run, { source: "recorded" });
  player.dispatchRun(run);
}
firesBtn.addEventListener("click", () => show(fires));
quietBtn.addEventListener("click", () => show(quiet));
document.getElementById("run").addEventListener("run", () => draw(player.cursor));
player.onCursor(draw);
draw(player.cursor);

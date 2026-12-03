// The live run of the Simulated time page (site rebuild, step 7): the
// player, and under it the longest gaps of simulated time between two
// recorded events of the run. All of it comes from the run's events
// (public/run-model.js clockJumps).
import { mount } from "./player.js";
import * as model from "./run-model.js";

const [recorded] = JSON.parse(document.getElementById("runs").textContent);
const table = document.getElementById("jump-table");
const out = document.getElementById("jump-out");
const off = { chaos: { network: false, storage: false, reboots: false } };
const player = mount(document.getElementById("run"), recorded, { label: "replicated register", without: { name: "faults", off } });

function cell(node, cls) {
  const td = document.createElement("td");
  td.append(node);
  if (cls) td.className = cls;
  return td;
}

/** The event after a gap, in the words of the page. */
function reason(e) {
  if (e.name === "call_timed_out") return "the timeout of a " + e.fields.kind + " call to " + e.fields.to + " ended";
  if (e.name === "sim_fault") return "the simulator: " + e.fields.kind;
  return e.source + ": " + e.name;
}

// The rows are built one time per run, so a "Go" button keeps the focus while
// the player moves; the cursor changes only the classes.
let built = null;
let marks = [];

function build(run) {
  built = run;
  const head = document.createElement("tr");
  head.append(...["gap", "from", "to", "the event after the gap", ""].map((t) => {
    const th = document.createElement("th");
    th.textContent = t;
    return th;
  }));
  marks = [];
  const rows = model.clockJumps(run, 6).map((j) => {
    const tr = document.createElement("tr");
    const go = document.createElement("button");
    go.type = "button";
    go.className = "btn small";
    go.textContent = "Go";
    go.setAttribute("aria-label", "Go to the event at " + j.to + " ms");
    go.addEventListener("click", () => {
      player.pause();
      player.seek(j.index);
    });
    const ms = cell(j.ms + " ms");
    tr.append(ms, cell(j.from + " ms"), cell(j.to + " ms"), cell(reason(run.events[j.index])), cell(go));
    marks.push({ index: j.index, tr, ms });
    return tr;
  });
  table.replaceChildren(head, ...rows);
  const waits = model.eventsNamed(run, "call_timed_out").length;
  out.className = "run-out";
  out.textContent = (model.figures(run).simMs / 1000).toFixed(2) + " s of simulated time in " + run.events.length + " events. " +
    (waits === 1 ? "1 call" : waits + " calls") + " of the client waited to the end of the timeout.";
}

function draw(cursor) {
  if (built !== player.run) build(player.run);
  for (const m of marks) {
    m.tr.className = m.index > cursor ? "later" : "";
    m.ms.className = m.index <= cursor ? "on" : "";
  }
}

player.onCursor(draw);
draw(player.cursor);

// The timeline exploration page (/bugs/exploration/): the timelines of an exploration of
// the 10-floor dungeon, and the floors of one timeline. The engine
// (crates/moonpool-wasm-demo/src/explore.rs) runs the explorer in the Web
// Worker; this file only draws what it returns. The page starts on the
// recorded exploration and the recorded replay of its farthest timeline
// (src/runs/dungeon.json and dungeon-timeline.json, tests/dungeon.rs), so it
// is complete before the wasm loads.
import { runExplore, runTimeline, warm } from "./engine.js";
import { reduceMotion } from "./player.js";
import * as model from "./run-model.js";

const $ = (id) => document.getElementById(id);
const RUNS = [...$("dg-runs").options].map((o) => Number(o.value));
const recorded = JSON.parse($("dg-tree").textContent);
const recordedBest = JSON.parse($("dg-best").textContent);

const form = $("dg-form");
const seedIn = $("dg-seed");
const runsIn = $("dg-runs");
const modeIn = $("dg-mode");
const goBtn = $("dg-go");
const strip = $("dg-strip");
const share = $("dg-share");
const chart = $("dg-chart");
const shownIn = $("dg-shown");
const shownN = $("dg-shown-n");
const playBtn = $("dg-play");
const info = $("dg-info");
const grid = $("dg-grid");
const floorsBox = $("dg-floors");
const stepIn = $("dg-step");
const stepN = $("dg-step-n");
const walkBtn = $("dg-walk");
const mapTitle = $("dg-map-title");
const mapSteps = $("dg-map-steps");
const mapOut = $("dg-map-out");
const focusBtn = $("dg-focus");
const pathList = $("dg-path");
const pathTitle = $("dg-path-title");
const pathN = $("dg-path-n");

let tree = recorded;
let figures = model.dungeonFigures(tree);
let shown = tree.nodes.length;
let selected = figures.bug ?? figures.deepest;
let timeline = null; // the replayed timeline of `selected`, with its maps
let floor = 0; // the index of the shown map
let step = 0;
let busy = false;
let playing = 0;
let walking = 0;
let focus = true; // the selected path in front, the other timelines faint

const fmt = (n) => Number(n).toLocaleString("en");
/** With no explorer, each run is a plain seed: the page says "seed", not "timeline". */
const forked = () => tree.config.forks !== false;
const noun = () => (forked() ? "timeline" : "seed");

// ---- colours: the tokens of the page, read again when the theme changes ----

let ink = {};
function readInk() {
  const css = getComputedStyle(document.documentElement);
  const v = (name) => css.getPropertyValue(name).trim();
  ink = {
    bg: v("--bg"), panel: v("--panel"), fg: v("--fg"), muted: v("--muted"), rule: v("--rule"),
    strong: v("--rule-strong"), accent: v("--accent"), tint: v("--accent-tint"), fail: v("--fail"),
    fault: v("--fault"), info: v("--info"), mono: v("--font-mono"),
  };
}

function fit(canvas, cssW, cssH) {
  const dpr = window.devicePixelRatio || 1;
  canvas.style.width = cssW + "px";
  canvas.style.height = cssH + "px";
  canvas.width = Math.round(cssW * dpr);
  canvas.height = Math.round(cssH * dpr);
  const ctx = canvas.getContext("2d");
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  return ctx;
}

// ---- the chart of the timelines: draws to the right, floors up ----

const PAD = { l: 30, r: 12, t: 10, b: 22 };
let geo = null;

function geometry() {
  const w = chart.parentElement.clientWidth;
  const band = w < 600 ? 22 : 30;
  const floors = tree.floors;
  const maxDraw = Math.max(1, ...tree.nodes.map((n) => n.journey.end));
  const x = (d) => PAD.l + (d / maxDraw) * (w - PAD.l - PAD.r);
  const y = (f, i) => PAD.t + (floors - f + model.dungeonLane(i)) * band;
  return { w, h: PAD.t + floors * band + PAD.b, band, floors, maxDraw, x, y };
}

/** The points of timeline `i` from draw `from` to draw `to`: a step line. */
function points(i, from, to) {
  return model.dungeonSteps(tree.nodes[i].journey, from, to).map(([d, f]) => [geo.x(d), geo.y(f, i)]);
}

function stroke(ctx, pts) {
  ctx.beginPath();
  pts.forEach(([px, py], k) => (k ? ctx.lineTo(px, py) : ctx.moveTo(px, py)));
  ctx.stroke();
}

/** The line of timeline `i`: from where it leaves its parent to its end. */
function linePoints(i) {
  const n = tree.nodes[i];
  const from = n.fork_at ?? 0;
  const pts = points(i, from, n.journey.end);
  if (n.parent !== null) {
    const pf = model.dungeonFloorAt(tree.nodes[n.parent].journey, from);
    pts.unshift([geo.x(from), geo.y(pf, n.parent)]);
  }
  return pts;
}

function glyph(ctx, what, px, py) {
  ctx.lineWidth = 1.5;
  if (what === "key") {
    ctx.fillStyle = ink.info;
    ctx.beginPath();
    ctx.moveTo(px, py - 3.5);
    ctx.lineTo(px + 3.5, py);
    ctx.lineTo(px, py + 3.5);
    ctx.lineTo(px - 3.5, py);
    ctx.fill();
  } else if (what === "dead") {
    ctx.strokeStyle = ink.muted;
    ctx.beginPath();
    ctx.moveTo(px - 3, py - 3);
    ctx.lineTo(px + 3, py + 3);
    ctx.moveTo(px + 3, py - 3);
    ctx.lineTo(px - 3, py + 3);
    ctx.stroke();
  } else if (what === "treasure") {
    ctx.fillStyle = ink.fail;
    ctx.font = "700 13px " + ink.mono;
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.fillText("✗", px, py);
  }
}

function drawChart() {
  geo = geometry();
  const ctx = fit(chart, geo.w, geo.h);
  ctx.fillStyle = ink.panel;
  ctx.fillRect(0, 0, geo.w, geo.h);
  // The floors.
  ctx.font = "11px " + ink.mono;
  ctx.textBaseline = "middle";
  ctx.textAlign = "right";
  for (let f = 1; f <= geo.floors; f++) {
    const top = PAD.t + (geo.floors - f) * geo.band;
    ctx.strokeStyle = ink.rule;
    ctx.lineWidth = 1;
    ctx.beginPath();
    ctx.moveTo(PAD.l, top + 0.5);
    ctx.lineTo(geo.w - PAD.r, top + 0.5);
    ctx.stroke();
    ctx.fillStyle = f === geo.floors ? ink.fail : ink.muted;
    ctx.fillText(f === geo.floors ? "$" + f : "F" + f, PAD.l - 4, top + geo.band / 2);
  }
  ctx.textAlign = "left";
  ctx.textBaseline = "alphabetic";
  ctx.fillStyle = ink.muted;
  ctx.fillText("0", PAD.l, geo.h - 6);
  ctx.textAlign = "right";
  ctx.fillText(fmt(geo.maxDraw) + " draws →", geo.w - PAD.r, geo.h - 6);

  // Every timeline shown, faint: the more there are, the fainter.
  const count = Math.min(shown, tree.nodes.length);
  ctx.strokeStyle = ink.strong;
  ctx.lineWidth = 1;
  const faint = Math.max(0.12, Math.min(0.7, 18 / Math.sqrt(count)));
  ctx.globalAlpha = focus && selected < count ? Math.min(0.08, faint) : faint;
  for (let i = 0; i < count; i++) stroke(ctx, linePoints(i));
  ctx.globalAlpha = 1;
  // The keys, deaths and treasures that a timeline found after its fork.
  for (let i = 0; i < count && !(focus && selected < count); i++) {
    const n = tree.nodes[i];
    const from = n.fork_at ?? -1;
    for (const m of n.journey.marks) {
      if (m.at <= from || m.what === "floor" || m.what === "steps") continue;
      if (m.what === "dead" && count > 400) continue;
      glyph(ctx, m.what, geo.x(m.at), geo.y(m.floor, i));
    }
  }
  // The selected timeline: its ancestors up to each fork, then itself.
  if (selected < count) {
    const chain = model.dungeonChain(tree.nodes, selected);
    ctx.strokeStyle = ink.accent;
    ctx.lineWidth = 2.5;
    chain.forEach((k, c) => {
      const n = tree.nodes[k];
      const next = chain[c + 1];
      const to = next === undefined ? n.journey.end : tree.nodes[next].fork_at;
      const pts = points(k, n.fork_at ?? 0, to);
      if (next !== undefined) {
        const nf = model.dungeonFloorAt(tree.nodes[next].journey, to);
        pts.push([geo.x(to), geo.y(nf, next)]);
      }
      stroke(ctx, pts);
    });
    // The fork points, numbered as in the path below the chart. A number
    // too near the one before it is left out; the dot stays.
    let lastX = -Infinity;
    chain.forEach((k, c) => {
      if (c === 0) return;
      const n = tree.nodes[k];
      const px = geo.x(n.fork_at);
      const py = geo.y(model.dungeonFloorAt(n.journey, n.fork_at), k);
      const labelled = focus && px - lastX >= 16;
      ctx.fillStyle = ink.accent;
      ctx.beginPath();
      ctx.arc(px, py, labelled ? 7 : 3, 0, 7);
      ctx.fill();
      if (labelled) {
        lastX = px;
        ctx.fillStyle = ink.bg;
        ctx.font = "700 9px " + ink.mono;
        ctx.textAlign = "center";
        ctx.textBaseline = "middle";
        ctx.fillText(String(c), px, py + 0.5);
      }
    });
    const n = tree.nodes[selected];
    for (const m of n.journey.marks) {
      if (m.what !== "floor" && m.what !== "steps") glyph(ctx, m.what, geo.x(m.at), geo.y(m.floor, selected));
    }
  }
}

/** The timeline nearest to a point of the chart, among those shown. */
function pick(px, py) {
  const draw = ((px - PAD.l) / (geo.w - PAD.l - PAD.r)) * geo.maxDraw;
  let best = null;
  let dist = 14;
  const count = Math.min(shown, tree.nodes.length);
  for (let i = 0; i < count; i++) {
    const n = tree.nodes[i];
    if (draw < (n.fork_at ?? 0) - geo.maxDraw * 0.01 || draw > n.journey.end + geo.maxDraw * 0.01) continue;
    const d = Math.abs(geo.y(model.dungeonFloorAt(n.journey, draw), i) - py);
    if (d < dist) {
      dist = d;
      best = i;
    }
  }
  return best;
}

// ---- the text about a timeline ----

function journeyText(n) {
  const keys = n.journey.marks.filter((m) => m.what === "key" && m.at > (n.fork_at ?? -1)).map((m) => "F" + m.floor);
  const end = n.journey.marks.at(-1);
  const how = { dead: "the monsters won", treasure: "it found the treasure: the bug", steps: "the step limit" }[end.what] || "";
  return (
    "It reaches floor " + n.journey.floor + " in " + fmt(n.journey.steps) + " steps, and ends on floor " + end.floor +
    (how ? ": " + how : "") + "." + (keys.length ? (forked() ? " New keys after its fork: " : " Keys: ") + keys.join(", ") + "." : "")
  );
}

function describe() {
  const n = tree.nodes[selected];
  const forks = selected === 0 ? 0 : model.dungeonRecipe(tree.nodes, selected).split(" -> ").length;
  const lines = [];
  lines.push(
    !forked()
      ? "Run " + fmt(selected) + " is seed " + n.seed + " alone: no explorer, so nothing of it is kept for the next run."
      : selected === 0
      ? "Timeline 0 is the root: seed " + tree.config.seed + ", with no fork."
      : "Timeline " + fmt(selected) + " forks from timeline " + fmt(n.parent) + " at draw " + fmt(n.fork_at) + ", with a new seed from there (" + forks + " fork" + (forks === 1 ? "" : "s") + " from the root)."
  );
  lines.push(journeyText(n));
  const named = [...new Set(n.found.map((f) => (f[2] === null ? tree.kinds[f[1]].replace(/_/g, " ") : tree.assertions[f[2]])))];
  if (n.found.length) lines.push("+ " + n.found.length + " new discoveries: " + named.slice(0, 6).join(", ") + (named.length > 6 ? ", …" : "") + ".");
  else if (!n.failed && forked()) lines.push("○ Nothing new: the explorer does not fork it.");
  info.textContent = lines.join(" ");
}

const floorText = (marks) =>
  marks
    .map((m) => ({ floor: "F" + m.floor, key: "key F" + m.floor, dead: "dead on F" + m.floor, treasure: "✗ treasure", steps: "step limit on F" + m.floor })[m.what])
    .join(", ");

function drawPath() {
  const path = model.dungeonPath(tree, selected);
  pathTitle.textContent = "the path of " + (forked() ? "timeline " : "run ") + fmt(selected);
  pathN.textContent = path.length - 1 + " fork" + (path.length === 2 ? "" : "s");
  pathList.replaceChildren(
    ...path.map((leg, c) => {
      const li = document.createElement("li");
      const n = Object.assign(document.createElement("span"), { className: "n", textContent: c === 0 ? "○" : String(c) });
      const why = document.createElement("span");
      why.className = "why";
      why.textContent =
        c === 0
          ? (forked() ? "The root, seed " : "Seed ") + tree.nodes[leg.index].seed + ": it starts on F1."
          : "Draw " + fmt(leg.from) + ", on F" + leg.floor + ": timeline " + fmt(leg.index) + " forks from timeline " + fmt(path[c - 1].index) +
            (leg.cause.length ? ", because there it found " + leg.cause.join(", ") + "." : ".") +
            " The same past up to this draw, then a new seed: " + leg.seed + ".";
      const then = document.createElement("span");
      const last = c === path.length - 1;
      then.className = "then";
      const seen = floorText(leg.marks);
      then.textContent = (seen ? "Then " + seen : "Nothing new") + (last ? "." : ", up to draw " + fmt(leg.to) + ".");
      if (last && tree.nodes[leg.index].failed) then.classList.add("end", "bug");
      li.append(n, why, then);
      return li;
    })
  );
}

function drawStrip() {
  const cells = [
    ["seed", tree.config.seed],
    [forked() ? "timelines" : "seeds, no forks", fmt(figures.timelines)],
    [forked() ? "root timeline" : "first seed", "floor " + figures.rootFloor],
    ["deepest", "floor " + figures.floor],
    ["treasure", figures.bug === null ? "not found" : "✗ " + (forked() ? "timeline " : "run ") + fmt(figures.bug)],
  ];
  strip.replaceChildren(
    ...cells.map(([k, v]) => {
      const d = document.createElement("div");
      d.innerHTML = '<span class="k"></span><span class="v"></span>';
      d.firstChild.textContent = k;
      d.lastChild.textContent = v;
      return d;
    })
  );
}

function drawAll() {
  shownIn.max = String(tree.nodes.length);
  shownIn.value = String(shown);
  shownN.textContent = fmt(shown) + " of " + fmt(tree.nodes.length) + " " + noun() + "s";
  drawChart();
  describe();
  drawPath();
  $("dg-bug").disabled = figures.bug === null;
  $("dg-root").textContent = forked() ? "The root" : "The first seed";
  if (!playing) playBtn.textContent = forked() ? "▶ Replay the search" : "▶ Replay the runs";
}

// ---- the floors of the selected timeline ----

function drawGrid() {
  if (!timeline) {
    fit(grid, 1, 1);
    return;
  }
  const map = timeline.maps[floor];
  const cols = map.rows[0].length;
  const rows = map.rows.length;
  const w = grid.parentElement.clientWidth;
  const cell = Math.max(6, Math.min(22, Math.floor(w / cols)));
  const ctx = fit(grid, cell * cols, cell * rows);
  const seen = new Set();
  for (let k = 0; k <= step && k < map.path.length; k++) seen.add(map.path[k][0] + "," + map.path[k][1]);
  ctx.font = "600 " + Math.round(cell * 0.8) + "px " + ink.mono;
  ctx.textAlign = "center";
  ctx.textBaseline = "middle";
  for (let r = 0; r < rows; r++) {
    for (let c = 0; c < cols; c++) {
      const t = map.rows[r][c];
      ctx.fillStyle = t === "#" ? ink.rule : ink.bg;
      ctx.fillRect(c * cell, r * cell, cell, cell);
      if (t !== "#" && seen.has(c + "," + r)) {
        ctx.fillStyle = ink.tint;
        ctx.fillRect(c * cell, r * cell, cell, cell);
      }
      const g = { ">": [">", ink.fg], $: ["$", ink.fail], "!": ["!", ink.accent], "^": ["^", ink.fault] }[t];
      if (g) {
        ctx.fillStyle = g[1];
        ctx.fillText(g[0], c * cell + cell / 2, r * cell + cell / 2 + 1);
      }
    }
  }
  if (map.key) {
    ctx.fillStyle = ink.info;
    ctx.fillText("k", map.key[0] * cell + cell / 2, map.key[1] * cell + cell / 2 + 1);
  }
  // The path up to the step.
  ctx.strokeStyle = ink.accent;
  ctx.globalAlpha = 0.55;
  ctx.lineWidth = Math.max(1, cell / 8);
  ctx.beginPath();
  for (let k = 0; k <= step && k < map.path.length; k++) {
    const [px, py] = map.path[k];
    const cx = px * cell + cell / 2;
    const cy = py * cell + cell / 2;
    k ? ctx.lineTo(cx, cy) : ctx.moveTo(cx, cy);
  }
  ctx.stroke();
  ctx.globalAlpha = 1;
  const [px, py] = map.path[Math.min(step, map.path.length - 1)];
  ctx.fillStyle = ink.accent;
  ctx.fillRect(px * cell, py * cell, cell, cell);
  ctx.fillStyle = ink.bg;
  ctx.fillText("@", px * cell + cell / 2, py * cell + cell / 2 + 1);
}

function showFloor(k) {
  floor = k;
  const map = timeline.maps[k];
  step = map.path.length - 1;
  stepIn.max = String(map.path.length - 1);
  stepIn.value = String(step);
  for (const b of floorsBox.querySelectorAll("button")) b.setAttribute("aria-pressed", String(Number(b.dataset.k) === k));
  const last = k === timeline.maps.length - 1;
  const end = timeline.journey.marks.at(-1);
  mapOut.textContent =
    "Floor " + map.floor + ": " + fmt(map.path.length - 1) + " steps. " +
    (last
      ? { dead: "The monsters end the run here.", treasure: "✗ The player reaches the treasure: the bug.", steps: "The step limit ends the run here." }[end.what] || ""
      : "The player finds the key (k) and takes the stairs (>).");
  drawStepText();
  drawGrid();
}

function drawStepText() {
  stepN.textContent = fmt(step) + " / " + fmt(timeline ? timeline.maps[floor].path.length - 1 : 0);
}

function showTimeline(run) {
  timeline = run;
  mapSteps.textContent = fmt(run.journey.steps) + " steps · " + run.maps.length + " floor" + (run.maps.length === 1 ? "" : "s");
  floorsBox.replaceChildren(
    Object.assign(document.createElement("span"), { className: "label", textContent: "floor" }),
    ...run.maps.map((m, k) => {
      const b = Object.assign(document.createElement("button"), { type: "button", className: "btn small", textContent: String(m.floor) });
      b.dataset.k = String(k);
      b.addEventListener("click", () => showFloor(k));
      return b;
    })
  );
  showFloor(run.maps.length - 1);
}

async function loadTimeline() {
  const want = selected;
  const of = tree;
  mapTitle.textContent = "the floors of " + (forked() ? "timeline " : "run ") + fmt(want);
  // The recorded replay of the recorded tree's farthest timeline needs no engine.
  if (tree === recorded && want === recordedBest.index) return showTimeline(recordedBest.timeline);
  const recipe = model.dungeonRecipe(tree.nodes, want);
  mapOut.textContent = "Replaying the " + (forked() ? "timeline" : "run") + " in your browser…";
  try {
    const { run } = await runTimeline({ seed: tree.nodes[want].seed, recipe });
    if (want === selected && of === tree) showTimeline(run);
  } catch (e) {
    if (want === selected && of === tree) mapOut.textContent = "The engine did not replay it: " + e.message;
  }
}

function select(i) {
  if (i === null || i === undefined) return;
  selected = i;
  stopWalk();
  drawChart();
  describe();
  drawPath();
  loadTimeline();
}

// ---- the replay of the search, and the walk ----

function stopPlay() {
  cancelAnimationFrame(playing);
  playing = 0;
  playBtn.textContent = forked() ? "▶ Replay the search" : "▶ Replay the runs";
}

function play() {
  if (playing) return stopPlay();
  playBtn.textContent = "■ Stop";
  const total = tree.nodes.length;
  const t0 = performance.now();
  const frame = (t) => {
    shown = Math.max(1, Math.min(total, Math.round(((t - t0) / 5000) * total)));
    drawAll();
    playing = shown < total ? requestAnimationFrame(frame) : (stopPlay(), 0);
  };
  playing = requestAnimationFrame(frame);
}

function stopWalk() {
  cancelAnimationFrame(walking);
  walking = 0;
  walkBtn.textContent = "▶ Walk";
}

function walk() {
  if (walking) return stopWalk();
  if (!timeline) return;
  walkBtn.textContent = "■ Stop";
  const last = timeline.maps[floor].path.length - 1;
  const t0 = performance.now();
  const frame = (t) => {
    step = Math.min(last, Math.round(((t - t0) / 6000) * last));
    stepIn.value = String(step);
    drawStepText();
    drawGrid();
    walking = step < last ? requestAnimationFrame(frame) : (stopWalk(), 0);
  };
  walking = requestAnimationFrame(frame);
}

// ---- the explorer ----

function setAddress(c) {
  const q = "?seed=" + c.seed + "&runs=" + c.runs + (c.forks ? "" : "&forks=0");
  history.replaceState(null, "", q);
  share.textContent = "";
  const a = Object.assign(document.createElement("a"), { href: q, textContent: c.forks ? "link to this exploration" : "link to these runs" });
  share.append(a);
}

async function explore() {
  if (busy) return;
  const seed = Number(seedIn.value);
  if (!/^[0-9]{1,15}$/.test(seedIn.value.trim())) {
    info.textContent = "A seed is a whole number of 1 to 15 digits.";
    return;
  }
  const config = { seed, runs: Number(runsIn.value), forks: modeIn.value === "1" };
  const what = config.forks ? "timelines" : "seeds";
  busy = true;
  goBtn.disabled = true;
  modeIn.disabled = true;
  stopPlay();
  setAddress(config);
  info.textContent = (config.forks ? "Exploring seed " : "Running seeds from ") + seed + " in your browser…";
  try {
    const { run } = await runExplore(config, (p) => {
      info.textContent = (config.forks ? "Exploring seed " : "Running seeds from ") + seed + ": " + fmt(p.runs) + " of " + fmt(config.runs) + " " + what + ", deepest floor " + p.floor + "…";
    });
    tree = run;
    figures = model.dungeonFigures(tree);
    selected = figures.bug ?? figures.deepest;
    drawStrip();
    if (reduceMotion.matches) {
      shown = tree.nodes.length;
      drawAll();
    } else {
      shown = 1;
      play();
    }
    loadTimeline();
  } catch (e) {
    info.textContent = "The engine did not explore it: " + e.message;
  } finally {
    busy = false;
    goBtn.disabled = false;
    modeIn.disabled = false;
  }
}

// ---- wiring ----

form.addEventListener("submit", (e) => {
  e.preventDefault();
  explore();
});
// The other mode runs at once: the same seed and the same count of runs.
modeIn.addEventListener("change", explore);
$("dg-random").addEventListener("click", () => {
  seedIn.value = String(Math.floor(Math.random() * 1e9));
  explore();
});
shownIn.addEventListener("input", () => {
  stopPlay();
  shown = Number(shownIn.value);
  drawAll();
});
playBtn.addEventListener("click", play);
$("dg-root").addEventListener("click", () => select(0));
$("dg-deep").addEventListener("click", () => select(figures.deepest));
$("dg-bug").addEventListener("click", () => select(figures.bug));
chart.addEventListener("click", (e) => {
  const r = chart.getBoundingClientRect();
  select(pick(e.clientX - r.left, e.clientY - r.top));
});
stepIn.addEventListener("input", () => {
  stopWalk();
  step = Number(stepIn.value);
  drawStepText();
  drawGrid();
});
walkBtn.addEventListener("click", walk);
focusBtn.addEventListener("click", () => {
  focus = !focus;
  focusBtn.setAttribute("aria-pressed", String(focus));
  drawChart();
});

function redraw() {
  readInk();
  drawChart();
  drawGrid();
}
new MutationObserver(redraw).observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });
matchMedia("(prefers-color-scheme: dark)").addEventListener("change", redraw);
let resizeAt = 0;
new ResizeObserver(() => {
  cancelAnimationFrame(resizeAt);
  resizeAt = requestAnimationFrame(() => {
    drawChart();
    drawGrid();
  });
}).observe(chart.parentElement);

const start = model.dungeonConfig(location.search, { seed: recorded.config.seed, runs: recorded.config.runs, choices: RUNS });
seedIn.value = String(start.seed);
runsIn.value = String(start.runs);
modeIn.value = start.forks ? "1" : "0";
readInk();
drawStrip();
drawAll();
// The recorded exploration and its farthest timeline need no engine. The
// engine loads when the page is near the chart, or at once for an address
// that asks for another exploration.
const asked = start.seed !== recorded.config.seed || start.runs !== recorded.config.runs || !start.forks;
if (asked) explore();
else loadTimeline();
new IntersectionObserver((entries, obs) => {
  if (!entries.some((e) => e.isIntersecting)) return;
  obs.disconnect();
  warm();
}, { rootMargin: "200px" }).observe(form);

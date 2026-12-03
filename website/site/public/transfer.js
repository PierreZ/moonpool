// The stage of the home page: one run of the transfer, beat by beat. A beat
// is an event of the run with one sentence (`transferBeats` of
// public/run-model.js); this file only draws it. The page gives two recorded
// runs of one seed, with the planted bug and without it. "Run" asks the
// engine for the seed of the field, in the browser. No simulation logic is
// here. With "reduce motion" on, nothing plays alone.
import { runConfig, warm } from "./engine.js";
import { reduceMotion } from "./player.js";
import { storyEnd, transferBeats } from "./run-model.js";

const NS = "http://www.w3.org/2000/svg";
const el = (name, attrs, text) => {
  const e = document.createElementNS(NS, name);
  for (const k in attrs) e.setAttribute(k, attrs[k]);
  if (text != null) e.textContent = text;
  return e;
};
// The wire between the two boxes, and how long one beat stays.
const LEFT = 112;
const RIGHT = 228;
const BEAT_MS = 1700;

function mount(root) {
  const recorded = JSON.parse(root.querySelector("script[type='application/json']").textContent);
  const stage = root.querySelector("[data-stage]");
  const say = root.querySelector("[data-say]");
  const foot = root.querySelector("[data-foot]");
  const play = root.querySelector("[data-play]");
  const step = root.querySelector("[data-step]");
  const modes = [...root.querySelectorAll("[data-bug]")];
  const form = root.querySelector("[data-seed-form]");
  const seed = root.querySelector("[data-seed]");
  // The runs of the seed on the stage, by "bug" or "fixed".
  let runs = { bug: recorded[0], fixed: recorded[1] };
  let bug = true;
  // The count of the seeds that the reader asked for.
  let asked = 0;
  let beats = [];
  let end = 0;
  let at = 0;
  let timer = null;

  const mark = (kind) => beats.slice(0, at + 1).some((b) => b.kind === kind);

  function draw(moving) {
    const b = beats[at];
    const start = (bug ? runs.bug : runs.fixed).events.find((e) => e.name === "bank_boot");
    const alice = b.alice ?? start?.fields.alice ?? "";
    const down = beats.slice(0, at + 1).reduce((d, x) => (x.kind === "down" ? true : x.kind === "up" ? false : d), false);
    const g = el("g");
    g.append(
      el("rect", { class: "bx", x: 10, y: 34, width: 84, height: 46 }),
      el("text", { x: 52, y: 62, "text-anchor": "middle" }, "customer"),
      el("rect", { class: down ? "bx dash" : "bx", x: 246, y: 34, width: 84, height: 46 }),
      el("text", { class: down ? "bg" : "", x: 288, y: 62, "text-anchor": "middle" }, down ? "bank ✕" : "bank"),
      el("line", { class: "ln", x1: 94, y1: 57, x2: 246, y2: 57 }),
      el("text", { class: "mu", x: 288, y: 102, "text-anchor": "middle" }, "disk"),
      el("text", { class: mark("broken") ? "bg strong" : mark("duplicate") ? "ok strong" : "", x: 288, y: 122, "text-anchor": "middle" }, "Alice " + alice)
    );
    const t = beats.slice(0, at + 1).findLast((x) => x.transfer != null)?.transfer;
    if (t != null) g.append(el("text", { class: "mu small", x: 52, y: 98, "text-anchor": "middle" }, "transfer " + t));
    const dot = (cls, from, to, label, lost) => {
      const d = el("g", { class: "tr-dot" });
      d.append(el("circle", { class: cls, cx: 0, cy: 57, r: 6 }), el("text", { x: 0, y: 44, "text-anchor": "middle" }, label));
      const stop = lost ? (from + to) / 2 : to;
      d.style.transform = `translateX(${moving ? from : stop}px)`;
      g.append(d);
      if (moving) requestAnimationFrame(() => requestAnimationFrame(() => (d.style.transform = `translateX(${stop}px)`)));
      if (lost) g.append(el("text", { class: "ft big", x: (from + to) / 2 + (to > from ? 14 : -14), y: 63, "text-anchor": "middle" }, "✕"));
    };
    if (b.kind === "send") dot("ac", LEFT, RIGHT, b.again ? "pay again" : "pay");
    else if (b.kind === "lost") dot("ac", LEFT, RIGHT, "pay", true);
    else if (b.kind === "reply") dot("ok", RIGHT, LEFT, "ok");
    else if (b.kind === "reply_lost") dot("ok", RIGHT, LEFT, "ok", true);
    else if (b.kind === "drop") {
      g.append(el("text", { class: "ft big", x: 170, y: 63, "text-anchor": "middle" }, "✕"), el("text", { class: "ft", x: 170, y: 82, "text-anchor": "middle" }, "reply lost"));
    } else if (b.kind === "timeout") g.append(el("text", { class: "ft", x: 52, y: 26, "text-anchor": "middle" }, "timeout"));
    else if (b.kind === "done") g.append(el("text", { class: "ok strong", x: 52, y: 26, "text-anchor": "middle" }, "✓ ok"));
    else if (b.kind === "gave_up") g.append(el("text", { class: "bg strong", x: 52, y: 26, "text-anchor": "middle" }, "✗ no answer"));
    else if (b.kind === "fault") g.append(el("text", { class: "ft", x: 170, y: 82, "text-anchor": "middle" }, "fault"));
    // What the bank did with the transfer stays under the balance.
    if (mark("broken")) g.append(el("text", { class: "bg", x: 288, y: 140, "text-anchor": "middle" }, "paid again ✗"));
    else if (mark("duplicate")) g.append(el("text", { class: "ok", x: 288, y: 140, "text-anchor": "middle" }, "known: not paid again ✓"));
    else if (b.kind === "applied") g.append(el("text", { class: "mu", x: 288, y: 140, "text-anchor": "middle" }, "written"));
    stage.replaceChildren(g);
    say.textContent = b.text;
    say.className = "tr-say" + (b.kind === "broken" ? " bad" : b.kind === "duplicate" ? " good" : "");
    step.disabled = at >= end;
  }

  function stop() {
    clearInterval(timer);
    timer = null;
    play.textContent = at >= end ? "↺ Again" : "▶ Play";
  }

  function next() {
    if (at >= end) return stop();
    at += 1;
    draw(!reduceMotion.matches);
    if (at >= end) stop();
  }

  function start() {
    if (at >= end) at = 0;
    draw(!reduceMotion.matches);
    play.textContent = "❚❚ Pause";
    timer = setInterval(next, BEAT_MS);
  }

  function show() {
    const run = bug ? runs.bug : runs.fixed;
    beats = transferBeats(run);
    end = storyEnd(beats);
    at = 0;
    modes.forEach((m) => m.setAttribute("aria-pressed", String((m.dataset.bug === "1") === bug)));
    const verdict = run.report.passed ? "✓ the invariant holds" : "✗ " + run.report.first_violation?.message + ": broken";
    foot.replaceChildren(
      Object.assign(document.createElement("span"), { textContent: "seed " + run.config.seed }),
      Object.assign(document.createElement("span"), { textContent: "print " + run.fingerprint.events.slice(0, 8) }),
      Object.assign(document.createElement("span"), { className: run.report.passed ? "good" : "bad", textContent: verdict })
    );
    seed.value = run.config.seed;
    draw(false);
  }

  play.addEventListener("click", () => (timer ? stop() : start()));
  step.addEventListener("click", () => {
    stop();
    next();
  });
  modes.forEach((m) =>
    m.addEventListener("click", () => {
      stop();
      bug = m.dataset.bug === "1";
      // The two runs do not have the same beats: the other one starts again.
      show();
    })
  );
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (!/^[0-9]{1,15}$/.test(seed.value.trim())) {
      stop();
      say.className = "tr-say bad";
      say.textContent = "A seed is a number of 1 to 15 digits.";
      return;
    }
    stop();
    say.className = "tr-say";
    say.textContent = "The simulator runs this seed in your browser.";
    try {
      const config = { ...recorded[0].config, seed: Number(seed.value.trim()) };
      const mine = ++asked;
      const [a, b] = await Promise.all([runConfig({ ...config, bug: true }), runConfig({ ...config, bug: false })]);
      // A later seed was asked for in the meantime: this answer is old.
      if (mine !== asked) return;
      runs = { bug: a.run, fixed: b.run };
      show();
      if (!reduceMotion.matches) start();
    } catch (e) {
      say.textContent = "The engine did not run: " + e.message;
    }
  });

  show();
  // Play when the stage is on the screen, and load the engine then.
  new IntersectionObserver((entries, observer) => {
    if (!entries.some((e) => e.isIntersecting)) return;
    observer.disconnect();
    warm();
    if (!reduceMotion.matches) start();
  }).observe(root);
}

document.querySelectorAll("[data-transfer]").forEach(mount);

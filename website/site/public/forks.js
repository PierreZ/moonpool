// The tree of timelines of "Guide the search" (/search/). The page holds a
// recorded tree; this script asks the engine for the tree of the next seed
// (crates/moonpool-wasm-demo/src/forks.rs) and plays the timeline of the bug
// from its recipe. The engine decides each thing: this file draws.
import { runConfig, runForks, warm } from "./engine.js";
import { forksLabel, forksPath, forksSay, forksSvg } from "./forks-model.js";
import { Player, setActive } from "./player.js";
import { violationAt } from "./run-model.js";

const root = document.querySelector("[data-forks]");
if (root) {
  const say = root.querySelector("[data-forks-say]");
  const svg = root.querySelector("[data-forks-svg]");
  const list = root.querySelector("[data-forks-path]");
  const recipe = root.querySelector("[data-forks-recipe]");
  const text = root.querySelector("[data-forks-text]");
  const play = root.querySelector("[data-forks-play]");
  const next = root.querySelector("[data-forks-next]");
  const box = root.querySelector("[data-forks-run]");
  let tree = JSON.parse(root.querySelector("[data-forks-tree]").textContent);
  // The count of the asks: an answer to an old ask is dropped.
  let asked = 0;

  function el(tag, textContent) {
    return Object.assign(document.createElement(tag), { textContent });
  }

  function draw() {
    const drawing = forksSvg(tree);
    svg.setAttribute("viewBox", `0 0 ${drawing.width} ${drawing.height}`);
    svg.setAttribute("aria-label", forksLabel(tree));
    svg.innerHTML = drawing.body;
    say.className = "forks-say";
    say.textContent = forksSay(tree);
    const path = forksPath(tree);
    list.replaceChildren(
      ...path.slice(1).map((p) => {
        const li = document.createElement("li");
        li.append("Random draw " + p.forkAt);
        if (p.cause) li.append(": ", el("q", p.cause));
        li.append(". A new timeline starts here with seed ", el("code", p.seed), ".");
        if (p.failed) li.append(el("strong", " It has the bug."));
        return li;
      }),
    );
    const bug = path.length ? tree.lines[tree.bug] : null;
    recipe.hidden = !bug;
    play.hidden = !bug;
    text.textContent = bug ? bug.recipe : "";
    box.replaceChildren();
  }

  // One ask at a time: the two buttons are off until the engine answers.
  function busy(on) {
    play.disabled = on;
    next.disabled = on;
  }

  async function replay() {
    const mine = ++asked;
    busy(true);
    try {
      const { run } = await runConfig({ ...tree.run, recipe: tree.lines[tree.bug].recipe });
      if (mine !== asked) return;
      const section = document.createElement("section");
      section.className = "run";
      section.setAttribute("aria-label", "The timeline of the bug");
      box.replaceChildren(section);
      const player = new Player(section, { run, source: "live", label: "the timeline of the bug", address: false, seedField: false });
      setActive(player);
      const at = violationAt(run);
      if (at >= 0) player.seek(at);
    } catch (e) {
      if (mine !== asked) return;
      say.className = "forks-say bad";
      say.textContent = "The engine did not run: " + e.message;
    } finally {
      if (mine === asked) busy(false);
    }
  }

  async function explore() {
    const mine = ++asked;
    busy(true);
    say.className = "forks-say";
    say.textContent = "The explorer runs the next seeds.";
    try {
      // The engine explores the next seeds and stops at the first one whose
      // first run has no bug and whose tree has the bug two forks deep.
      const { run: found } = await runForks({ ...tree.config, seed: tree.config.seed + 1, search: 50 });
      if (mine !== asked) return;
      tree = found;
      draw();
    } catch (e) {
      if (mine !== asked) return;
      say.className = "forks-say bad";
      say.textContent = "The engine did not run: " + e.message;
    } finally {
      if (mine === asked) busy(false);
    }
  }

  for (const button of [play, next]) {
    button.addEventListener("pointerenter", warm, { once: true });
    button.addEventListener("focus", warm, { once: true });
  }
  play.addEventListener("click", replay);
  next.addEventListener("click", explore);
  next.hidden = false;
  play.hidden = tree.bug === null;
}

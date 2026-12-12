// The live parts of the journal page (/extras/journal/). The page holds a
// recorded seed; a button asks the engine for the next seed
// (crates/moonpool-wasm-demo/src/journal.rs, the real moonpool-journal on the
// simulated disk) and every part draws it. The engine decides each thing:
// this file draws.
import { runJournal, warm } from "./engine.js";
import { journalHtml } from "./journal-model.js";

const parts = document.querySelectorAll("[data-journal]");
const buttons = document.querySelectorAll("[data-journal-next]");
let seed = Number(document.querySelector('[data-journal="seed"]')?.textContent ?? 0);
let asked = 0;

function draw(run) {
  const html = journalHtml(run);
  for (const el of parts) el.innerHTML = html[el.dataset.journal] ?? "";
}

async function next() {
  const mine = ++asked;
  for (const b of buttons) b.disabled = true;
  try {
    const { run } = await runJournal({ seed: seed + 1 });
    if (mine !== asked) return;
    seed = run.seed;
    draw(run);
  } catch (e) {
    if (mine !== asked) return;
    for (const el of document.querySelectorAll('[data-journal="seed"]')) el.textContent = `${seed} (the engine did not run: ${e.message})`;
  } finally {
    if (mine === asked) for (const b of buttons) b.disabled = false;
  }
}

for (const b of buttons) {
  b.addEventListener("pointerenter", warm, { once: true });
  b.addEventListener("focus", warm, { once: true });
  b.addEventListener("click", next);
}

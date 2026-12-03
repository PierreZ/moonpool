// The live faults of the catalogue (/faults/): a card of a fault that the
// transfer can show has a button. The engine runs seeds with only this fault
// on until the simulator records the strike (crates/moonpool-wasm-demo/
// src/strike.rs), and the player shows that run at the event of the fault.
// The page holds no simulation logic: the engine says which run and which
// event. A search that the reader closes still ends in the worker before
// the next one starts.
import { runFind, warm } from "./engine.js";
import { Player, setActive } from "./player.js";
import { eventText } from "./run-model.js";

const dialog = document.querySelector("[data-strike-dialog]");
const buttons = [...document.querySelectorAll("[data-strike]")];
if (dialog && typeof dialog.showModal === "function") {
  const title = dialog.querySelector("[data-strike-title]");
  const say = dialog.querySelector("[data-strike-say]");
  const box = dialog.querySelector("[data-strike-run]");
  // The count of the searches: a search that ends after a later one is old.
  let asked = 0;

  dialog.querySelector("[data-strike-close]").addEventListener("click", () => dialog.close());
  dialog.addEventListener("close", () => {
    asked += 1;
    box.replaceChildren();
  });

  async function watch(button) {
    const mine = ++asked;
    const name = button.dataset.name;
    title.textContent = "⚡ " + name;
    say.className = "strike-say";
    say.textContent = "The simulator runs seeds of a transfer of money until this fault strikes.";
    box.replaceChildren();
    dialog.showModal();
    try {
      const { run: found } = await runFind({ fault: button.dataset.strike });
      if (mine !== asked) return;
      if (!found.run) {
        say.textContent = "No seed of the first " + found.seeds + " shows this fault. It is rare.";
        return;
      }
      // The engine says what was on while the seeds ran.
      say.textContent =
        (found.seeds === 1 ? "The first seed shows it." : "Seed " + found.run.config.seed + " is the first of " + found.seeds + " seeds that shows it.") +
        " On: " + found.on.join(", ") + ". All the other faults are off. The run stops at the fault: step from there.";
      const root = document.createElement("section");
      root.className = "run";
      root.setAttribute("aria-label", "The run where the fault strikes");
      box.append(root);
      const player = new Player(root, { run: found.run, source: "live", label: found.on.join(", "), address: false, seedField: false });
      const at = found.run.events.findIndex((e) => e.seq === found.struck);
      // The arrow keys step this run, not the run of an earlier card.
      setActive(player);
      player.seek(at);
      // The line of the fault, as the simulator recorded it.
      if (at >= 0) say.append(Object.assign(document.createElement("code"), { className: "strike-ev", textContent: eventText(found.run.events[at]).trim() }));
    } catch (e) {
      if (mine !== asked) return;
      say.className = "strike-say bad";
      say.textContent = "The engine did not run: " + e.message;
    }
  }

  for (const button of buttons) {
    button.hidden = false;
    button.addEventListener("pointerenter", warm, { once: true });
    button.addEventListener("focus", warm, { once: true });
    button.addEventListener("click", () => watch(button));
  }
}

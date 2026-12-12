// The engine of the site in a Web Worker (#416 (engine and player)): the
// moonpool simulation compiled to wasm (crates/moonpool-wasm-demo, staged by
// scripts/build-wasm-demo.sh). A run blocks this thread, not the page.
//
// In: { id, config, op } (op "run", the default, "coverage", "explore",
// "forks", "journal" or "timeline").
// Out: { id, json, ms } or { id, error }; during an "explore", also
// { id, progress: { runs, floor } }.
import init, { coverage, explore, forks, journal, run, timeline } from "./wasm-demo/pkg/moonpool_wasm_demo.js";

const OPS = { run, coverage, explore, forks, journal, timeline };
let current = 0;
// The engine calls it during an exploration (crates/moonpool-wasm-demo/src/lib.rs).
globalThis.dungeonProgress = (runs, floor) => self.postMessage({ id: current, progress: { runs, floor } });

const ready = init().then(
  () => null,
  (e) => "the wasm engine did not load: " + e
);

self.onmessage = async (msg) => {
  const { id, config, op } = msg.data;
  const failed = await ready;
  if (failed) {
    self.postMessage({ id, error: failed });
    return;
  }
  const t0 = performance.now();
  current = id;
  try {
    const json = (OPS[op] || run)(JSON.stringify(config));
    self.postMessage({ id, json, ms: performance.now() - t0 });
  } catch (e) {
    // A panic of the engine is a trap here: answer, so the page does not wait.
    self.postMessage({ id, error: "the engine stopped: " + (e?.message || e) });
  }
};

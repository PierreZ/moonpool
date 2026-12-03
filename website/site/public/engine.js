// The page side of the engine (#416 (engine and player)): one Web Worker per
// page, made on the first need, so the wasm loads only when a run is near the
// screen or at the first click.
let worker = null;
let next = 0;
const waiting = new Map();

function fail(error) {
  for (const w of waiting.values()) w.reject(new Error(error));
  waiting.clear();
}

function start() {
  if (worker) return worker;
  worker = new Worker(new URL("./engine-worker.js", import.meta.url), { type: "module" });
  worker.onmessage = (msg) => {
    const { id, json, ms, error, progress } = msg.data;
    const w = waiting.get(id);
    if (!w) return;
    if (progress) return w.progress?.(progress);
    waiting.delete(id);
    if (error) return w.reject(new Error(error));
    const run = JSON.parse(json);
    if (run.error) return w.reject(new Error(run.error));
    w.resolve({ run, ms });
  };
  worker.onerror = (e) => {
    e.preventDefault();
    fail("the engine worker stopped: " + (e.message || "no message"));
  };
  return worker;
}

/** Load the worker and the wasm now, before the first run. */
export function warm() {
  start();
}

function ask(op, config, progress) {
  return new Promise((resolve, reject) => {
    const id = ++next;
    waiting.set(id, { resolve, reject, progress });
    start().postMessage({ id, config, op });
  });
}

/** Run one config in the worker: resolves to `{ run, ms }`. */
export function runConfig(config) {
  return ask("run", config);
}

/**
 * Run seeds until the scenario's checks are stable (`coverage` of the
 * engine, crates/moonpool-wasm-demo/src/coverage.rs): resolves to
 * `{ run, ms }`, where `run` is the coverage result.
 */
export function runCoverage(config) {
  return ask("coverage", config);
}

/**
 * Explore one seed of the dungeon (crates/moonpool-wasm-demo/src/explore.rs):
 * resolves to `{ run, ms }`, where `run` is the tree. `progress({ runs,
 * floor })` is called while it runs.
 */
export function runExplore(config, progress) {
  return ask("explore", config, progress);
}

/**
 * Run seeds with one fault on until it strikes (`find` of the engine,
 * crates/moonpool-wasm-demo/src/strike.rs): resolves to `{ run, ms }`, where
 * `run` is the result: the count of seeds, and the first run with the fault.
 */
export function runFind(config) {
  return ask("find", config);
}

/**
 * Explore one seed of the transfer (`forks` of the engine,
 * crates/moonpool-wasm-demo/src/forks.rs): resolves to `{ run, ms }`, where
 * `run` is the tree of its timelines.
 */
export function runForks(config) {
  return ask("forks", config);
}

/** Replay one timeline of the dungeon with its floor maps: `{ run, ms }`. */
export function runTimeline(config) {
  return ask("timeline", config);
}

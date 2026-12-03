// The places of the site (Pierre, 2026-12-03: "the guide is literally another
// website in the website"). The book is no longer a separate place: each
// chapter of book/src/SUMMARY.md sits in one place of the top bar, beside the
// live pages of that place, at its own address. SUMMARY.md stays the one
// source of the order of the chapters; this file says only where each one is.
import { chapters, GUIDE_INDEX, pathOf } from "./book.mjs";
import { SECTIONS } from "./sections.mjs";
import { EXTRAS } from "./extras.mjs";

const section = (key) => SECTIONS.find((s) => s.key === key);
const sectionPlace = (key) => {
  const s = section(key);
  return { key, name: s.name, path: s.path, pages: [{ title: s.name, path: s.path }, ...s.pages.filter((p) => p.path).map((p) => ({ title: p.name, path: p.path }))] };
};

/** The places, in the order of the top bar. `pages` are the pages of a place that are not chapters. */
export const PLACES = [
  { key: "start", name: "Start", path: "start/", pages: [{ title: "Start", path: "start/" }, { title: "Quick start", path: "start/quick-start/" }] },
  sectionPlace("simulation"),
  sectionPlace("faults"),
  sectionPlace("bugs"),
  { key: "reference", name: "Reference", path: "reference/", pages: [{ title: "Reference", path: "reference/" }] },
  {
    key: "extras", name: "Extras", path: "extras/",
    pages: [{ title: "Extras", path: "extras/" }, ...EXTRAS.filter((e) => e.path).map((e) => ({ title: e.name, path: e.path })), { title: "All the crates", path: "extras/crates/" }],
  },
];

// The place of each chapter of depth 0 (its children go with it), then the
// chapters that leave their parent. A chapter that is in neither list fails
// the build, so a new chapter cannot miss its place.
const HEADS = {
  "llms.md": "start",
  "foreword/01-state.md": "start",
  "part1-why/01-case-for-simulation.md": "start",
  "part1-why/02-prevention-vs-discovery.md": "start",
  "part1-why/03-mocks-to-simulation.md": "start",
  "part1-why/04-history.md": "start",
  "part1-why/05-why-moonpool.md": "start",
  "part3-building/01-first-simulation.md": "start",
  "part4-integration/01-standalone-sim.md": "start",
  "part4-integration/05-production.md": "start",
  "part4-integration/06-migrating-existing-code.md": "start",
  "part2-foundations/01-determinism.md": "simulation",
  "part2-foundations/04-provider-pattern.md": "simulation",
  "part2-foundations/12-same-code.md": "simulation",
  "part2-foundations/08-process-workload.md": "simulation",
  "part3-building/25-metrics.md": "extras",
  "part4-integration/07-wasm.md": "simulation",
  "part4-networking/01-simulating-network.md": "simulation",
  "part3-building/06-chaos-vs-simulation.md": "faults",
  "part3-building/07-chaos.md": "faults",
  "part3-building/12-assertions.md": "bugs",
  "part3-building/17-events-and-invariants.md": "bugs",
  "part3-building/19-designing-workloads.md": "bugs",
  "part3-building/20-debugging.md": "bugs",
  "part3-building/24-discovering-properties.md": "bugs",
  "part5-building-on-top/01-exploration.md": "bugs",
  "part5-building-on-top/08-journal.md": "extras",
  "part5-building-on-top/09-walk.md": "extras",
  "appendix/01-assertion-reference.md": "reference",
  "appendix/02-crate-map.md": "reference",
  "appendix/03-configuration.md": "reference",
  "appendix/04-fault-reference.md": "reference",
  "appendix/05-glossary.md": "reference",
  "appendix/06-sim-compatibility.md": "reference",
  "appendix/07-calibration.md": "reference",
  "appendix/08-xtask.md": "reference",
};
const MOVED = {
  "part3-building/35-trace-checking.md": "extras",
  "part4-integration/08-hyper-stack.md": "extras",
  "part4-networking/02-rpc.md": "extras",
  "part4-networking/03-rpc-guarantees.md": "extras",
  "part4-networking/04-rpc-operations.md": "extras",
};

/**
 * Give each chapter its place. A chapter that leaves its parent is at depth 0
 * in its new place, and its own children go with it.
 * @param {{ title: string, file: string, depth: number }[]} list SUMMARY order
 * @returns {{ title: string, file: string, depth: number, place: string }[]}
 */
export function placed(list, heads = HEADS, moved = MOVED) {
  const keys = new Set(PLACES.map((p) => p.key));
  const out = [];
  let head;
  let lift; // the last moved chapter: its place, and its depth in SUMMARY.md
  for (const c of list) {
    if (GUIDE_INDEX.includes(c.file)) continue;
    if (lift && c.depth <= lift.depth) lift = undefined;
    let place, depth = c.depth;
    if (moved[c.file]) { place = moved[c.file]; depth = 0; lift = { place, depth: c.depth }; }
    else if (lift) { place = lift.place; depth = c.depth - lift.depth; }
    else if (c.depth === 0) { place = heads[c.file]; head = place; }
    else place = head;
    if (!keys.has(place)) throw new Error(`${c.file} has no place (src/lib/places.mjs)`);
    out.push({ ...c, depth, place });
  }
  const names = new Set(list.map((c) => c.file));
  const stale = [...Object.keys(heads), ...Object.keys(moved)].filter((f) => !names.has(f));
  if (stale.length) throw new Error(`src/lib/places.mjs names [${stale}], which SUMMARY.md does not list`);
  return out;
}

/** The chapters of the book with their places. */
export function placedChapters() {
  return placed(chapters());
}

/** The place with this key. */
export function placeByKey(key) {
  const place = PLACES.find((p) => p.key === key);
  if (!place) throw new Error(`${key} is not a place of PLACES (src/lib/places.mjs)`);
  return place;
}

/** The place of a chapter, and the chapters before and after it there. */
export function placeOfChapter(file, list = placedChapters()) {
  const me = list.find((c) => c.file === file);
  if (!me) throw new Error(`${file} is not a chapter of SUMMARY.md`);
  const mine = list.filter((c) => c.place === me.place);
  const i = mine.indexOf(me);
  return { place: placeByKey(me.place), prev: mine[i - 1], next: mine[i + 1] };
}

/**
 * The sidebar of a place: its pages, then its chapters as a tree.
 * @returns {{ pages: { title: string, path: string }[], chapters: { title: string, path: string, children: any[] }[] }}
 */
export function shelf(key, list = placedChapters()) {
  const place = placeByKey(key);
  const roots = [];
  for (const c of list.filter((c) => c.place === key)) {
    let level = roots;
    for (let d = 0; d < c.depth && level.length; d++) level = level[level.length - 1].children;
    level.push({ title: c.title, path: pathOf(c.file), children: [] });
  }
  return { pages: place.pages, chapters: roots };
}

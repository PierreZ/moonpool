// The tree of timelines of "Guide the search" (/search/), as a drawing. The
// tree comes from the engine (crates/moonpool-wasm-demo/src/forks.rs); this
// file only places it: no rule of the simulation is here.

/** The lines from the root to the bug line, or `[]` when the tree has no bug line. */
export function forksPath(tree) {
  if (tree.bug === null || tree.bug === undefined) return [];
  const chain = [];
  for (let i = tree.bug; i !== null && i !== undefined; i = tree.lines[i].parent) chain.unshift(i);
  return chain.map((i, k) => {
    const line = tree.lines[i];
    const parent = line.parent === null ? null : tree.lines[line.parent];
    // The discovery of the parent at the draw of the fork, when it names an assertion.
    const cause = parent ? (parent.found.find((f) => f.at === line.fork_at)?.what ?? null) : null;
    return { step: k, index: i, forkAt: line.fork_at, seed: line.seed, cause, failed: line.failed };
  });
}

/** One sentence that says what the tree shows. */
export function forksSay(tree) {
  const n = tree.lines.length;
  const seed = tree.config.seed;
  if (tree.lines[0].failed) return `The first run of seed ${seed} has the bug already. Explore another seed.`;
  if (tree.bug === null || tree.bug === undefined) return `Seed ${seed}: ${n} timelines, and no one has the bug. Explore another seed.`;
  const at = tree.lines[tree.bug].depth;
  return `Seed ${seed}: the first run has no bug. The explorer ran ${n} timelines from its discoveries. The bug is ${at} ${at === 1 ? "fork" : "forks"} from the start.`;
}

/** The rows of the drawing: each line once, a parent above its children. */
export function forksRows(tree) {
  const kids = tree.lines.map(() => []);
  tree.lines.forEach((l, i) => l.parent !== null && kids[l.parent].push(i));
  const rows = [];
  const walk = (i) => {
    rows.push(i);
    kids[i].forEach(walk);
  };
  walk(0);
  return rows;
}

const W = 520;
const LEFT = 12;
const RIGHT = 470;
const ROW = 15;
const TOP = 16;

/** The drawing, as the inner SVG and its size. */
export function forksSvg(tree) {
  const rows = forksRows(tree);
  const rowOf = new Map(rows.map((i, r) => [i, r]));
  const y = (i) => TOP + rowOf.get(i) * ROW;
  const last = Math.max(1, ...tree.lines.map((l) => Math.max(l.fork_at ?? 0, ...l.found.map((f) => f.at))));
  // The forks sit in the first three quarters: a line goes on after its last fork.
  const x = (draw) => LEFT + (draw / last) * (RIGHT - LEFT) * 0.75;
  const path = forksPath(tree);
  const onPath = new Set(path.map((p) => p.index));
  const elbow = (l, i) => `M${x(l.fork_at).toFixed(1)} ${y(l.parent)} V${y(i)} H${RIGHT}`;
  const out = [];
  tree.lines.forEach((l, i) => {
    out.push(`<path class="ln" d="${l.parent === null ? `M${LEFT} ${y(i)} H${RIGHT}` : elbow(l, i)}" />`);
  });
  // The way from the start to the bug, over the tree.
  path.forEach((p, k) => {
    const line = tree.lines[p.index];
    const next = path[k + 1];
    const from = line.parent === null ? `M${LEFT} ${y(p.index)}` : `M${x(line.fork_at).toFixed(1)} ${y(line.parent)} V${y(p.index)}`;
    const to = next ? x(next.forkAt).toFixed(1) : RIGHT;
    out.push(`<path class="${next ? "s-ac" : "s-bg"}" d="${from} H${to}" />`);
  });
  tree.lines.forEach((l, i) => {
    if (l.failed && !onPath.has(i)) out.push(`<circle class="bg" cx="${RIGHT}" cy="${y(i)}" r="2.5" />`);
  });
  path.forEach((p, k) => {
    if (k === 0) return;
    const parent = tree.lines[p.index].parent;
    const cx = x(p.forkAt).toFixed(1);
    out.push(`<circle class="ac" cx="${cx}" cy="${y(parent)}" r="6.5" /><text class="fk" x="${cx}" y="${y(parent) + 3.5}" text-anchor="middle">${k}</text>`);
  });
  if (path.length) {
    const bug = path[path.length - 1].index;
    out.push(`<circle class="bg" cx="${RIGHT}" cy="${y(bug)}" r="5" /><text class="bg strong" x="${RIGHT + 9}" y="${y(bug) + 4}">bug</text>`);
  }
  const h = TOP + rows.length * ROW + 12;
  out.push(`<text class="mu small" x="${LEFT}" y="${h - 3}">time →</text>`);
  return { width: W, height: h, body: out.join("") };
}

/** The words for a screen reader. */
export function forksLabel(tree) {
  const path = forksPath(tree);
  const causes = path.filter((p) => p.cause).map((p) => p.cause);
  return `A tree of ${tree.lines.length} timelines of seed ${tree.config.seed}.` + (path.length ? ` The way to the bug has ${path.length - 1} forks${causes.length ? ": " + causes.join(", then ") : ""}.` : " No fork of this tree found the bug.");
}

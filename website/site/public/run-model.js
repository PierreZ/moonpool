// What the player draws, read from a run of the site's engine. Each function here only reads the run: the messages, the
// faults, the dead spans and the checks come from its events. No simulation
// logic is in this file. `src/lib/player.test.mjs` tests it.
//
// The model of a run is `Run` in crates/moonpool-wasm-demo/src/engine.rs.

/** The lanes, top to bottom: the workload, then the processes. */
export function lanes(run) {
  const work = run.processes.filter((p) => p.role === "workload");
  const procs = run.processes.filter((p) => p.role !== "workload");
  return work.concat(procs).map((p) => ({ ip: p.ip, name: p.name, role: p.role }));
}

/**
 * Each message with the index of its `msg_send` and `msg_recv` events, so the
 * player shows it from the step where it left.
 */
export function messages(run) {
  const send = new Map();
  const recv = new Map();
  run.events.forEach((e, i) => {
    if (e.name === "msg_send" && !send.has(e.fields.msg)) send.set(e.fields.msg, i);
    if (e.name === "msg_recv" && !recv.has(e.fields.msg)) recv.set(e.fields.msg, i);
  });
  return run.messages.map((m) => ({
    ...m,
    sendAt: send.has(m.id) ? send.get(m.id) : -1,
    recvAt: recv.has(m.id) ? recv.get(m.id) : -1,
  }));
}

/** The lane (an ip) that a fault hits, or the two ends of a cut link. */
export function faultTarget(fault) {
  const f = fault.fields || {};
  if (f.from && f.to) return { link: [f.from, f.to] };
  if (f.ip) return { ip: f.ip };
  return {};
}

/** A short glyph per fault family. Colour is never the only sign. */
export function faultGlyph(kind) {
  if (kind.startsWith("process_")) return "▼";
  if (kind.startsWith("storage_") || kind.startsWith("disk_")) return "▣";
  return "⌁";
}

/**
 * The spans where a process is down: from its `bank_stop` event or a
 * `process_force_kill` fault, to its next `bank_boot`, or to the end.
 * `start` and `end` are event indexes; `end` is -1 when it never came back.
 */
export function downSpans(run) {
  const spans = [];
  const open = new Map();
  run.events.forEach((e, i) => {
    let ip = null;
    if (e.name === "bank_stop") ip = e.source;
    else if (e.name === "sim_fault" && e.fields.kind === "process_force_kill") ip = e.fields.ip;
    if (ip && !open.has(ip)) {
      open.set(ip, { ip, start: i, startMs: e.time_ms, end: -1, endMs: null });
    } else if (e.name === "bank_boot" && open.has(e.source)) {
      const span = open.get(e.source);
      span.end = i;
      span.endMs = e.time_ms;
      spans.push(span);
      open.delete(e.source);
    }
  });
  return spans.concat([...open.values()]);
}

/** The index of the event where the invariant broke first, or -1. */
export function violationAt(run) {
  const v = run.report.first_violation;
  if (!v) return -1;
  return run.events.findIndex((e) => e.seq === v.seq);
}

/** One event as a line of text: time, source, name, fields. */
export function eventText(e) {
  const fields = Object.entries(e.fields)
    .filter(([k]) => !(e.name === "sim_fault" && k === "kind"))
    .map(([k, v]) => k + "=" + v)
    .join(" ");
  const name = e.name === "sim_fault" ? e.fields.kind : e.name;
  return String(e.time_ms).padStart(5) + " ms  " + e.source.padEnd(8) + "  " + name + (fields ? "  " + fields : "");
}

/** The key figures of a run. */
export function figures(run) {
  const delivered = run.messages.filter((m) => m.received_ms !== null).length;
  return {
    simMs: run.report.sim_time_ms,
    events: run.events.length,
    messages: delivered + "/" + run.messages.length,
    faults: run.faults.length,
    done: run.events.filter((e) => e.name === "transfer_done").length,
    print: run.fingerprint.events.slice(0, 8) + "/" + run.fingerprint.draws,
  };
}

/** A seed from the address (`?seed=256`), or null. */
export function seedFrom(search) {
  const p = new URLSearchParams(search);
  if (!p.has("seed")) return null;
  const s = p.get("seed").trim();
  return /^[0-9]{1,15}$/.test(s) ? Number(s) : null;
}

/**
 * The recipe of a timeline of the dungeon page (src/runs/dungeon.json): the
 * forks of its ancestors, then its own, as moonpool writes a recipe
 * (`"count@seed -> count@seed"`). The root has the empty recipe.
 */
export function dungeonRecipe(nodes, i) {
  const forks = [];
  for (let n = nodes[i]; n && n.fork !== null; n = nodes[n.parent]) forks.push(n.fork);
  return forks.reverse().join(" -> ");
}

/** The ancestors of a timeline and itself, from the root. */
export function dungeonChain(nodes, i) {
  const chain = [];
  for (let k = i; k !== null && k !== undefined; k = nodes[k].parent) chain.push(k);
  return chain.reverse();
}

/** The floor of a journey at a draw: the last `floor` mark at or before it. */
export function dungeonFloorAt(journey, draw) {
  let floor = 1;
  for (const m of journey.marks) {
    if (m.at > draw) break;
    if (m.what === "floor") floor = m.floor;
  }
  return floor;
}

/**
 * The figures of an exploration of the dungeon: timelines, the deepest floor
 * and the first timeline that reached it, the root's floor, and the first
 * timeline that found the treasure (or null).
 */
export function dungeonFigures(tree) {
  let deepest = 0;
  tree.nodes.forEach((n, i) => {
    if (n.journey.floor > tree.nodes[deepest].journey.floor) deepest = i;
  });
  const bug = tree.nodes.findIndex((n) => n.failed);
  return {
    timelines: tree.nodes.length,
    deepest,
    floor: tree.nodes[deepest].journey.floor,
    rootFloor: tree.nodes[0].journey.floor,
    bug: bug < 0 ? null : bug,
    discoveries: tree.totals.discoveries,
  };
}

/**
 * How many runs of a tree reach each floor: entry `k` is the count for floor
 * `k + 1`. A fork starts on the floor where its parent was at the fork.
 */
export function dungeonReach(tree) {
  return Array.from({ length: tree.floors }, (_, k) => tree.nodes.filter((n) => n.journey.floor > k).length);
}

/**
 * The first run of a tree on each floor: entry `k` is its index for floor
 * `k + 1`, or `null` when no run reaches that floor.
 */
export function dungeonFirst(tree) {
  return Array.from({ length: tree.floors }, (_, k) => {
    const i = tree.nodes.findIndex((n) => n.journey.floor > k);
    return i < 0 ? null : i;
  });
}

/**
 * The dungeon page's config from the address: `seed`, `runs`, and `forks=0`
 * for the same runs as plain seeds, with no explorer.
 */
export function dungeonConfig(search, defaults) {
  const p = new URLSearchParams(search);
  const seed = seedFrom(search);
  const runs = Number(p.get("runs"));
  return {
    seed: seed === null ? defaults.seed : seed,
    runs: defaults.choices.includes(runs) ? runs : defaults.runs,
    forks: p.get("forks") !== "0",
  };
}

/**
 * The path of a dungeon timeline, from the root: one leg per timeline of its
 * chain. Each leg runs from where that timeline forked (`from`, 0 for the
 * root) to where the next one forks from it (`to`, its end for the last).
 * `cause` names the discoveries of the parent at the fork draw: why the
 * explorer forked there. `marks` are the floors, keys and the end inside
 * the leg.
 */
export function dungeonPath(tree, i) {
  const chain = dungeonChain(tree.nodes, i);
  return chain.map((k, c) => {
    const n = tree.nodes[k];
    const from = n.fork_at ?? 0;
    const next = chain[c + 1];
    const to = next === undefined ? n.journey.end : tree.nodes[next].fork_at;
    const parent = n.parent === null ? null : tree.nodes[n.parent];
    const cause = parent
      ? [...new Set(parent.found.filter((f) => f[0] === from).map((f) => (f[2] === null ? tree.kinds[f[1]].replace(/_/g, " ") : tree.assertions[f[2]])))]
      : [];
    const marks = n.journey.marks.filter((m) => m.at > from && m.at <= to && (next !== undefined ? m.what === "floor" || m.what === "key" : true));
    // A fork is written "count@seed": after that count of draws of its
    // parent's segment, the timeline takes a new seed. The seed of a fork stays a string: it can be above 2^53.
    const seed = parent ? n.fork.split("@")[1] : String(n.seed);
    return { index: k, from, to, cause, seed, floor: dungeonFloorAt(n.journey, from), marks };
  });
}

/** A fixed place for a timeline inside the band of a floor (0 to 1), so the lines of a floor spread. */
export function dungeonLane(i) {
  if (i === 0) return 0.5;
  const h = Math.imul(i ^ 0x9e3779b9, 0x85ebca6b) >>> 0;
  return 0.1 + 0.8 * ((h % 997) / 997);
}

/**
 * The step line of a journey from draw `from` to draw `to`, as `[draw,
 * floor]` points: flat on a floor, then straight down at each new floor.
 */
export function dungeonSteps(journey, from, to) {
  let f = dungeonFloorAt(journey, from);
  const pts = [[from, f]];
  for (const m of journey.marks) {
    if (m.what !== "floor" || m.floor === f || m.at <= from || m.at > to) continue;
    pts.push([m.at, f]);
    f = m.floor;
    pts.push([m.at, f]);
  }
  pts.push([to, f]);
  return pts;
}

// ---- the "with and without" switch of a page ----
// A patch is a part of a config: `{ chaos: { reboots: false } }` or
// `{ bug: false }`. One level of nesting, as the config has.

const isObject = (v) => v !== null && typeof v === "object" && !Array.isArray(v);

/** The config with the patch on it. */
export function withPatch(config, patch) {
  const out = { ...config };
  for (const [k, v] of Object.entries(patch)) out[k] = isObject(v) ? { ...config[k], ...v } : v;
  return out;
}

/** The same keys as `patch`, with the values that `config` has: the patch that puts them back. */
export function patchFrom(config, patch) {
  const out = {};
  for (const [k, v] of Object.entries(patch)) {
    out[k] = isObject(v) ? Object.fromEntries(Object.keys(v).map((kk) => [kk, (config[k] ?? {})[kk]])) : config[k];
  }
  return out;
}

/** True when the config already has each value of the patch. */
export function hasPatch(config, patch) {
  return JSON.stringify(patchFrom(config, patch)) === JSON.stringify(patch);
}

// ---- the pages of step 7: simulated time, faults in your code, invariants ----


/**
 * The beats of a run of the transfer (crates/moonpool-wasm-demo/src/transfer.rs),
 * for the stage of the home page (public/transfer.js): one beat per event
 * that a reader must see, with one sentence. `at` is the index of the event.
 * `kind` tells the stage what to draw:
 * "start", "send" (the request arrives), "lost" (it does not), "applied",
 * "broken" (the payment that breaks the invariant), "duplicate", "drop" (the
 * bank drops its reply), "reply" (the answer arrives), "reply_lost",
 * "timeout", "done", "gave_up", "down", "up", "fault".
 * `alice` is the balance that the last event of the bank gave.
 */
export function transferBeats(run) {
  const broken = violationAt(run);
  const arrived = new Map(run.messages.map((m) => [m.id, m.received_ms !== null]));
  const beats = [];
  let alice = null;
  let boots = 0;
  run.events.forEach((e, at) => {
    const f = e.fields;
    const beat = (kind, text, more) => beats.push({ at, kind, text, alice, time_ms: e.time_ms, ...more });
    if (e.name === "bank_boot") {
      alice = f.alice;
      if (boots++ > 0) beat("up", `The bank starts again. Its disk says: Alice has ${alice}.`);
    } else if (e.name === "transfer_started") {
      beat("start", `The customer pays ${f.amount}. It is transfer ${f.transfer}.`, { transfer: f.transfer });
    } else if (e.name === "msg_send" && f.kind === "pay") {
      const n = f.tries;
      const what = n === 1 ? "The request goes to the bank." : `The customer sends transfer ${f.transfer} again.`;
      if (arrived.get(f.msg)) beat("send", what, { transfer: f.transfer, again: n > 1 });
      else beat("lost", what + " It is lost.", { transfer: f.transfer, again: n > 1 });
    } else if (e.name === "transfer_applied") {
      alice = f.alice;
      if (at === broken) beat("broken", `The bank pays transfer ${f.transfer} a second time. Alice has ${alice}.`, { transfer: f.transfer });
      else beat("applied", `The bank writes the transfer to its disk. Alice has ${alice}.`, { transfer: f.transfer });
    } else if (e.name === "transfer_duplicate") {
      alice = f.alice;
      beat("duplicate", `The bank knows transfer ${f.transfer}. It does not pay again. Alice has ${alice}.`, { transfer: f.transfer });
    } else if (e.name === "reply_dropped") {
      beat("drop", "The reply is lost.");
    } else if (e.name === "msg_send" && f.kind === "pay_ok") {
      if (arrived.get(f.msg)) beat("reply", "The bank answers: ok.");
      else beat("reply_lost", "The bank answers. The reply is lost.");
    } else if (e.name === "call_timed_out") {
      beat("timeout", "No answer. The customer waits to the end of its timeout.");
    } else if (e.name === "transfer_done") {
      beat("done", f.tries > 1 ? `The customer has its answer, after ${f.tries} tries.` : "The customer has its answer.", { transfer: f.transfer });
    } else if (e.name === "transfer_gave_up") {
      beat("gave_up", `The customer stops: no answer after ${f.tries} tries.`, { transfer: f.transfer });
    } else if (e.name === "bank_stop") {
      beat("down", "The bank stops.");
    } else if (e.name === "sim_fault") {
      if (f.kind === "process_force_kill") beat("down", "The bank crashes.");
      else if (!f.kind.startsWith("process_") && !f.kind.startsWith("storage_crash")) beat("fault", "A fault: " + f.kind.replace(/_/g, " ") + ".");
    }
  });
  return beats;
}

/**
 * The index of the last beat of the story of a run: the end of the first
 * transfer that the bank saw two times. A run where that does not happen is
 * its own story, to its last beat.
 */
export function storyEnd(beats) {
  const twice = beats.findIndex((b) => b.kind === "broken" || b.kind === "duplicate");
  if (twice < 0) return beats.length - 1;
  const end = beats.findIndex((b, i) => i > twice && (b.kind === "done" || b.kind === "gave_up"));
  return end < 0 ? beats.length - 1 : end;
}

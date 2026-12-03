// What the player draws, read from a run of the site's engine (#416 (engine
// and player)). Each function here only reads the run: the messages, the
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
 * The spans where a process is down: from its `server_stop` event or a
 * `process_force_kill` fault, to its next `server_boot`, or to the end.
 * `start` and `end` are event indexes; `end` is -1 when it never came back.
 */
export function downSpans(run) {
  const spans = [];
  const open = new Map();
  run.events.forEach((e, i) => {
    let ip = null;
    if (e.name === "server_stop") ip = e.source;
    else if (e.name === "sim_fault" && e.fields.kind === "process_force_kill") ip = e.fields.ip;
    if (ip && !open.has(ip)) {
      open.set(ip, { ip, start: i, startMs: e.time_ms, end: -1, endMs: null });
    } else if (e.name === "server_boot" && open.has(e.source)) {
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

/**
 * The first index where two runs record a different event, or -1 when every
 * event matches one by one. A run that is shorter differs at its end.
 */
export function firstDifference(a, b) {
  const n = Math.max(a.events.length, b.events.length);
  for (let i = 0; i < n; i++) {
    const x = a.events[i];
    const y = b.events[i];
    if (!x || !y || JSON.stringify(x) !== JSON.stringify(y)) return i;
  }
  return -1;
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
    committed: run.events.filter((e) => e.name === "write_committed").length,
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

/** The fates of a crash, in the order of the storage page's legend. */
export const FATES = ["kept_old", "kept_new", "lost", "latent", "shorn", "lost_synced"];

/**
 * The sectors of each server's log after the event at `cursor`: `written`
 * after `log_written`, `durable` after `log_synced` (a `sync_all` makes every
 * written sector durable), then the fate a `storage_crash_sectors` fault
 * gave it, and nothing after a `storage_wipe`. A Map from ip to a Map from
 * sector to state.
 */
export function sectorStates(run, cursor) {
  const out = new Map();
  const disk = (ip) => {
    if (!out.has(ip)) out.set(ip, new Map());
    return out.get(ip);
  };
  for (let i = 0; i <= cursor && i < run.events.length; i++) {
    const e = run.events[i];
    const f = e.fields;
    if (e.name === "log_written") disk(e.source).set(f.sector, "written");
    else if (e.name === "log_synced") {
      const d = disk(e.source);
      for (const [s, state] of d) if (state === "written") d.set(s, "durable");
      d.set(f.sector, "durable");
    } else if (e.name === "sim_fault" && f.kind === "storage_wipe") disk(f.ip).clear();
    else if (e.name === "sim_fault" && f.kind === "storage_crash_sectors") {
      const d = disk(f.ip);
      for (const fate of FATES) {
        for (const s of String(f[fate] || "").split(",").filter(Boolean)) d.set(Number(s), fate);
      }
    }
  }
  return out;
}

/** The sectors that a sync reported durable and a crash lost (the oracle). */
export function lostSynced(run) {
  return run.faults
    .filter((f) => f.kind === "storage_crash_sectors" && f.fields.lost_synced)
    .map((f) => ({ ip: f.fields.ip, sectors: f.fields.lost_synced, time_ms: f.time_ms }));
}

/** How many faults of each kind a run recorded. */
export function faultCounts(run) {
  const out = {};
  for (const f of run.faults) out[f.kind] = (out[f.kind] || 0) + 1;
  return out;
}

/**
 * Each reboot of a server: when it went down, its kind (`graceful`, `crash`,
 * `wipe`), when it booted again (`back`, at event `backIndex`) and the
 * version it read from its disk.
 */
export function reboots(run) {
  const out = [];
  const open = new Map();
  run.events.forEach((e, i) => {
    const f = e.fields;
    if (e.name === "sim_fault" && f.kind === "process_graceful_shutdown" && !open.has(f.ip)) {
      open.set(f.ip, { ip: f.ip, kind: "graceful", at: e.time_ms, index: i, back: null, backIndex: -1, version: null });
    } else if (e.name === "sim_fault" && f.kind === "process_force_kill") {
      if (!open.has(f.ip)) open.set(f.ip, { ip: f.ip, kind: "crash", at: e.time_ms, index: i, back: null, backIndex: -1, version: null });
    } else if (e.name === "sim_fault" && f.kind === "storage_wipe" && open.has(f.ip)) {
      open.get(f.ip).kind = "wipe";
    } else if (e.name === "server_boot" && open.has(e.source)) {
      const r = open.get(e.source);
      r.back = e.time_ms;
      r.backIndex = i;
      r.version = f.version;
      out.push(r);
      open.delete(e.source);
    }
  });
  return out.concat([...open.values()]).sort((a, b) => a.index - b.index);
}

/** The most servers down at the same time, from the down spans. */
export function mostDown(run) {
  const edges = [];
  for (const s of downSpans(run)) {
    edges.push([s.start, 1]);
    edges.push([s.end >= 0 ? s.end : run.events.length, -1]);
  }
  edges.sort((a, b) => a[0] - b[0] || a[1] - b[1]);
  let now = 0;
  let most = 0;
  for (const [, d] of edges) {
    now += d;
    most = Math.max(most, now);
  }
  return most;
}

/** The `hint!` labels where the simulator rebooted a process, in order. */
export function hintStrikes(run, name) {
  return run.events.filter((e) => e.name === name).map((e) => ({ ip: e.source, label: e.fields.label, time_ms: e.time_ms }));
}

/** The newest version the workload saw committed at or before event `index`, or 0. */
export function committedAt(run, index) {
  let v = 0;
  for (let i = 0; i <= index && i < run.events.length; i++) {
    const e = run.events[i];
    if (e.name === "write_committed") v = Math.max(v, e.fields.version);
  }
  return v;
}

/**
 * The walk back from a broken read of the register to the cause, one step
 * per event: the read, the reply it kept, what that server served, the
 * commit it missed, the write that never reached it, and the rule the read
 * broke. Each step is `{ index, text }`. Empty when the run passed.
 */
export function walkBack(run) {
  const v = violationAt(run);
  if (v < 0) return [];
  const ev = run.events;
  const read = ev[v];
  const client = read.source;
  const seen = read.fields.version;
  const replies = read.fields.replies;
  const rounds = new Set(["write_committed", "write_failed", "read_returned", "read_failed"]);
  const roundStart = (end) => {
    let i = end;
    while (i > 0 && !(rounds.has(ev[i - 1].name) && ev[i - 1].source === client)) i--;
    return i;
  };
  let commit = -1;
  for (let i = 0; i < v; i++) {
    if (ev[i].name === "write_committed" && ev[i].fields.version > seen) commit = i;
  }
  const kept = [];
  for (let i = roundStart(v); i < v && kept.length < replies; i++) {
    const e = ev[i];
    if (e.name === "msg_recv" && e.source === client && e.fields.kind === "read_reply") kept.push(i);
  }
  const steps = [{ index: v, text: "The read returned version " + seen + "." }];
  const stale = kept.find((i) => {
    const s = servedFor(ev, ev[i]);
    return s >= 0 && ev[s].fields.version === seen;
  });
  if (stale === undefined || commit < 0) return steps;
  const server = ev[stale].fields.from;
  const served = servedFor(ev, ev[stale]);
  const version = ev[commit].fields.version;
  steps.push({
    index: stale,
    text: "The client kept " + (replies === 1 ? "one reply" : replies + " replies") + ", the first to come back: this one, from " + server + ".",
  });
  steps.push({ index: served, text: server + " served version " + seen + ": it did not have version " + version + "." });
  steps.push({ index: commit, text: "Version " + version + " was committed before the read, with " + ev[commit].fields.acks + " acks." });
  const sends = [];
  for (let i = roundStart(commit); i < commit; i++) {
    if (ev[i].name === "msg_send" && ev[i].source === client && ev[i].fields.kind === "write") sends.push(i);
  }
  const toServer = sends.find((i) => ev[i].fields.to === server);
  if (toServer === undefined) {
    const to = sends.map((i) => ev[i].fields.to).join(" and ");
    steps.push({
      index: sends.length ? sends[0] : commit,
      text: "The write of version " + version + " went to " + (to || "no server") + ". The call to " + server + " got no connection before its timeout, so " + server + " never had it.",
    });
  } else {
    const msg = run.messages.find((m) => m.id === ev[toServer].fields.msg);
    steps.push({
      index: toServer,
      text: msg && msg.received_ms === null
        ? "The write of version " + version + " to " + server + " was lost on the way."
        : "The write of version " + version + " to " + server + " arrived after the commit.",
    });
  }
  const quorum = Math.floor(lanesOf(run) / 2) + 1;
  steps.push({
    index: v,
    text: "A quorum of replies (" + quorum + " of " + lanesOf(run) + ") always holds one server that has version " + version +
      ". The read kept " + replies + ". That is the bug: a read must wait for a quorum.",
  });
  return steps;
}

/** The `read_served` event of the server that sent a reply, or -1. */
function servedFor(ev, recv) {
  const send = ev.findIndex((e) => e.name === "msg_send" && e.fields.msg === recv.fields.msg);
  for (let i = send - 1; i >= 0; i--) {
    if (ev[i].name === "read_served" && ev[i].source === ev[send].source) return i;
  }
  return -1;
}

function lanesOf(run) {
  return run.processes.filter((p) => p.role !== "workload").length;
}

/**
 * The tree of an exploration (src/runs/exploration.json) in depth-first
 * order: each node with its index, its depth and its parent. The children
 * of a node come in the order they ran.
 */
export function treeRows(nodes) {
  const children = new Map();
  nodes.forEach((n, i) => {
    const p = n.parent === null ? -1 : n.parent;
    if (!children.has(p)) children.set(p, []);
    children.get(p).push(i);
  });
  const out = [];
  const visit = (i, depth) => {
    out.push({ ...nodes[i], index: i, depth });
    for (const c of children.get(i) || []) visit(c, depth + 1);
  };
  for (const r of children.get(-1) || []) visit(r, 0);
  return out;
}

/**
 * The playground's config from the address (#419 (playground)): `seed`,
 * `servers` (1 to 5), and the switches `net`, `disk`, `reboots`, `wipes`,
 * `swarm` and `bug` as 1 or 0. A missing or bad value keeps the default.
 */
export function playConfig(search, defaults) {
  const p = new URLSearchParams(search);
  const flag = (name, value) => (p.get(name) === "1" ? true : p.get(name) === "0" ? false : value);
  const seed = seedFrom(search);
  const servers = Number(p.get("servers"));
  return {
    ...defaults,
    seed: seed === null ? defaults.seed : seed,
    servers: Number.isInteger(servers) && servers >= 1 && servers <= 5 ? servers : defaults.servers,
    chaos: {
      network: flag("net", defaults.chaos.network),
      storage: flag("disk", defaults.chaos.storage),
      reboots: flag("reboots", defaults.chaos.reboots),
    },
    wipes: flag("wipes", defaults.wipes),
    swarm: flag("swarm", defaults.swarm),
    bug: flag("bug", defaults.bug),
  };
}

/** The address query of a playground config: the inverse of `playConfig`. */
export function playQuery(config) {
  const b = (v) => (v ? "1" : "0");
  return new URLSearchParams({
    seed: String(config.seed),
    servers: String(config.servers),
    net: b(config.chaos.network),
    disk: b(config.chaos.storage),
    reboots: b(config.chaos.reboots),
    wipes: b(config.wipes),
    swarm: b(config.swarm),
    bug: b(config.bug),
  }).toString();
}

/**
 * The assertions of a run for the report, in the run's order: each with its
 * kind, its counts and whether it failed.
 */
export function assertionRows(run) {
  const must = (k) => k.endsWith("always") || k === "unreachable";
  return run.assertions.map((a) => ({ ...a, failed: a.fails > 0 && must(a.kind) }));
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
    return { index: k, from, to, cause, floor: dungeonFloorAt(n.journey, from), marks };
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
 * The `n` longest gaps of simulated time between one recorded event and the
 * next, longest first. `index` is the event after the gap. A gap can hold
 * scheduler events that leave no trace (the end of a sleep, a connect), so it
 * is not one wait.
 */
export function clockJumps(run, n) {
  const ev = run.events;
  const jumps = [];
  for (let i = 1; i < ev.length; i++) {
    const ms = ev[i].time_ms - ev[i - 1].time_ms;
    if (ms > 0) jumps.push({ index: i, from: ev[i - 1].time_ms, to: ev[i].time_ms, ms });
  }
  return jumps.sort((a, b) => b.ms - a.ms || a.index - b.index).slice(0, n);
}

/** The events of a run with one name, each with its index. */
export function eventsNamed(run, name) {
  const out = [];
  run.events.forEach((e, index) => {
    if (e.name === name) out.push({ index, time_ms: e.time_ms, source: e.source, fields: e.fields });
  });
  return out;
}

/**
 * What the invariant of the register reads: the `write_committed` and
 * `read_returned` facts of the client, in order, each with the newest version
 * committed before it (`committedAt`: the same fold as `Freshness` of the
 * register, so it changes when that rule changes). `state` comes from the run's report: "holds" up to
 * the first violation, "broken" at it, and "" after it (the report names
 * only the first).
 */
export function invariantFacts(run) {
  const broke = violationAt(run);
  let committed = 0;
  const out = [];
  run.events.forEach((e, index) => {
    if (e.name !== "write_committed" && e.name !== "read_returned") return;
    const state = broke < 0 || index < broke ? "holds" : index === broke ? "broken" : "";
    out.push({ index, time_ms: e.time_ms, name: e.name, version: e.fields.version, committed, state });
    if (e.name === "write_committed") committed = Math.max(committed, e.fields.version);
  });
  return out;
}

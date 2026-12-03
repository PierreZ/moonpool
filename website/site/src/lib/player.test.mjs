// The reading of a run by the player (public/run-model.js), on the recorded
// runs that the Rust test writes (#416 (engine and player)).
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import * as model from "../../public/run-model.js";

const load = (name) => JSON.parse(readFileSync(new URL("../runs/" + name + ".json", import.meta.url), "utf8"));
const [home] = load("home");
const [a, b] = load("determinism");

test("the workload lane is on top, then each process", () => {
  const l = model.lanes(home);
  assert.equal(l[0].role, "workload");
  assert.deepEqual(l.slice(1).map((x) => x.ip), ["10.0.1.1", "10.0.1.2", "10.0.1.3"]);
});

test("each message has the step where it left, and arrives after it", () => {
  for (const m of model.messages(home)) {
    assert.ok(m.sendAt >= 0, "message " + m.id + " has a msg_send event");
    assert.equal(home.events[m.sendAt].name, "msg_send");
    if (m.received_ms !== null) assert.ok(m.recvAt > m.sendAt);
  }
});

test("a down span starts at a stop and ends at the next boot of the same process", () => {
  const run = {
    events: [
      { seq: 0, time_ms: 1, source: "10.0.1.1", name: "server_boot", fields: {} },
      { seq: 1, time_ms: 5, source: "sim", name: "sim_fault", fields: { kind: "process_force_kill", ip: "10.0.1.1" } },
      { seq: 2, time_ms: 9, source: "10.0.1.2", name: "server_stop", fields: {} },
      { seq: 3, time_ms: 20, source: "10.0.1.1", name: "server_boot", fields: {} },
    ],
  };
  assert.deepEqual(model.downSpans(run), [
    { ip: "10.0.1.1", start: 1, startMs: 5, end: 3, endMs: 20 },
    { ip: "10.0.1.2", start: 2, startMs: 9, end: -1, endMs: null },
  ]);
});

test("faults name their lane or their link, with a glyph per family", () => {
  assert.deepEqual(model.faultTarget({ fields: { from: "a", to: "b" } }), { link: ["a", "b"] });
  assert.deepEqual(model.faultTarget({ fields: { ip: "a" } }), { ip: "a" });
  assert.equal(model.faultGlyph("process_force_kill"), "▼");
  assert.equal(model.faultGlyph("storage_crash"), "▣");
  assert.equal(model.faultGlyph("partition_created"), "⌁");
});

test("one seed matches itself one by one, and another seed differs", () => {
  assert.equal(model.firstDifference(a, a), -1);
  assert.equal(model.firstDifference(home, a), -1, "home and determinism record the same seed 256");
  const d = model.firstDifference(a, b);
  assert.ok(d >= 0);
  assert.notDeepEqual(a.events[d], b.events[d]);
  for (let i = 0; i < d; i++) assert.deepEqual(a.events[i], b.events[i]);
});

test("a passing run has no violation mark", () => {
  assert.equal(model.violationAt(home), -1);
  const broken = { ...home, report: { ...home.report, first_violation: { seq: home.events[5].seq } } };
  assert.equal(model.violationAt(broken), 5);
});

test("an event is one line of text, and the figures come from the run", () => {
  const fault = { time_ms: 506, source: "sim", name: "sim_fault", fields: { kind: "partition_created", from: "x", to: "y" } };
  assert.equal(model.eventText(fault), "  506 ms  sim       partition_created  from=x to=y");
  const f = model.figures(home);
  assert.equal(f.events, home.events.length);
  assert.equal(f.faults, home.faults.length);
  assert.match(f.print, /^[0-9a-f]{8}\/\d+$/);
});

test("the address gives a seed only when it is a whole number", () => {
  assert.equal(model.seedFrom("?seed=256"), 256);
  assert.equal(model.seedFrom("?seed=0"), 0);
  assert.equal(model.seedFrom("?seed=-1"), null);
  assert.equal(model.seedFrom("?seed=2.5"), null);
  assert.equal(model.seedFrom(""), null);
});

const [storage] = load("storage");
const [reboot] = load("reboots");
const [same] = load("same-code");
const [net] = load("network");

test("the sectors of a log: written, then durable, then the fate a crash gave them", () => {
  const ev = (name, source, fields) => ({ seq: 0, time_ms: 0, source, name, fields });
  const run = {
    events: [
      ev("log_written", "a", { sector: 0 }),
      ev("log_synced", "a", { sector: 0 }),
      ev("log_written", "a", { sector: 1 }),
      ev("sim_fault", "sim", { kind: "storage_crash_sectors", ip: "a", lost: "1", kept_old: "", kept_new: "", latent: "", shorn: "", lost_synced: "" }),
      ev("sim_fault", "sim", { kind: "storage_wipe", ip: "a" }),
    ],
  };
  assert.deepEqual([...model.sectorStates(run, 0).get("a")], [[0, "written"]]);
  assert.deepEqual([...model.sectorStates(run, 2).get("a")], [[0, "durable"], [1, "written"]]);
  assert.deepEqual([...model.sectorStates(run, 3).get("a")], [[0, "durable"], [1, "lost"]]);
  assert.equal(model.sectorStates(run, 4).get("a").size, 0, "a wipe empties the disk");
});

test("the storage page's run loses an unsynced sector, and no synced one", () => {
  const end = model.sectorStates(storage, storage.events.length - 1);
  assert.ok([...end.values()].some((d) => [...d.values()].includes("lost")));
  assert.deepEqual(model.lostSynced(storage), []);
});

test("reboots name their kind, and the reboots page's run has a crash and a wipe", () => {
  const kinds = model.reboots(reboot).map((r) => r.kind);
  assert.ok(kinds.includes("crash"));
  assert.ok(kinds.includes("wipe"));
  const wiped = model.reboots(reboot).find((r) => r.kind === "wipe" && r.back !== null);
  assert.ok(wiped, "the wiped server boots again within the run");
  assert.equal(wiped.version, 0, "a wiped server boots on an empty disk");
  const crashed = model.reboots(reboot).find((r) => r.kind === "crash" && r.back !== null);
  assert.ok(crashed && crashed.version > 0, "a crashed server boots on what it synced");
  assert.ok(crashed.backIndex > crashed.index);
  assert.ok(model.mostDown(reboot) <= 1, "attrition keeps a quorum up");
});

test("the same-code page's run strikes at the hint before the sync", () => {
  const strikes = model.hintStrikes(same, "hint: rebooting the process at its own hint");
  assert.ok(strikes.some((s) => s.label === "register: record written, not synced"));
});

test("the network page's run has a partition, a clog and a black hole", () => {
  const c = model.faultCounts(net);
  for (const k of ["partition_created", "interface_clogged", "black_hole"]) assert.ok(c[k] > 0, k);
});

test("the committed version at an event is the newest write_committed so far", () => {
  const ev = (name, version) => ({ seq: 0, time_ms: 0, source: "c", name, fields: { version } });
  const run = { events: [ev("write_committed", 1), ev("write_applied", 9), ev("write_committed", 3)] };
  assert.equal(model.committedAt(run, -1), 0);
  assert.equal(model.committedAt(run, 1), 1);
  assert.equal(model.committedAt(run, 5), 3);
});

const [debug] = load("debugging");
const explored = load("exploration");
const swarm = load("swarm");
const cov = load("assertions");

test("the walk back goes from the broken read to the missed write and the rule", () => {
  const steps = model.walkBack(debug);
  assert.ok(steps.length >= 5, JSON.stringify(steps));
  assert.equal(steps[0].index, model.violationAt(debug));
  assert.match(steps[1].text, /kept one reply/);
  assert.match(steps[2].text, /served version \d+: it did not have version \d+/);
  assert.equal(debug.events[steps[3].index].name, "write_committed");
  assert.match(steps.at(-1).text, /quorum/);
  for (const s of steps) assert.ok(s.index >= 0 && s.index < debug.events.length);
  assert.deepEqual(model.walkBack(home), [], "a passing run has no walk back");
});

test("the exploration tree: the root first, each child under its parent, the bug a leaf", () => {
  const rows = model.treeRows(explored.nodes);
  assert.equal(rows.length, explored.nodes.length);
  assert.equal(rows[0].index, 0);
  assert.equal(rows[0].depth, 0);
  rows.forEach((r, k) => {
    if (r.parent === null) return;
    const p = rows.findIndex((x) => x.index === r.parent);
    assert.ok(p < k && rows[p].depth === r.depth - 1, "a child comes after its parent, one deeper");
  });
  assert.ok(explored.nodes.some((n) => n.failed));
  assert.equal(explored.root.report.passed, true);
  assert.equal(explored.bug.report.passed, false);
});

test("the exploration tree keeps each recipe as a string, so a 64-bit seed stays exact", () => {
  const text = readFileSync(new URL("../runs/exploration.json", import.meta.url), "utf8");
  for (const m of text.matchAll(/[:,[]\s*(\d{16,})/g)) assert.ok(Number.isSafeInteger(Number(m[1])), "a number above 2^53: " + m[1]);
  assert.match(explored.bug.config.recipe, /^\d+@\d+( -> \d+@\d+)*$/);
  const bug = explored.nodes.find((n) => n.failed);
  assert.equal(bug.recipe, explored.bug.config.recipe);
});

test("swarm: no seed has every family on, and the eight seeds cover each family", () => {
  const net = new Set();
  const sto = new Set();
  for (const r of swarm) {
    assert.ok(r.families.network.length < 9 || r.families.storage.length < 12);
    r.families.network.forEach((f) => net.add(f));
    r.families.storage.forEach((f) => sto.add(f));
  }
  assert.equal(net.size, 9);
  assert.equal(sto.size, 12);
});

test("coverage: a check no seed reaches stays missing, and the run is not stable", () => {
  assert.equal(cov.stable, false);
  assert.deepEqual(cov.missing, ["a server drops a damaged frame"]);
  assert.equal(cov.seeds.length, cov.config.max_seeds);
});

test("the playground config goes to the address and back", () => {
  const defaults = { scenario: "register", seed: 1, servers: 3, bug: false, wipes: false, swarm: false, chaos: { network: true, storage: false, reboots: true } };
  assert.deepEqual(model.playConfig("", defaults), defaults);
  const c = { ...defaults, seed: 42, servers: 5, bug: true, swarm: true, chaos: { network: false, storage: true, reboots: true } };
  assert.deepEqual(model.playConfig("?" + model.playQuery(c), defaults), c);
  const bad = model.playConfig("?seed=-3&servers=9&net=yes&bug=1", defaults);
  assert.equal(bad.seed, 1);
  assert.equal(bad.servers, 3);
  assert.equal(bad.chaos.network, true);
  assert.equal(bad.bug, true);
});

test("the report marks a broken always assertion, never a sometimes one", () => {
  const rows = model.assertionRows(debug);
  const broken = rows.filter((r) => r.failed).map((r) => r.msg);
  assert.deepEqual(broken, ["a read returns the last committed write"]);
  assert.ok(model.assertionRows(home).every((r) => !r.failed));
});

// The dungeon page (public/dungeon.js), on its recorded exploration.
const dungeon = load("dungeon");

test("the recipe of a dungeon timeline is the forks of its ancestors, then its own", () => {
  assert.equal(model.dungeonRecipe(dungeon.nodes, 0), "");
  dungeon.nodes.forEach((n, i) => {
    if (i === 0) return;
    const parent = model.dungeonRecipe(dungeon.nodes, n.parent);
    assert.equal(model.dungeonRecipe(dungeon.nodes, i), parent ? parent + " -> " + n.fork : n.fork);
    const chain = model.dungeonChain(dungeon.nodes, i);
    assert.equal(chain[0], 0);
    assert.equal(chain.at(-1), i);
    assert.equal(chain.length - 1, model.dungeonRecipe(dungeon.nodes, i).split(" -> ").length);
  });
});

test("a dungeon timeline starts on the floor of its parent at the fork", () => {
  for (const n of dungeon.nodes.slice(1)) {
    const parent = dungeon.nodes[n.parent];
    assert.equal(model.dungeonFloorAt(n.journey, n.fork_at), model.dungeonFloorAt(parent.journey, n.fork_at));
  }
  assert.equal(model.dungeonFloorAt(dungeon.nodes[0].journey, 0), 1);
});

test("the figures of an exploration name its deepest timeline", () => {
  const f = model.dungeonFigures(dungeon);
  assert.equal(f.timelines, dungeon.config.runs);
  assert.equal(f.floor, Math.max(...dungeon.nodes.map((n) => n.journey.floor)));
  assert.equal(dungeon.nodes[f.deepest].journey.floor, f.floor);
  assert.ok(f.floor >= f.rootFloor);
});

test("the step line of a dungeon journey is flat on a floor and goes down at each new floor", () => {
  const journey = { marks: [{ at: 5, what: "floor", floor: 1 }, { at: 40, what: "key", floor: 1 }, { at: 60, what: "floor", floor: 2 }, { at: 90, what: "dead", floor: 2 }], end: 90 };
  assert.deepEqual(model.dungeonSteps(journey, 0, 90), [[0, 1], [60, 1], [60, 2], [90, 2]]);
  assert.deepEqual(model.dungeonSteps(journey, 70, 90), [[70, 2], [90, 2]]);
  assert.equal(model.dungeonLane(0), 0.5);
  for (const i of [1, 2, 999, 123456]) assert.ok(model.dungeonLane(i) >= 0.1 && model.dungeonLane(i) <= 0.9);
});

test("the dungeon config comes from the address, with defaults", () => {
  const d = { seed: 1, runs: 2000, choices: [600, 2000] };
  assert.deepEqual(model.dungeonConfig("?seed=42&runs=600", d), { seed: 42, runs: 600, forks: true });
  assert.deepEqual(model.dungeonConfig("?seed=x&runs=7&forks=0", d), { seed: 1, runs: 2000, forks: false });
  const reach = model.dungeonReach({ floors: 3, nodes: [{ journey: { floor: 1 } }, { journey: { floor: 3 } }, { journey: { floor: 2 } }] });
  assert.deepEqual(reach, [3, 2, 1]);
  assert.deepEqual(model.dungeonFirst({ floors: 4, nodes: [{ journey: { floor: 1 } }, { journey: { floor: 3 } }, { journey: { floor: 2 } }] }), [0, 1, 1, null]);
});

test("the path of a dungeon timeline covers its draws, leg after leg, each fork with its cause", () => {
  const f = model.dungeonFigures(dungeon);
  const path = model.dungeonPath(dungeon, f.deepest);
  assert.equal(path[0].index, 0);
  assert.equal(path[0].from, 0);
  assert.equal(path.at(-1).index, f.deepest);
  assert.equal(path.at(-1).to, dungeon.nodes[f.deepest].journey.end);
  for (let k = 1; k < path.length; k++) {
    assert.equal(path[k].from, path[k - 1].to, "a leg starts where the one before it stops");
    assert.ok(path[k].cause.length > 0, "the explorer forks at a discovery of the parent");
  }
  const floors = path.flatMap((l) => l.marks).filter((m) => m.what === "floor").map((m) => m.floor);
  assert.deepEqual(floors, [...floors].sort((a, b) => a - b), "the path only goes down");
  assert.equal(Math.max(1, ...floors), f.floor);
});

test("the with-and-without switch patches a config and puts the first values back", () => {
  const config = { seed: 6, bug: true, chaos: { network: true, storage: false, reboots: true } };
  const off = { chaos: { reboots: false } };
  const without = model.withPatch(config, off);
  assert.deepEqual(without, { seed: 6, bug: true, chaos: { network: true, storage: false, reboots: false } });
  assert.equal(model.hasPatch(without, off), true);
  assert.equal(model.hasPatch(config, off), false);
  // Back to the values of the first config, with the seed the reader chose.
  const back = model.withPatch({ ...without, seed: 9 }, model.patchFrom(config, off));
  assert.deepEqual(back, { ...config, seed: 9 });
  assert.deepEqual(model.withPatch(config, { bug: false }).bug, false);
  assert.deepEqual(model.patchFrom(config, { bug: false }), { bug: true });
  assert.equal(config.chaos.reboots, true, "the first config is not changed");
});

test("the longest gaps of simulated time: longest first, each to the next event", () => {
  const run = load("time")[0];
  const jumps = model.clockJumps(run, 6);
  assert.equal(jumps.length, 6);
  jumps.forEach((j, k) => {
    assert.equal(j.ms, j.to - j.from);
    assert.equal(run.events[j.index].time_ms, j.to);
    assert.equal(run.events[j.index - 1].time_ms, j.from);
    if (k > 0) assert.ok(jumps[k - 1].ms >= j.ms);
  });
  const ev = (time_ms) => ({ time_ms });
  assert.deepEqual(model.clockJumps({ events: [ev(0), ev(0), ev(5), ev(7)] }, 9), [
    { index: 2, from: 0, to: 5, ms: 5 },
    { index: 3, from: 5, to: 7, ms: 2 },
  ]);
});

test("the time page's run has calls that waited to the end of their timeout", () => {
  const waits = model.eventsNamed(load("time")[0], "call_timed_out");
  assert.ok(waits.length > 0);
  for (const w of waits) assert.ok(w.fields.to && w.fields.kind);
});

test("the two runs of the page of faults in your code: one drops replies, one drops none, no chaos fault", () => {
  const [fires, quiet] = load("in-your-code");
  assert.ok(model.eventsNamed(fires, "reply_dropped").length > 0);
  assert.equal(model.eventsNamed(quiet, "reply_dropped").length, 0);
  assert.equal(fires.faults.length + quiet.faults.length, 0);
  // The page says of the quiet seed: each write gets an answer from each server.
  const servers = model.lanes(quiet).filter((l) => l.role !== "workload").length;
  const writes = model.eventsNamed(quiet, "write_committed");
  assert.ok(writes.length > 0 && writes.every((w) => w.fields.acks === servers));
  assert.equal(model.eventsNamed(quiet, "write_failed").length, 0);
});

test("what the invariant reads: holds up to the first violation, broken at it, no verdict after", () => {
  const facts = model.invariantFacts(debug);
  const broke = model.violationAt(debug);
  assert.equal(facts.filter((f) => f.state === "broken").length, 1);
  for (const f of facts) {
    assert.equal(f.state, f.index < broke ? "holds" : f.index === broke ? "broken" : "");
    assert.equal(f.committed, model.committedAt(debug, f.index - 1));
  }
  const bad = facts.find((f) => f.state === "broken");
  assert.equal(bad.name, "read_returned");
  assert.ok(bad.version < bad.committed);
  assert.ok(model.invariantFacts(home).every((f) => f.state === "holds"));
});

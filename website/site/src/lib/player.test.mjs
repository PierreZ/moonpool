// The reading of a run by the player (public/run-model.js), on the recorded
// runs that the Rust tests write.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import * as model from "../../public/run-model.js";

const load = (name) => JSON.parse(readFileSync(new URL("../runs/" + name + ".json", import.meta.url), "utf8"));
// The home page: one seed with the planted bug, then the same seed without it.
const [home, fixed] = load("home");

test("the workload lane is on top, then each process", () => {
  const l = model.lanes(home);
  assert.deepEqual(l.map((x) => [x.role, x.name]), [["workload", "customer"], ["process", "bank"]]);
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
      { seq: 0, time_ms: 1, source: "10.0.1.1", name: "bank_boot", fields: {} },
      { seq: 1, time_ms: 5, source: "sim", name: "sim_fault", fields: { kind: "process_force_kill", ip: "10.0.1.1" } },
      { seq: 2, time_ms: 9, source: "10.0.1.2", name: "bank_stop", fields: {} },
      { seq: 3, time_ms: 20, source: "10.0.1.1", name: "bank_boot", fields: {} },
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

test("a passing run has no violation mark", () => {
  assert.equal(model.violationAt(fixed), -1);
  const at = model.violationAt(home);
  assert.equal(home.events[at].name, "transfer_applied", "the second payment of one transfer");
  const broken = { ...fixed, report: { ...fixed.report, first_violation: { seq: fixed.events[5].seq } } };
  assert.equal(model.violationAt(broken), 5);
});

test("an event is one line of text, and the figures come from the run", () => {
  const fault = { time_ms: 506, source: "sim", name: "sim_fault", fields: { kind: "partition_created", from: "x", to: "y" } };
  assert.equal(model.eventText(fault), "  506 ms  sim       partition_created  from=x to=y");
  const f = model.figures(home);
  assert.equal(f.events, home.events.length);
  assert.equal(f.faults, home.faults.length);
  assert.equal(f.done, home.events.filter((e) => e.name === "transfer_done").length);
  assert.match(f.print, /^[0-9a-f]{8}\/\d+$/);
});

test("the address gives a seed only when it is a whole number", () => {
  assert.equal(model.seedFrom("?seed=256"), 256);
  assert.equal(model.seedFrom("?seed=0"), 0);
  assert.equal(model.seedFrom("?seed=-1"), null);
  assert.equal(model.seedFrom("?seed=2.5"), null);
  assert.equal(model.seedFrom(""), null);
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
  assert.equal(path[0].seed, String(dungeon.config.seed));
  assert.equal(path.at(-1).index, f.deepest);
  assert.equal(path.at(-1).to, dungeon.nodes[f.deepest].journey.end);
  for (let k = 1; k < path.length; k++) {
    assert.equal(path[k].from, path[k - 1].to, "a leg starts where the one before it stops");
    assert.ok(path[k].cause.length > 0, "the explorer forks at a discovery of the parent");
    assert.ok(dungeon.nodes[path[k].index].fork.endsWith("@" + path[k].seed), "a fork names its new seed");
    assert.match(path[k].seed, /^[0-9]+$/);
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


test("the beats of the home run: a reply is lost, the transfer goes again, and Alice pays two times", () => {
  const beats = model.transferBeats(home);
  const story = beats.slice(0, model.storyEnd(beats) + 1);
  assert.deepEqual(story.map((b) => b.kind), ["start", "send", "applied", "drop", "send", "broken", "reply", "done"]);
  assert.equal(story[4].again, true);
  assert.ok(story.every((b) => b.text.endsWith(".")));
  // Each beat is an event of the run, in order, and the balance comes from the bank.
  assert.ok(story.every((b, i) => i === 0 || b.at > story[i - 1].at));
  assert.equal(story[5].at, model.violationAt(home));
  assert.equal(story[5].alice, home.events[story[5].at].fields.alice);
  assert.equal(story[2].alice - story[5].alice, home.events[0].fields.amount, "one amount more");
});

test("the same seed without the bug: the bank knows the transfer and Alice pays one time", () => {
  const beats = model.transferBeats(fixed);
  const story = beats.slice(0, model.storyEnd(beats) + 1);
  assert.deepEqual(story.map((b) => b.kind), ["start", "send", "applied", "drop", "send", "duplicate", "reply", "done"]);
  assert.equal(story[5].alice, story[2].alice);
  assert.ok(beats.every((b) => b.kind !== "broken"));
  // A run where the bank sees no transfer two times is its own story.
  const once = beats.filter((b) => b.kind !== "duplicate");
  assert.equal(model.storyEnd(once), once.length - 1);
});

test("the tree of timelines of the transfer: the way to the bug, the rows, the words", async () => {
  const forks = await import("../../public/forks-model.js");
  const tree = JSON.parse(readFileSync(new URL("../runs/forks.json", import.meta.url), "utf8"));
  const path = forks.forksPath(tree);
  // The recorded tree tells the story: the root passes, the bug is two forks deep or more.
  assert.equal(tree.lines[0].failed, false);
  assert.ok(path.length >= 3);
  assert.equal(path[0].index, 0);
  assert.equal(path.at(-1).index, tree.bug);
  assert.equal(path.at(-1).failed, true);
  path.slice(1).forEach((p, k) => {
    assert.equal(tree.lines[p.index].parent, path[k].index);
    assert.ok(tree.lines[p.index].recipe.endsWith("@" + p.seed));
    assert.equal(p.cause, tree.lines[p.index].cause);
  });
  // Each line has one row, and a parent is above its children.
  const rows = forks.forksRows(tree);
  assert.deepEqual([...rows].sort((a, b) => a - b), tree.lines.map((_, i) => i));
  tree.lines.forEach((l, i) => l.parent !== null && assert.ok(rows.indexOf(l.parent) < rows.indexOf(i)));
  const svg = forks.forksSvg(tree);
  assert.equal((svg.body.match(/class="ln"/g) || []).length, tree.lines.length);
  assert.equal((svg.body.match(/class="fk"/g) || []).length, path.length - 1);
  assert.match(forks.forksSay(tree), /the first run has no bug/);
  assert.ok(forks.forksSay(tree).includes(`ran ${tree.lines.length - 1} more timelines`));
  // The other trees: a root that fails, and a tree with no bug.
  const failed = { ...tree, bug: null, lines: tree.lines.map((l, i) => (i === 0 ? { ...l, failed: true } : l)) };
  assert.deepEqual(forks.forksPath(failed), []);
  assert.match(forks.forksSay(failed), /has the bug already/);
  const clean = { ...tree, bug: null, lines: tree.lines.map((l) => ({ ...l, failed: false })) };
  assert.match(forks.forksSay(clean), /no timeline has the bug/);
  assert.match(forks.forksLabel(clean), /No fork of this tree found the bug/);
});
